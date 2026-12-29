use crate::hardware::{ProcessSnapshot, TelemetryReading};
use crate::profile::{is_wow_process_name, ProfileId};
use crate::state::{AutoRule, BottleneckKind, DraftStatus, GameDraft};
use uuid::Uuid;

const IGNORED_SYSTEM_EXES: &[&str] = &[
    "explorer.exe",
    "dwm.exe",
    "shellexperiencehost.exe",
    "searchhost.exe",
    "startmenuexperiencehost.exe",
    "lockapp.exe",
    "taskmgr.exe",
    "downshift.exe",
    "downshift-win64.exe",
    "msedgewebview2.exe",
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "discord.exe",
    "code.exe",
    "windowsterminal.exe",
    "powershell.exe",
    "pwsh.exe",
    "cmd.exe",
    "conhost.exe",
];

#[derive(Debug, Clone)]
pub struct ProfilerConfig {
    pub min_samples: usize,
    pub max_samples: usize,
    pub min_gpu_util_pct: f64,
    pub min_gpu_power_w: f64,
}

impl Default for ProfilerConfig {
    fn default() -> Self {
        Self {
            min_samples: 90,   // ~3 minutes at 2s intervals (or ~6 min at 4s)
            max_samples: 600,
            min_gpu_util_pct: 20.0,
            min_gpu_power_w: 110.0,
        }
    }
}

#[derive(Debug, Default)]
struct ActiveSession {
    exe_name: String,
    watts: Vec<f64>,
    temps: Vec<f64>,
    gpu_utils: Vec<f64>,
    top_cpus: Vec<f64>,
    fps_samples: Vec<f64>,
    duration_sec: u64,
}

#[derive(Debug)]
pub struct GameProfiler {
    cfg: ProfilerConfig,
    active: Option<ActiveSession>,
}

impl GameProfiler {
    pub fn new(cfg: ProfilerConfig) -> Self {
        Self { cfg, active: None }
    }

    pub fn active_exe(&self) -> Option<&str> {
        self.active.as_ref().map(|s| s.exe_name.as_str())
    }

    fn is_excluded_exe(exe: &str, rules: &[AutoRule], existing_drafts: &[GameDraft]) -> bool {
        let lower = exe.to_ascii_lowercase();
        if IGNORED_SYSTEM_EXES.iter().any(|x| *x == lower) || is_wow_process_name(&lower) {
            return true;
        }
        // Skip executables already covered by an existing rule or existing draft.
        if rules.iter().any(|r| {
            r.trigger
                .to_ascii_lowercase()
                .split(|c| c == '/' || c == ',' || c == ';')
                .any(|tok| {
                    let t = tok.trim();
                    !t.is_empty() && (t == lower || format!("{t}.exe") == lower)
                })
        }) {
            return true;
        }
        if existing_drafts
            .iter()
            .any(|d| d.exe_name.eq_ignore_ascii_case(exe))
        {
            return true;
        }
        false
    }

    fn percentile(values: &[f64], pct: f64) -> f64 {
        if values.is_empty() {
            return 0.0;
        }
        let mut sorted = values.to_vec();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let idx = ((sorted.len() - 1) as f64 * pct).round() as usize;
        sorted[idx.min(sorted.len() - 1)]
    }

    fn friendly_name_from_exe(exe: &str) -> String {
        let stem = exe
            .strip_suffix(".exe")
            .or_else(|| exe.strip_suffix(".EXE"))
            .unwrap_or(exe);
        let cleaned = stem.replace(['_', '-'], " ");
        cleaned
            .split_whitespace()
            .map(|w| {
                let mut ch = w.chars();
                match ch.next() {
                    None => String::new(),
                    Some(first) => first.to_uppercase().collect::<String>() + ch.as_str(),
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn finalize_session(session: &ActiveSession) -> GameDraft {
        let p95_w = Self::percentile(&session.watts, 0.95);
        let p95_t = Self::percentile(&session.temps, 0.95);
        let med_gpu = Self::percentile(&session.gpu_utils, 0.50);
        let med_cpu = Self::percentile(&session.top_cpus, 0.50);
        let med_fps = if session.fps_samples.is_empty() {
            None
        } else {
            Some(Self::percentile(&session.fps_samples, 0.50))
        };

        let (bottleneck, suggested_profile, suggested_watts, suggested_clock, explanation) =
            if med_gpu >= 75.0 && p95_w >= 260.0 {
                (
                    BottleneckKind::GpuBound,
                    ProfileId::Cool,
                    400,
                    1800,
                    format!(
                        "GPU stays near {:.0}% load ({:.0} W p95) while top CPU core averages {:.0}%. A 400 W / 1,800 MHz cap trims heat with minimal frame loss.",
                        med_gpu, p95_w, med_cpu
                    ),
                )
            } else if med_cpu >= 70.0 && med_gpu < 65.0 {
                (
                    BottleneckKind::CpuBound,
                    ProfileId::CS2Cool,
                    400,
                    2100,
                    format!(
                        "Top CPU core averages {:.0}% while GPU utilization stays around {:.0}%. Keeping CPU boost enabled with a 400 W / 2,100 MHz GPU cap protects frame pacing.",
                        med_cpu, med_gpu
                    ),
                )
            } else {
                (
                    BottleneckKind::LightCpu,
                    ProfileId::General,
                    400,
                    1500,
                    format!(
                        "Light GPU workload ({:.0}% median, {:.0} W p95). Capping boost at 1,500 MHz keeps RTX 5090 fans quiet without slowing updates.",
                        med_gpu, p95_w
                    ),
                )
            };

        GameDraft {
            id: format!("d-{}", Uuid::new_v4().simple()),
            game_name: Self::friendly_name_from_exe(&session.exe_name),
            exe_name: session.exe_name.clone(),
            bottleneck,
            p95_watts: p95_w.round(),
            p95_temp_c: p95_t.round(),
            median_gpu_util_pct: med_gpu.round(),
            median_top_cpu_pct: med_cpu.round(),
            median_etw_fps: med_fps.map(|f| f.round()),
            sample_count: session.watts.len(),
            duration_sec: session.duration_sec,
            suggested_profile,
            suggested_watts,
            suggested_clock_mhz: suggested_clock,
            explanation,
            status: DraftStatus::Ready,
        }
    }

    /// Observe one telemetry/process tick. Returns `Some(GameDraft)` when an unknown 3D session
    /// reaches enough samples to generate a draft recommendation.
    pub fn observe(
        &mut self,
        procs: &ProcessSnapshot,
        telemetry: &TelemetryReading,
        rules: &[AutoRule],
        existing_drafts: &[GameDraft],
        dt_secs: u64,
    ) -> Option<GameDraft> {
        let fg = procs.foreground_exe.as_deref()?;
        let is_3d_load = telemetry.gpu_util_pct >= self.cfg.min_gpu_util_pct
            || telemetry.power_w >= self.cfg.min_gpu_power_w;

        if !is_3d_load || Self::is_excluded_exe(fg, rules, existing_drafts) {
            return None;
        }

        let switched_exe = self
            .active
            .as_ref()
            .map(|s| !s.exe_name.eq_ignore_ascii_case(fg))
            .unwrap_or(true);
        if switched_exe {
            self.active = Some(ActiveSession {
                exe_name: fg.to_string(),
                ..Default::default()
            });
        }

        let session = self.active.as_mut()?;
        if session.watts.len() < self.cfg.max_samples {
            session.watts.push(telemetry.power_w.max(0.0));
            session.temps.push(telemetry.temp_c.max(0.0));
            session.gpu_utils.push(telemetry.gpu_util_pct.clamp(0.0, 100.0));
            session.top_cpus.push(telemetry.top_cpu_pct.clamp(0.0, 100.0));
            if let Some(fps) = telemetry.etw_fps.filter(|f| *f > 1.0 && *f < 2000.0) {
                session.fps_samples.push(fps);
            }
            session.duration_sec = session.duration_sec.saturating_add(dt_secs.max(1));
        }

        if session.watts.len() >= self.cfg.min_samples {
            let draft = Self::finalize_session(session);
            self.active = None;
            return Some(draft);
        }
        None
    }
}
