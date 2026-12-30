use serde::{Deserialize, Serialize};

pub const V3_SCHEMA_VERSION: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GpuVendor {
    Nvidia,
    Amd,
    Intel,
    Unknown,
}

impl Default for GpuVendor {
    fn default() -> Self {
        Self::Unknown
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PciBusId {
    pub domain: u32,
    pub bus: u32,
    pub device: u32,
    pub function: u32,
}

impl PciBusId {
    pub fn format_bdf(&self) -> String {
        format!(
            "{:04X}:{:02X}:{:02X}.{:X}",
            self.domain, self.bus, self.device, self.function
        )
    }
}

/// Discovered GPU capabilities in exact hardware units (milliwatts / MHz).
/// Unknown fields are strictly `None`, never coerced to `0`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceCapabilities {
    pub vendor: GpuVendor,
    pub name: String,
    pub uuid: String,
    pub index: u32,
    pub pci_bus: Option<PciBusId>,
    pub adapter_luid: Option<(i32, u32)>,
    pub driver_generation: Option<String>,
    pub is_laptop_or_integrated: bool,
    pub min_power_mw: Option<u32>,
    pub default_power_mw: Option<u32>,
    pub max_power_mw: Option<u32>,
    pub current_power_limit_mw: Option<u32>,
    pub min_clock_mhz: Option<u32>,
    pub max_clock_mhz: Option<u32>,
    pub vram_total_mb: Option<u64>,
    #[serde(default)]
    pub thermal_target_c: Option<f64>,
    #[serde(default)]
    pub thermal_slowdown_c: Option<f64>,
    pub can_query_temp: bool,
    pub can_query_power: bool,
    pub can_query_clock: bool,
    pub can_query_util: bool,
    pub can_query_pstate: bool,
    pub can_set_power_limit: bool,
    pub can_lock_clocks: bool,
}

impl Default for DeviceCapabilities {
    fn default() -> Self {
        Self {
            vendor: GpuVendor::Unknown,
            name: "Unknown GPU".into(),
            uuid: String::new(),
            index: 0,
            pci_bus: None,
            adapter_luid: None,
            driver_generation: None,
            is_laptop_or_integrated: false,
            min_power_mw: None,
            default_power_mw: None,
            max_power_mw: None,
            current_power_limit_mw: None,
            min_clock_mhz: None,
            max_clock_mhz: None,
            vram_total_mb: None,
            thermal_target_c: None,
            thermal_slowdown_c: None,
            can_query_temp: false,
            can_query_power: false,
            can_query_clock: false,
            can_query_util: false,
            can_query_pstate: false,
            can_set_power_limit: false,
            can_lock_clocks: false,
        }
    }
}

impl DeviceCapabilities {
    /// Validate `0 < min_mw <= default_mw <= max_mw`.
    pub fn has_valid_power_envelope(&self) -> bool {
        match (self.min_power_mw, self.default_power_mw, self.max_power_mw) {
            (Some(min_mw), Some(def_mw), Some(max_mw)) => {
                min_mw > 0 && min_mw <= def_mw && def_mw <= max_mw
            }
            _ => false,
        }
    }

    pub fn valid_power_bounds_mw(&self) -> Option<(u32, u32, u32)> {
        if self.has_valid_power_envelope() {
            Some((
                self.min_power_mw?,
                self.default_power_mw?,
                self.max_power_mw?,
            ))
        } else {
            None
        }
    }

    pub fn valid_clock_bounds_mhz(&self) -> Option<(u32, u32)> {
        match self.max_clock_mhz {
            Some(max_clk) if max_clk > 0 => {
                let min_clk = self.min_clock_mhz.unwrap_or(0).min(max_clk);
                Some((min_clk, max_clk))
            }
            _ => None,
        }
    }
}

/// Explicit rung intent. `R0` is modeled as `Release` (never a numeric minimum)
/// so a thermal clock ceiling can never be bypassed by unlocking clocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum RungIntent {
    Release {
        power_limit_mw: Option<u32>,
    },
    Cap {
        max_clock_mhz: Option<u32>,
        power_limit_mw: Option<u32>,
    },
    Unlocked {
        power_limit_mw: Option<u32>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NormalizedRung {
    pub index: u8,
    pub code: String,
    pub label: String,
    pub detail: String,
    pub intent: RungIntent,
    pub available: bool,
    pub collapsed_into: Option<u8>,
}

fn round_mw_to_watt(mw: u64, min_mw: u32, max_mw: u32) -> u32 {
    let rounded = ((mw + 500) / 1000) * 1000;
    (rounded as u32).clamp(min_mw, max_mw)
}

fn round_mhz_step10(mhz: f64, min_clk: u32, max_clk: u32) -> u32 {
    let rounded = ((mhz + 5.0) / 10.0).floor() as u32 * 10;
    rounded.clamp(min_clk, max_clk)
}

/// Derive normalized `R0..R5` rungs from discovered hardware capabilities.
///
/// Exact power rule (V3-BUILD-PLAN.md §1.5):
/// - `R0`: `Release` intent (power hint `min_mw`, never a locked clock floor)
/// - `R1`: `min_mw`, ~50% `max_clock_mhz`
/// - `R2`: `min_mw`, ~60% `max_clock_mhz`
/// - `R3`: `min_mw + 15% * (default_mw - min_mw)` rounded to 1 W (1000 mW), ~70% `max_clock_mhz`
/// - `R4`: `min_mw + 50% * (default_mw - min_mw)` rounded to 1 W (1000 mW), ~82% `max_clock_mhz`
/// - `R5`: `Unlocked` at `default_mw`
///
/// Collapsed duplicate capped rungs are marked `available = false` with `collapsed_into`.
pub fn derive_rungs(caps: &DeviceCapabilities) -> [NormalizedRung; 6] {
    let pwr = caps.valid_power_bounds_mw();
    let clk = caps.valid_clock_bounds_mhz();

    let (r0_pwr, r1_pwr, r2_pwr, r3_pwr, r4_pwr, r5_pwr) = match pwr {
        Some((min_mw, def_mw, _max_mw)) => {
            let span = def_mw.saturating_sub(min_mw) as u64;
            let r3 = round_mw_to_watt(min_mw as u64 + (span * 15) / 100, min_mw, def_mw);
            let r4 = round_mw_to_watt(min_mw as u64 + (span * 50) / 100, min_mw, def_mw);
            (
                Some(min_mw),
                Some(min_mw),
                Some(min_mw),
                Some(r3),
                Some(r4),
                Some(def_mw),
            )
        }
        None => (None, None, None, None, None, None),
    };

    let (r1_clk, r2_clk, r3_clk, r4_clk) = match clk {
        Some((min_clk, max_clk)) => {
            let f = max_clk as f64;
            (
                Some(round_mhz_step10(f * 0.50, min_clk, max_clk)),
                Some(round_mhz_step10(f * 0.60, min_clk, max_clk)),
                Some(round_mhz_step10(f * 0.70, min_clk, max_clk)),
                Some(round_mhz_step10(f * 0.82, min_clk, max_clk)),
            )
        }
        None => (None, None, None, None),
    };

    let mut rungs = [
        NormalizedRung {
            index: 0,
            code: "R0".into(),
            label: "Idle quiet".into(),
            detail: "R0 · Idle quiet · Release clocks when settled".into(),
            intent: RungIntent::Release {
                power_limit_mw: r0_pwr,
            },
            available: true,
            collapsed_into: None,
        },
        NormalizedRung {
            index: 1,
            code: "R1".into(),
            label: "Cool".into(),
            detail: "R1 · Cool · 50% clock cap".into(),
            intent: RungIntent::Cap {
                max_clock_mhz: r1_clk,
                power_limit_mw: r1_pwr,
            },
            available: r1_clk.is_some() || r1_pwr.is_some(),
            collapsed_into: None,
        },
        NormalizedRung {
            index: 2,
            code: "R2".into(),
            label: "Balanced".into(),
            detail: "R2 · Balanced · 60% clock cap".into(),
            intent: RungIntent::Cap {
                max_clock_mhz: r2_clk,
                power_limit_mw: r2_pwr,
            },
            available: r2_clk.is_some() || r2_pwr.is_some(),
            collapsed_into: None,
        },
        NormalizedRung {
            index: 3,
            code: "R3".into(),
            label: "Efficiency".into(),
            detail: "R3 · Efficiency · 70% clock cap".into(),
            intent: RungIntent::Cap {
                max_clock_mhz: r3_clk,
                power_limit_mw: r3_pwr,
            },
            available: r3_clk.is_some() || r3_pwr.is_some(),
            collapsed_into: None,
        },
        NormalizedRung {
            index: 4,
            code: "R4".into(),
            label: "High".into(),
            detail: "R4 · High · 82% clock cap".into(),
            intent: RungIntent::Cap {
                max_clock_mhz: r4_clk,
                power_limit_mw: r4_pwr,
            },
            available: r4_clk.is_some() || r4_pwr.is_some(),
            collapsed_into: None,
        },
        NormalizedRung {
            index: 5,
            code: "R5".into(),
            label: "Unlocked".into(),
            detail: "R5 · Unlocked · Full default envelope".into(),
            intent: RungIntent::Unlocked {
                power_limit_mw: r5_pwr,
            },
            available: true,
            collapsed_into: None,
        },
    ];

    // Deduplicate collapsed capped rungs (R1..R4).
    let mut last_seen: Option<(u8, RungIntent)> = None;
    for rung in &mut rungs[1..=4] {
        if !rung.available {
            continue;
        }
        if let Some((prev_idx, prev_intent)) = last_seen {
            if prev_intent == rung.intent {
                rung.available = false;
                rung.collapsed_into = Some(prev_idx);
                continue;
            }
        }
        last_seen = Some((rung.index, rung.intent));
    }

    rungs
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FpsQuality {
    Qualified,
    Warming,
    Unavailable,
    Stale,
    Denied,
    Lost,
}

impl Default for FpsQuality {
    fn default() -> Self {
        Self::Unavailable
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SignalQuality {
    Fresh,
    Warming,
    Stale,
    Unavailable,
    Denied,
    Lost,
}

impl Default for SignalQuality {
    fn default() -> Self {
        Self::Unavailable
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkloadKind {
    Idle,
    Desktop,
    Media,
    LocalAi,
    Game,
}

impl Default for WorkloadKind {
    fn default() -> Self {
        Self::Desktop
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkloadSignal {
    Idle,
    Active,
    Compute,
    Attention,
}

impl Default for WorkloadSignal {
    fn default() -> Self {
        Self::Active
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GameTier {
    Auto,
    Competitive,
    Smooth,
    Heavy,
}

impl Default for GameTier {
    fn default() -> Self {
        Self::Auto
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ResolvedGameTier {
    Competitive,
    Smooth,
    Heavy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AiMode {
    Efficiency,
    Max,
    Whisper,
}

impl Default for AiMode {
    fn default() -> Self {
        Self::Efficiency
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ControlMode {
    Auto,
    Manual,
}

impl Default for ControlMode {
    fn default() -> Self {
        Self::Auto
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThermalThresholds {
    pub r4_c: f64,
    pub r3_c: f64,
    pub r2_c: f64,
    pub r1_c: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ThermalPreset {
    Cool72,
    Balanced76,
    High80,
    Open,
}

impl Default for ThermalPreset {
    fn default() -> Self {
        Self::Balanced76
    }
}

impl ThermalPreset {
    /// Resolve hardware-derived 4-step (`R4 -> R3 -> R2 -> R1`) thermal thresholds in °C.
    /// Returns `None` for `Open` (VBIOS handles thermals; auto downshift stays active).
    pub fn resolve_thresholds(
        self,
        gpu_target_c: Option<f64>,
        gpu_slowdown_c: Option<f64>,
    ) -> Option<ThermalThresholds> {
        if matches!(self, Self::Open) {
            return None;
        }
        let target = gpu_target_c.unwrap_or(83.0).clamp(70.0, 95.0);
        let slowdown = gpu_slowdown_c.unwrap_or(target + 10.0).max(target + 5.0);
        let base = match self {
            Self::Cool72 => (target - 7.0).clamp(68.0, slowdown - 12.0),
            Self::Balanced76 => (target - 3.0).clamp(72.0, slowdown - 8.0),
            Self::High80 => target.min(slowdown - 5.0),
            Self::Open => return None,
        };
        Some(ThermalThresholds {
            r4_c: base,
            r3_c: (base + 3.0).min(slowdown - 4.0),
            r2_c: (base + 6.0).min(slowdown - 3.0),
            r1_c: (base + 9.0).min(slowdown - 2.0),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum IslandPlacement {
    BottomRight,
    TopCenter,
}

impl Default for IslandPlacement {
    fn default() -> Self {
        Self::BottomRight
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum IslandBehavior {
    Hover,
    Click,
    Off,
}

impl Default for IslandBehavior {
    fn default() -> Self {
        Self::Hover
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ThemeMode {
    System,
    Dark,
    Light,
}

impl Default for ThemeMode {
    fn default() -> Self {
        Self::System
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AccentColor {
    WinBlue,
    ArkeCopper,
    Graphite,
    SlateIndigo,
    DeepPine,
}

impl Default for AccentColor {
    fn default() -> Self {
        Self::ArkeCopper
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GlassMaterial {
    Acrylic,
    Mica,
    Solid,
}

impl Default for GlassMaterial {
    fn default() -> Self {
        Self::Acrylic
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GameSessionKey {
    pub pid: u32,
    pub process_start_time_100ns: u64,
    pub gpu_uuid: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayInfo {
    pub id: String,
    pub name: String,
    pub primary: bool,
    pub width: u32,
    pub height: u32,
    pub refresh_num: u32,
    pub refresh_den: u32,
    pub dpi: u32,
    pub rc_work: (i32, i32, i32, i32),
    pub rc_monitor: (i32, i32, i32, i32),
}

impl DisplayInfo {
    pub fn refresh_hz(&self) -> Option<f64> {
        if self.refresh_num > 0 && self.refresh_den > 0 {
            Some(self.refresh_num as f64 / self.refresh_den as f64)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForegroundContext {
    pub pid: Option<u32>,
    pub process_start_time_100ns: Option<u64>,
    pub exe: Option<String>,
    pub is_fullscreen_candidate: bool,
    #[serde(default)]
    pub is_exclusive_fullscreen: bool,
    pub is_cloaked: bool,
    pub is_minimized: bool,
    pub is_own_or_shell: bool,
    pub display_id: Option<String>,
    pub refresh_num: Option<u32>,
    pub refresh_den: Option<u32>,
}

impl ForegroundContext {
    pub fn refresh_hz(&self) -> Option<f64> {
        match (self.refresh_num, self.refresh_den) {
            (Some(n), Some(d)) if n > 0 && d > 0 => Some(n as f64 / d as f64),
            _ => None,
        }
    }
}

/// Quality-tagged, monotonic-timestamped observation consumed by the pure classifier & governor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Observation {
    pub now_ms: u64,
    pub session_discontinuity: bool,
    pub gpu_uuid: Option<String>,
    pub gpu_temp_c: Option<f64>,
    pub gpu_temp_quality: SignalQuality,
    pub gpu_power_mw: Option<u32>,
    pub gpu_power_limit_mw: Option<u32>,
    pub gpu_clock_mhz: Option<u32>,
    pub gpu_pstate: Option<u8>,
    pub gpu_util_pct: Option<f64>,
    pub nvml_quality: SignalQuality,
    pub cpu_total_pct: Option<f64>,
    pub cpu_top_core_pct: Option<f64>,
    pub user_idle_secs: Option<u64>,
    pub fg_3d_pct: Option<f64>,
    pub total_3d_pct: Option<f64>,
    pub fg_compute_pct: Option<f64>,
    pub total_compute_pct: Option<f64>,
    pub video_decode_pct: Option<f64>,
    pub video_encode_pct: Option<f64>,
    pub fg_vram_mb: Option<u64>,
    #[serde(default)]
    pub nvml_compute_procs: Option<u32>,
    #[serde(default)]
    pub nvml_compute_vram_mb: Option<u64>,
    #[serde(default)]
    pub gpu_mem_util_pct: Option<f64>,
    #[serde(default)]
    pub bg_ai_process: Option<String>,
    #[serde(default)]
    pub bg_ai_vram_mb: Option<u64>,
    #[serde(default)]
    pub bg_ai_compute_pct: Option<f64>,
    #[serde(default)]
    pub bg_ai_3d_pct: Option<f64>,
    pub pdh_quality: SignalQuality,
    pub fps_p50: Option<f64>,
    pub fps_low_p99: Option<f64>,
    pub fps_interval_count: u32,
    pub fps_window_ms: u64,
    pub fps_quality: FpsQuality,
    pub fps_resize_gap: bool,
    pub fps_frame_gen_or_cap_suspected: bool,
    pub shared_gpu_busy: bool,
    pub foreground: ForegroundContext,
    pub active_display: Option<DisplayInfo>,
}

impl Default for Observation {
    fn default() -> Self {
        Self {
            now_ms: 0,
            session_discontinuity: false,
            gpu_uuid: None,
            gpu_temp_c: None,
            gpu_temp_quality: SignalQuality::Unavailable,
            gpu_power_mw: None,
            gpu_power_limit_mw: None,
            gpu_clock_mhz: None,
            gpu_pstate: None,
            gpu_util_pct: None,
            nvml_quality: SignalQuality::Unavailable,
            cpu_total_pct: None,
            cpu_top_core_pct: None,
            user_idle_secs: None,
            fg_3d_pct: None,
            total_3d_pct: None,
            fg_compute_pct: None,
            total_compute_pct: None,
            video_decode_pct: None,
            video_encode_pct: None,
            fg_vram_mb: None,
            nvml_compute_procs: None,
            nvml_compute_vram_mb: None,
            gpu_mem_util_pct: None,
            bg_ai_process: None,
            bg_ai_vram_mb: None,
            bg_ai_compute_pct: None,
            bg_ai_3d_pct: None,
            pdh_quality: SignalQuality::Unavailable,
            fps_p50: None,
            fps_low_p99: None,
            fps_interval_count: 0,
            fps_window_ms: 0,
            fps_quality: FpsQuality::Unavailable,
            fps_resize_gap: false,
            fps_frame_gen_or_cap_suspected: false,
            shared_gpu_busy: false,
            foreground: ForegroundContext::default(),
            active_display: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkloadState {
    pub observed_kind: WorkloadKind,
    pub pending_kind: Option<WorkloadKind>,
    pub pending_since_ms: Option<u64>,
    pub in_focus_grace: bool,
    pub focus_lost_since_ms: Option<u64>,
    pub quiet_since_ms: Option<u64>,
    pub idle_secs_continuous: u64,
    pub session_key: Option<GameSessionKey>,
    pub is_media_excluded: bool,
    pub suggested_game_tier: Option<ResolvedGameTier>,
    pub tier_tentative: bool,
    pub signal: WorkloadSignal,
    pub label: String,
    pub reason: String,
}

impl Default for WorkloadState {
    fn default() -> Self {
        Self {
            observed_kind: WorkloadKind::Desktop,
            pending_kind: None,
            pending_since_ms: None,
            in_focus_grace: false,
            focus_lost_since_ms: None,
            quiet_since_ms: None,
            idle_secs_continuous: 0,
            session_key: None,
            is_media_excluded: false,
            suggested_game_tier: None,
            tier_tentative: false,
            signal: WorkloadSignal::Active,
            label: "Desktop".into(),
            reason: "Waiting for settled observation.".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConstrainedTarget {
    pub rung: u8,
    pub intent: RungIntent,
    pub max_clock_mhz: Option<u32>,
    pub power_limit_mw: Option<u32>,
    pub ceiling_rung: Option<u8>,
    pub clamped_by_thermal: bool,
    pub thermal_blocked_release: bool,
    pub protection_unavailable: bool,
    pub blocked_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GovernorPhase {
    #[default]
    Idle,
    Calibrating,
    Cruising,
    Upshifting,
    Downshifting,
    Stabilized,
    ThermalLimit,
    Locked,
}

impl GovernorPhase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "",
            Self::Calibrating => "Calibrating",
            Self::Cruising => "Cruising",
            Self::Upshifting => "Upshifting",
            Self::Downshifting => "Downshifting",
            Self::Stabilized => "Stabilized",
            Self::ThermalLimit => "Thermal limit",
            Self::Locked => "Locked",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GovernorDecision {
    pub observed_workload: WorkloadKind,
    pub control_mode: ControlMode,
    pub user_intent_rung: Option<u8>,
    pub proposed_rung: u8,
    pub ceiling_rung: Option<u8>,
    pub effective_rung: u8,
    pub constrained: ConstrainedTarget,
    pub verified_rung: Option<u8>,
    pub is_dry_run: bool,
    pub is_clamped: bool,
    pub is_stabilized: bool,
    pub is_frozen: bool,
    pub freeze_reason: Option<String>,
    pub cpu_bottleneck_uncertain: bool,
    pub resolved_game_tier: Option<ResolvedGameTier>,
    pub tier_tentative: bool,
    #[serde(default)]
    pub phase: GovernorPhase,
    #[serde(default)]
    pub phase_label: String,
    #[serde(default)]
    pub target_fps: Option<f64>,
    #[serde(default)]
    pub learned_rung_update: Option<(String, u8)>,
    pub reason: String,
    pub dry_run_line: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionLogEntry {
    pub timestamp_ms: u64,
    pub time: String,
    pub rung: String,
    pub simulated: bool,
    pub reason: String,
}

/// Compact immutable summary consumed by the static native fullscreen preview surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IslandSummary {
    pub workload_label: String,
    pub signal: WorkloadSignal,
    pub rung_code: String,
    pub is_dry_run: bool,
    pub is_clamped: bool,
    pub is_stabilized: bool,
    #[serde(default)]
    pub phase: GovernorPhase,
    #[serde(default)]
    pub phase_label: String,
    pub metric_text: String,
    pub stale: bool,
    pub reason: String,
}
