use crate::v3_types::{
    FpsQuality, GameSessionKey, GameTier, Observation, ResolvedGameTier, SignalQuality,
    WorkloadKind, WorkloadSignal, WorkloadState,
};
use std::collections::BTreeMap;

const GAME_ENTER_MS: u64 = 1_000;
const GAME_FOCUS_GRACE_MS: u64 = 8_000;
const AI_ENTER_MS: u64 = 1_000;
const AI_EXIT_HOLD_MS: u64 = 15_000;
const MEDIA_ENTER_MS: u64 = 3_000;
const MEDIA_EXIT_HOLD_MS: u64 = 10_000;
const MAX_TICK_GAP_MS: u64 = 30_000;

const MEDIA_EXCLUSIONS: &[&str] = &[
    "vlc.exe",
    "mpv.exe",
    "wmplayer.exe",
    "mpc-hc64.exe",
    "mpc-be64.exe",
    "potplayermini64.exe",
    "potplayer64.exe",
    "msedge.exe",
    "chrome.exe",
    "firefox.exe",
    "brave.exe",
    "opera.exe",
    "vivaldi.exe",
    "spotify.exe",
    "discord.exe",
    "obs64.exe",
    "obs32.exe",
    "explorer.exe",
    "dwm.exe",
    "shellexperiencehost.exe",
    "startmenuexperiencehost.exe",
    "searchhost.exe",
    "taskmgr.exe",
    "windowsterminal.exe",
    "code.exe",
];

const AI_PROCESS_HINTS: &[&str] = &[
    "llama-server.exe",
    "llama-cli.exe",
    "ollama.exe",
    "ollama_llama_server.exe",
    "lm studio.exe",
    "comfyui.exe",
    "koboldcpp.exe",
    "text-generation-webui.exe",
    "vmmemwsl.exe",
    "vmmem.exe",
    "python.exe",
    "python3.exe",
    "amuse.exe",
    "lemonade-server.exe",
    "whisper.exe",
    "mlc_llm.exe",
    "vllm.exe",
];

pub fn is_media_or_desktop_excluded(exe: &str) -> bool {
    let lower = exe.to_ascii_lowercase();
    MEDIA_EXCLUSIONS.iter().any(|&x| x == lower)
}

pub fn is_known_ai_hint(exe: &str) -> bool {
    let lower = exe.to_ascii_lowercase();
    AI_PROCESS_HINTS.iter().any(|&x| x == lower)
}

/// Suggest a game tier from monitor refresh rate.
/// All displays >= 100 Hz use smart refresh-rate-targeted `Smooth` shifting in Auto mode.
/// `GameTier::Competitive` is strictly an explicit per-game user override in Rules.
/// - `>= 100 Hz` -> `Smooth` (definitive display suggestion)
/// - `50..100 Hz` (covers 60/75/90/99.9 Hz) -> `Smooth` (**tentative** only; never auto-promotes Heavy)
/// - Unknown / `< 50 Hz` -> `None` (no FPS target invented)
pub fn suggest_tier_from_refresh(refresh_hz: Option<f64>) -> (Option<ResolvedGameTier>, bool) {
    let Some(hz) = refresh_hz.filter(|v| v.is_finite() && *v > 0.0) else {
        return (None, false);
    };
    if hz >= 100.0 {
        (Some(ResolvedGameTier::Smooth), false)
    } else if hz >= 50.0 {
        (Some(ResolvedGameTier::Smooth), true)
    } else {
        (None, false)
    }
}

/// Pure deterministic monotonic-clock workload classifier.
/// Keeps observed workload completely separate from user intent (`Auto` / `Manual`).
#[derive(Debug, Clone)]
pub struct WorkloadClassifier {
    idle_delay_secs: u64,
    last_now_ms: Option<u64>,
    state: WorkloadState,
    exit_hold_since_ms: Option<u64>,
    last_game_session_key: Option<GameSessionKey>,
}

impl WorkloadClassifier {
    pub fn new(idle_delay_secs: u64) -> Self {
        Self {
            idle_delay_secs,
            last_now_ms: None,
            state: WorkloadState::default(),
            exit_hold_since_ms: None,
            last_game_session_key: None,
        }
    }

    pub fn set_idle_delay_secs(&mut self, secs: u64) {
        self.idle_delay_secs = secs;
    }

    pub fn state(&self) -> &WorkloadState {
        &self.state
    }

    pub fn reset(&mut self) {
        self.last_now_ms = None;
        self.state = WorkloadState::default();
        self.exit_hold_since_ms = None;
        self.last_game_session_key = None;
    }

    pub fn step(
        &mut self,
        obs: &Observation,
        game_tiers: &BTreeMap<String, GameTier>,
    ) -> WorkloadState {
        // Non-advancing timestamp (e.g. duplicate UI refresh): never advance any timer.
        if let Some(prev) = self.last_now_ms {
            if obs.now_ms == prev && !obs.session_discontinuity {
                return self.state.clone();
            }
            // Clock jump backward, sleep/resume discontinuity, or excessive gap: reset timers.
            if obs.session_discontinuity
                || obs.now_ms < prev
                || obs.now_ms.saturating_sub(prev) > MAX_TICK_GAP_MS
            {
                self.reset_timers_after_gap();
            }
        }
        self.last_now_ms = Some(obs.now_ms);

        let fg_exe = obs.foreground.exe.as_deref().unwrap_or("");
        let user_tag = if fg_exe.is_empty() {
            GameTier::Auto
        } else {
            game_tiers
                .get(&fg_exe.to_ascii_lowercase())
                .copied()
                .unwrap_or(GameTier::Auto)
        };
        let explicitly_tagged_game = !matches!(user_tag, GameTier::Auto);
        let media_excluded = !fg_exe.is_empty()
            && is_media_or_desktop_excluded(fg_exe)
            && !explicitly_tagged_game;
        self.state.is_media_excluded = media_excluded;

        // 1. Evaluate raw evidence for each workload class.
        let fg_3d = obs.fg_3d_pct.unwrap_or(0.0);
        let total_3d = obs.total_3d_pct.unwrap_or(fg_3d);
        let fg_compute = obs.fg_compute_pct.unwrap_or(0.0);
        let total_compute = obs.total_compute_pct.unwrap_or(fg_compute);
        let vid_dec = obs.video_decode_pct.unwrap_or(0.0);
        let vid_enc = obs.video_encode_pct.unwrap_or(0.0);
        let gpu_util = obs.gpu_util_pct.unwrap_or(0.0);
        let fg_vram = obs.fg_vram_mb.unwrap_or(0);

        let same_active_game_pid = self.state.observed_kind == WorkloadKind::Game
            && self
                .state
                .session_key
                .as_ref()
                .zip(obs.foreground.pid)
                .map(|(k, pid)| k.pid == pid)
                .unwrap_or(false);
        let has_game_fps =
            obs.fps_quality == FpsQuality::Qualified && obs.fps_p50.unwrap_or(0.0) >= 15.0;
        let has_game_load = fg_3d >= 20.0
            || has_game_fps
            || (same_active_game_pid
                && obs.pdh_quality == SignalQuality::Unavailable
                && (gpu_util >= 15.0
                    || obs.foreground.is_fullscreen_candidate
                    || explicitly_tagged_game));
        let game_context = obs.foreground.is_fullscreen_candidate
            || explicitly_tagged_game
            || has_game_fps
            || fg_3d >= 35.0;
        let game_evidence = !obs.foreground.is_own_or_shell
            && !obs.foreground.is_minimized
            && !obs.foreground.is_cloaked
            && !media_excluded
            && has_game_load
            && game_context;

        let gpu_mem_util = obs.gpu_mem_util_pct.unwrap_or(0.0);
        let nvml_compute_procs = obs.nvml_compute_procs.unwrap_or(0);
        let nvml_compute_vram = obs.nvml_compute_vram_mb.unwrap_or(0);
        let bg_ai_vram = obs.bg_ai_vram_mb.unwrap_or(0);
        let bg_ai_compute = obs.bg_ai_compute_pct.unwrap_or(0.0);
        let bg_ai_3d = obs.bg_ai_3d_pct.unwrap_or(0.0);

        // (a) NVIDIA NVML compute active (catches unfocused Ollama, llama.cpp, ComfyUI, PyTorch, WSL2 CUDA)
        let nvml_bg_ai = nvml_compute_procs > 0
            && nvml_compute_vram >= 512
            && (gpu_util >= 15.0 || gpu_mem_util >= 20.0);

        // (b) Universal AMD/NVIDIA/Intel background AI process active via WDDM PDH + Toolhelp32
        let universal_bg_ai = obs.bg_ai_process.is_some()
            && (bg_ai_compute >= 12.0
                || bg_ai_3d >= 15.0
                || (bg_ai_vram >= 1024 && (gpu_util >= 15.0 || total_compute >= 12.0)));

        // (c) Universal compute engine active
        let compute_engine_ai = total_compute >= 15.0 || fg_compute >= 15.0;

        // Foreground AI hint (idle loaded model sitting in VRAM stays cool on Desktop R1!)
        let fg_ai_hint = !fg_exe.is_empty()
            && is_known_ai_hint(fg_exe)
            && fg_vram >= 2048
            && gpu_util >= 15.0;

        let ai_evidence = nvml_bg_ai || universal_bg_ai || compute_engine_ai || fg_ai_hint;

        let media_evidence = vid_dec >= 15.0 || vid_enc >= 15.0;

        // Single continuous quiet clock predicate (ALL signals must be known and quiet).
        let input_quiet = self.idle_delay_secs > 0
            && obs
                .user_idle_secs
                .map(|s| s >= self.idle_delay_secs)
                .unwrap_or(false);
        let pdh_quiet = obs.pdh_quality == SignalQuality::Fresh
            && obs.total_3d_pct.map(|v| v < 8.0).unwrap_or(false)
            && obs.fg_3d_pct.map(|v| v < 8.0).unwrap_or(true)
            && obs.total_compute_pct.map(|v| v < 5.0).unwrap_or(false)
            && obs.fg_compute_pct.map(|v| v < 5.0).unwrap_or(true)
            && obs.video_decode_pct.map(|v| v < 10.0).unwrap_or(false)
            && obs.video_encode_pct.map(|v| v < 10.0).unwrap_or(false);
        let cpu_quiet = obs.cpu_total_pct.map(|v| v < 10.0).unwrap_or(false);

        let all_non_input_quiet = pdh_quiet && cpu_quiet && !game_evidence && !ai_evidence && !media_evidence;
        if all_non_input_quiet && self.idle_delay_secs > 0 {
            if self.state.quiet_since_ms.is_none() {
                self.state.quiet_since_ms = Some(obs.now_ms);
            }
        } else {
            self.state.quiet_since_ms = None;
        }

        let quiet_elapsed_ms = self
            .state
            .quiet_since_ms
            .map(|start| obs.now_ms.saturating_sub(start))
            .unwrap_or(0);
        let quiet_secs = quiet_elapsed_ms / 1000;
        let idle_delay_ms = self.idle_delay_secs.saturating_mul(1000);
        self.state.idle_secs_continuous = if input_quiet {
            obs.user_idle_secs.unwrap_or(0).min(quiet_secs)
        } else {
            obs.user_idle_secs.unwrap_or(0)
        };

        let idle_ready = self.idle_delay_secs > 0
            && input_quiet
            && quiet_elapsed_ms >= idle_delay_ms
            && total_3d < 8.0
            && total_compute < 5.0
            && vid_dec < 10.0
            && vid_enc < 10.0;

        // 2. Check current foreground identity for active game focus-loss grace.
        let current_session_key = match (
            obs.foreground.pid,
            obs.foreground.process_start_time_100ns,
            obs.gpu_uuid.as_deref(),
        ) {
            (Some(pid), Some(start), Some(uuid)) => Some(GameSessionKey {
                pid,
                process_start_time_100ns: start,
                gpu_uuid: uuid.to_string(),
            }),
            _ => None,
        };

        let prev_kind = self.state.observed_kind;

        // Focus-loss grace handling for active game sessions.
        if prev_kind == WorkloadKind::Game {
            let same_session = self.state.session_key.is_some()
                && self.state.session_key == current_session_key;
            if same_session
                && !obs.foreground.is_minimized
                && !obs.foreground.is_cloaked
                && !media_excluded
            {
                self.state.in_focus_grace = false;
                self.state.focus_lost_since_ms = None;
                self.exit_hold_since_ms = None;
                self.last_game_session_key = current_session_key.clone();
                self.update_game_tier_suggestion(obs, user_tag);
                self.refresh_presentation(obs);
                return self.state.clone();
            }

            // Focus switched away (Alt+Tab) or game load dropped: freeze context for 8s grace!
            let lost_since = *self.state.focus_lost_since_ms.get_or_insert(obs.now_ms);
            self.state.in_focus_grace = true;
            if obs.now_ms.saturating_sub(lost_since) < GAME_FOCUS_GRACE_MS {
                self.state.reason = format!(
                    "Game focus lost · keeping session context ({:.0}s left).",
                    (GAME_FOCUS_GRACE_MS.saturating_sub(obs.now_ms.saturating_sub(lost_since)))
                        as f64
                        / 1000.0
                );
                self.refresh_presentation(obs);
                return self.state.clone();
            }
            // Grace expired: clear game session and fall through to immediate classification.
            self.state.in_focus_grace = false;
            self.state.focus_lost_since_ms = None;
            self.state.session_key = None;
            self.state.suggested_game_tier = None;
            self.state.tier_tentative = false;
            self.state.observed_kind = WorkloadKind::Desktop;
        }

        // 3. Determine highest-priority candidate with raw evidence.
        let candidate = if game_evidence {
            WorkloadKind::Game
        } else if ai_evidence {
            WorkloadKind::LocalAi
        } else if media_evidence {
            WorkloadKind::Media
        } else if idle_ready {
            WorkloadKind::Idle
        } else {
            WorkloadKind::Desktop
        };

        let cur = self.state.observed_kind;

        // Priority ordering: higher number = higher priority.
        fn priority(k: WorkloadKind) -> u8 {
            match k {
                WorkloadKind::Idle => 0,
                WorkloadKind::Desktop => 1,
                WorkloadKind::Media => 2,
                WorkloadKind::LocalAi => 3,
                WorkloadKind::Game => 4,
            }
        }

        // Immediate wake from Idle on ANY non-idle observation (Desktop/Media/LocalAi/Game).
        if cur == WorkloadKind::Idle && candidate != WorkloadKind::Idle {
            self.state.observed_kind = candidate;
            self.state.pending_kind = None;
            self.state.pending_since_ms = None;
            self.exit_hold_since_ms = None;
            if candidate == WorkloadKind::Game {
                self.state.session_key = current_session_key.clone();
                self.last_game_session_key = current_session_key;
                self.update_game_tier_suggestion(obs, user_tag);
            }
            self.refresh_presentation(obs);
            return self.state.clone();
        }

        // Candidate matches current state: cancel pending transitions & exit holds.
        if candidate == cur {
            self.state.pending_kind = None;
            self.state.pending_since_ms = None;
            self.exit_hold_since_ms = None;
            self.refresh_presentation(obs);
            return self.state.clone();
        }

        // Higher-priority evidence ALWAYS preempts lower exit holds!
        if priority(candidate) > priority(cur) {
            self.exit_hold_since_ms = None;
            let returning_same_game = candidate == WorkloadKind::Game
                && self.last_game_session_key.is_some()
                && self.last_game_session_key == current_session_key;
            let enter_ms = match candidate {
                WorkloadKind::Game if returning_same_game => 0,
                WorkloadKind::Game => GAME_ENTER_MS,
                WorkloadKind::LocalAi => AI_ENTER_MS,
                WorkloadKind::Media => MEDIA_ENTER_MS,
                WorkloadKind::Desktop => 0,
                WorkloadKind::Idle => idle_delay_ms,
            };
            if self.state.pending_kind != Some(candidate) {
                self.state.pending_kind = Some(candidate);
                self.state.pending_since_ms = Some(obs.now_ms);
            }
            let elapsed = obs
                .now_ms
                .saturating_sub(self.state.pending_since_ms.unwrap_or(obs.now_ms));
            if elapsed >= enter_ms {
                self.state.observed_kind = candidate;
                self.state.pending_kind = None;
                self.state.pending_since_ms = None;
                if candidate == WorkloadKind::Game {
                    self.state.session_key = current_session_key.clone();
                    self.last_game_session_key = current_session_key;
                    self.update_game_tier_suggestion(obs, user_tag);
                }
            }
            self.refresh_presentation(obs);
            return self.state.clone();
        }

        // Lower-priority candidate: honor exit hold of current state.
        let exit_hold_ms = match cur {
            WorkloadKind::LocalAi => AI_EXIT_HOLD_MS,
            WorkloadKind::Media => MEDIA_EXIT_HOLD_MS,
            WorkloadKind::Desktop => {
                // Single continuous quiet clock already satisfied `idle_ready`!
                if candidate == WorkloadKind::Idle && idle_ready {
                    0
                } else {
                    u64::MAX
                }
            }
            WorkloadKind::Game => GAME_FOCUS_GRACE_MS,
            WorkloadKind::Idle => 0,
        };

        if exit_hold_ms == 0 {
            self.state.observed_kind = candidate;
            self.state.pending_kind = None;
            self.state.pending_since_ms = None;
            self.exit_hold_since_ms = None;
        } else if exit_hold_ms < u64::MAX {
            let hold_start = *self.exit_hold_since_ms.get_or_insert(obs.now_ms);
            if obs.now_ms.saturating_sub(hold_start) >= exit_hold_ms {
                self.state.observed_kind = candidate;
                self.state.pending_kind = None;
                self.state.pending_since_ms = None;
                self.exit_hold_since_ms = None;
            }
        }

        self.refresh_presentation(obs);
        self.state.clone()
    }

    fn reset_timers_after_gap(&mut self) {
        self.state.pending_kind = None;
        self.state.pending_since_ms = None;
        self.state.quiet_since_ms = None;
        self.state.focus_lost_since_ms = None;
        self.state.in_focus_grace = false;
        self.exit_hold_since_ms = None;
    }

    fn update_game_tier_suggestion(&mut self, obs: &Observation, user_tag: GameTier) {
        match user_tag {
            GameTier::Competitive => {
                self.state.suggested_game_tier = Some(ResolvedGameTier::Competitive);
                self.state.tier_tentative = false;
            }
            GameTier::Smooth => {
                self.state.suggested_game_tier = Some(ResolvedGameTier::Smooth);
                self.state.tier_tentative = false;
            }
            GameTier::Heavy => {
                self.state.suggested_game_tier = Some(ResolvedGameTier::Heavy);
                self.state.tier_tentative = false;
            }
            GameTier::Auto => {
                let hz = obs
                    .foreground
                    .refresh_hz()
                    .or_else(|| obs.active_display.as_ref().and_then(|d| d.refresh_hz()));
                let (tier, tentative) = suggest_tier_from_refresh(hz);
                self.state.suggested_game_tier = tier;
                self.state.tier_tentative = tentative;
            }
        }
    }

    fn refresh_presentation(&mut self, obs: &Observation) {
        match self.state.observed_kind {
            WorkloadKind::Idle => {
                self.state.signal = WorkloadSignal::Idle;
                self.state.label = "Idle quiet".into();
                self.state.reason = format!(
                    "Quiet for {}s with low GPU, encode, decode, and CPU.",
                    self.state.idle_secs_continuous
                );
            }
            WorkloadKind::Desktop => {
                self.state.signal = WorkloadSignal::Active;
                self.state.label = "Desktop".into();
                self.state.reason = if obs.cpu_total_pct.unwrap_or(0.0) >= 10.0 {
                    format!(
                        "Desktop active · CPU at {:.0}%.",
                        obs.cpu_total_pct.unwrap_or(0.0)
                    )
                } else if obs.video_encode_pct.unwrap_or(0.0) >= 10.0 {
                    format!(
                        "Desktop active · encode at {:.0}%.",
                        obs.video_encode_pct.unwrap_or(0.0)
                    )
                } else {
                    "Desktop active.".into()
                };
            }
            WorkloadKind::Media => {
                self.state.signal = WorkloadSignal::Active;
                self.state.label = "Media".into();
                self.state.reason = format!(
                    "Video decode {:.0}% · encode {:.0}%.",
                    obs.video_decode_pct.unwrap_or(0.0),
                    obs.video_encode_pct.unwrap_or(0.0)
                );
            }
            WorkloadKind::LocalAi => {
                self.state.signal = WorkloadSignal::Compute;
                let fg_exe = obs.foreground.exe.as_deref().unwrap_or("");
                let fg_is_ai = !fg_exe.is_empty() && is_known_ai_hint(fg_exe);
                let fg_compute = obs.fg_compute_pct.unwrap_or(0.0);
                let total_compute = obs.total_compute_pct.unwrap_or(fg_compute);
                let gpu_util = obs.gpu_util_pct.unwrap_or(0.0);
                let mem_util = obs.gpu_mem_util_pct.unwrap_or(0.0);
                let nvml_procs = obs.nvml_compute_procs.unwrap_or(0);
                let bg_proc = obs.bg_ai_process.as_deref().filter(|s| !s.is_empty());

                if fg_is_ai {
                    self.state.label = "Local AI".into();
                } else if let Some(proc_name) = bg_proc {
                    self.state.label = format!("Local AI · {proc_name}");
                } else if nvml_procs > 0 || (total_compute >= 15.0 && fg_compute < 15.0) {
                    self.state.label = "Local AI (Background)".into();
                } else {
                    self.state.label = "Local AI".into();
                }

                let mut parts: Vec<String> = Vec::new();
                if let Some(proc_name) = bg_proc.filter(|_| !fg_is_ai) {
                    parts.push(format!("bg {proc_name}"));
                }
                if total_compute >= 1.0 {
                    parts.push(format!("compute {total_compute:.0}%"));
                } else if obs.bg_ai_3d_pct.unwrap_or(0.0) >= 1.0 {
                    parts.push(format!("3D {:.0}%", obs.bg_ai_3d_pct.unwrap_or(0.0)));
                }
                if gpu_util >= 1.0 {
                    parts.push(format!("GPU {gpu_util:.0}%"));
                }
                if mem_util >= 1.0 {
                    parts.push(format!("mem {mem_util:.0}%"));
                }
                let vram_mb = obs.bg_ai_vram_mb.or(obs.nvml_compute_vram_mb).unwrap_or(0);
                if vram_mb >= 512 {
                    parts.push(format!("{:.1} GB VRAM", vram_mb as f64 / 1024.0));
                }
                self.state.reason = if parts.is_empty() {
                    "Local AI workload active.".into()
                } else {
                    format!("{} active.", parts.join(" · "))
                };
            }
            WorkloadKind::Game => {
                self.state.signal = if self.state.in_focus_grace {
                    WorkloadSignal::Attention
                } else {
                    WorkloadSignal::Active
                };
                let tier_label = match self.state.suggested_game_tier {
                    Some(ResolvedGameTier::Competitive) => "Competitive",
                    Some(ResolvedGameTier::Smooth) if self.state.tier_tentative => {
                        "Smooth (suggested)"
                    }
                    Some(ResolvedGameTier::Smooth) => "Smooth",
                    Some(ResolvedGameTier::Heavy) => "Heavy",
                    None => "Detected",
                };
                self.state.label = format!("Gaming · {tier_label}");
                if self.state.in_focus_grace {
                    // Keep the grace countdown reason already formatted.
                } else if let Some(exe) = obs.foreground.exe.as_deref() {
                    self.state.reason = format!("Active game {exe} ({tier_label}).");
                } else {
                    self.state.reason = format!("Active game ({tier_label}).");
                }
            }
        }
    }
}
