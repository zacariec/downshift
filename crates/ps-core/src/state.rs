use crate::profile::ProfileId;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Seconds between 0001-01-01T00:00:00Z (.NET DateTime.Ticks epoch) and 1970-01-01T00:00:00Z (Unix).
pub const DOTNET_TO_UNIX_EPOCH_SECS: i64 = 62_135_596_800;

/// Compute the same Boot stamp integer as v1 `WindowsPc.BootStamp()`.
pub fn compute_boot_stamp(unix_now_secs: i64, uptime_secs: u64) -> i64 {
    (unix_now_secs + DOTNET_TO_UNIX_EPOCH_SECS) - (uptime_secs as i64)
}

/// 100% JSON-compatible with v1 `%LocalAppData%\Downshift\saved-state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SavedState {
    pub original_power_plan: String,
    #[serde(default = "default_gpu_limit")]
    pub original_gpu_power_limit_w: u32,
    pub active_mode: String,
    #[serde(default)]
    pub saved_at: String,
    #[serde(default)]
    pub boot: i64,
    #[serde(default)]
    pub wow_pending: bool,
    #[serde(skip)]
    pub imported: bool,
}

fn default_gpu_limit() -> u32 {
    600
}

fn default_true() -> bool {
    true
}

impl SavedState {
    pub fn original_guid(&self) -> Option<Uuid> {
        Uuid::parse_str(self.original_power_plan.trim())
            .ok()
            .filter(|g| !g.is_nil())
    }

    pub fn active_profile(&self) -> Option<ProfileId> {
        ProfileId::from_id_str(&self.active_mode)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum SwitchMode {
    Auto,
    Pinned,
}

impl Default for SwitchMode {
    fn default() -> Self {
        SwitchMode::Auto
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemePreference {
    System,
    Dark,
    Light,
}

impl Default for ThemePreference {
    fn default() -> Self {
        ThemePreference::System
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RuleMatchKind {
    ForegroundWindow,
    AnyWowClient,
    ProcessRunning,
    LocalAiCompute,
    GpuHeavyLoad,
    DesktopIdle,
}

impl RuleMatchKind {
    pub fn label(&self) -> &'static str {
        match self {
            RuleMatchKind::ForegroundWindow => "Foreground window",
            RuleMatchKind::AnyWowClient => "Any WoW client open",
            RuleMatchKind::ProcessRunning => "Process running",
            RuleMatchKind::LocalAiCompute => "Local AI compute",
            RuleMatchKind::GpuHeavyLoad => "Fallback heavy load",
            RuleMatchKind::DesktopIdle => "Default fallback",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoRule {
    pub id: String,
    pub priority: u32,
    pub trigger: String,
    pub match_kind: RuleMatchKind,
    pub profile_id: ProfileId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_watts: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_clock_mhz: Option<u32>,
    pub enabled: bool,
}

impl AutoRule {
    pub fn defaults() -> Vec<AutoRule> {
        vec![
            AutoRule {
                id: "r1".into(),
                priority: 1,
                trigger: "cs2.exe".into(),
                match_kind: RuleMatchKind::ForegroundWindow,
                profile_id: ProfileId::CS2Cool,
                custom_watts: None,
                custom_clock_mhz: None,
                enabled: true,
            },
            AutoRule {
                id: "r2".into(),
                priority: 2,
                trigger: "Wow*.exe".into(),
                match_kind: RuleMatchKind::AnyWowClient,
                profile_id: ProfileId::Cool,
                custom_watts: None,
                custom_clock_mhz: None,
                enabled: true,
            },
            AutoRule {
                id: "r3".into(),
                priority: 3,
                trigger: "llama-server / ollama / klein".into(),
                match_kind: RuleMatchKind::LocalAiCompute,
                profile_id: ProfileId::General,
                custom_watts: None,
                custom_clock_mhz: None,
                enabled: true,
            },
            AutoRule {
                id: "r4".into(),
                priority: 4,
                trigger: "3D games (GPU > 85% for 30s)".into(),
                match_kind: RuleMatchKind::GpuHeavyLoad,
                profile_id: ProfileId::Cool,
                custom_watts: None,
                custom_clock_mhz: None,
                enabled: true,
            },
            AutoRule {
                id: "r5".into(),
                priority: 5,
                trigger: "Desktop idle".into(),
                match_kind: RuleMatchKind::DesktopIdle,
                profile_id: ProfileId::Normal,
                custom_watts: None,
                custom_clock_mhz: None,
                enabled: true,
            },
        ]
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThermalStep {
    pub tier: u8,
    pub label: String,
    pub condition_label: String,
    pub threshold_c: f64,
    pub clock_cap_mhz: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThermalConfig {
    pub enabled: bool,
    pub steps: Vec<ThermalStep>,
    pub step_up_temp_c: f64,
    pub hysteresis_sec: u64,
    pub verified_clock_offset: bool,
}

impl Default for ThermalConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            steps: vec![
                ThermalStep {
                    tier: 0,
                    label: "Nominal cooling".into(),
                    condition_label: "65 °C or below".into(),
                    threshold_c: 65.0,
                    clock_cap_mhz: 2100,
                },
                ThermalStep {
                    tier: 1,
                    label: "Step-down 1".into(),
                    condition_label: "Above 68 °C".into(),
                    threshold_c: 68.0,
                    clock_cap_mhz: 1800,
                },
                ThermalStep {
                    tier: 2,
                    label: "Step-down 2 (Deep cool)".into(),
                    condition_label: "Above 74 °C".into(),
                    threshold_c: 74.0,
                    clock_cap_mhz: 1500,
                },
            ],
            step_up_temp_c: 65.0,
            hysteresis_sec: 45,
            verified_clock_offset: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IoPackConfig {
    pub disable_usb_selective_suspend: bool,
    pub disable_pcie_aspm: bool,
    pub disable_usb3_lpm: bool,
    pub guard_corsair_slipstream: bool,
    pub keep_balanced_core_parking: bool,
}

impl Default for IoPackConfig {
    fn default() -> Self {
        Self {
            disable_usb_selective_suspend: true,
            disable_pcie_aspm: true,
            disable_usb3_lpm: true,
            guard_corsair_slipstream: true,
            keep_balanced_core_parking: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    #[serde(default)]
    pub mode: SwitchMode,
    #[serde(default)]
    pub pinned_profile: Option<ProfileId>,
    #[serde(default)]
    pub theme: ThemePreference,
    #[serde(default = "default_true")]
    pub notify_on_profile_change: bool,
    #[serde(default)]
    pub thermal: ThermalConfig,
    #[serde(default)]
    pub io_pack: IoPackConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            mode: SwitchMode::Auto,
            pinned_profile: None,
            theme: ThemePreference::System,
            notify_on_profile_change: true,
            thermal: ThermalConfig::default(),
            io_pack: IoPackConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BottleneckKind {
    GpuBound,
    CpuBound,
    LightCpu,
}

impl BottleneckKind {
    pub fn label(self) -> &'static str {
        match self {
            BottleneckKind::GpuBound => "GPU-bound",
            BottleneckKind::CpuBound => "CPU-bound",
            BottleneckKind::LightCpu => "Light / CPU",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DraftStatus {
    Ready,
    Saved,
    Ignored,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GameDraft {
    pub id: String,
    pub game_name: String,
    pub exe_name: String,
    pub bottleneck: BottleneckKind,
    pub p95_watts: f64,
    pub p95_temp_c: f64,
    pub median_gpu_util_pct: f64,
    pub median_top_cpu_pct: f64,
    pub median_etw_fps: Option<f64>,
    pub sample_count: usize,
    pub duration_sec: u64,
    pub suggested_profile: ProfileId,
    pub suggested_watts: u32,
    pub suggested_clock_mhz: u32,
    pub explanation: String,
    pub status: DraftStatus,
}
