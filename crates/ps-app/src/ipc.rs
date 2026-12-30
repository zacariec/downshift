//! V3.5 UI contract matching `docs/V3-BUILD-PLAN.md §2` and `slint_bridge.rs`.
//! All JSON keys use `camelCase`.

use ps_core::{
    AccentColor, AiMode, ControlMode, FpsQuality, GameTier, GlassMaterial, GovernorPhase,
    IslandBehavior, IslandPlacement, ThemeMode, ThermalPreset, WorkloadKind, WorkloadSignal,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiNotice {
    pub text: String,
    pub warn: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiWorkload {
    pub kind: WorkloadKind,
    pub label: String,
    pub signal: WorkloadSignal,
    pub mode_group: Option<String>,
    pub active_mode: Option<String>,
    pub foreground_app: Option<String>,
    pub display_label: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiRungItem {
    pub index: u8,
    pub code: String,
    pub label: String,
    pub detail: String,
    pub available: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiRungState {
    pub control_mode: ControlMode,
    pub active_rung: u8,
    pub proposed_rung: u8,
    pub ceiling_rung: Option<u8>,
    pub is_dry_run: bool,
    pub is_clamped: bool,
    pub is_stabilized: bool,
    pub phase: GovernorPhase,
    pub phase_label: String,
    pub target_fps: Option<f64>,
    pub reason: String,
    pub dry_run_line: String,
    pub rungs: Vec<UiRungItem>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiTelemetry {
    pub temp_c: Option<f64>,
    pub power_w: Option<f64>,
    pub fps: Option<f64>,
    pub fps_low_p99: Option<f64>,
    pub fps_quality: FpsQuality,
    pub gpu_util_pct: Option<f64>,
    pub cpu_total_pct: Option<f64>,
    pub third_metric_kind: String, // "fps" | "gpuLoad"
    pub stale: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiDecisionRow {
    pub time: String,
    pub rung: String,
    pub simulated: bool,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiDisplayRow {
    pub id: String,
    pub name: String,
    pub primary: bool,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: Option<f64>,
    pub default_tier: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiGameRuleRow {
    pub id: String,
    pub exe: String,
    pub tier: GameTier,
    pub hint: Option<String>,
    pub learned_rung: Option<u8>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiCapabilities {
    pub gpu_name: String,
    pub gpu_status: String,
    pub nvml_status: String,
    pub etw_status: String,
    pub pdh_status: String,
    pub cpu_epp_status: String,
    pub admin_status: String,
    pub hotkey_status: String,
    pub same_screen_preview_status: String,
    #[serde(default)]
    pub thermal_target_c: Option<f64>,
    #[serde(default)]
    pub thermal_slowdown_c: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiSettings {
    pub island_behavior: IslandBehavior,
    pub island_placement: IslandPlacement,
    pub auto_hide_fullscreen: bool,
    pub living_presence: bool,
    pub gear_shift_toast: bool,
    pub fullscreen_hotkey_enabled: bool,
    pub fullscreen_hotkey_chord: String,
    pub fullscreen_hotkey_error: Option<String>,
    pub theme: ThemeMode,
    pub accent: AccentColor,
    pub glass: GlassMaterial,
    pub thermal_preset: ThermalPreset,
    pub dry_run: bool,
    pub dry_run_locked_reason: Option<String>,
    pub ai_mode: AiMode,
    pub idle_delay_secs: u64,
    pub p8_safe_idle: bool,
    pub nvenc_stream_bonus: bool,
    pub io_stability_pack: bool,
    pub wireless_receiver: String,
    pub update_remind_hours: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiAbout {
    pub version: String,
    pub build_sha: String,
    pub repo: String,
    pub repo_url: String,
    pub update_status: String,
    pub latest_version: Option<String>,
    pub release_notes: Option<String>,
    pub release_url: Option<String>,
    pub download_progress: Option<u8>,
    pub error: Option<String>,
    pub last_checked: Option<String>,
    pub auto_check_updates: bool,
    pub ignored_version: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct V3UiSnapshot {
    pub schema_version: u32,
    pub mode: String, // "observeOnly"
    pub surface: String,
    pub resolved_theme: String,
    pub busy: bool,
    pub workload: UiWorkload,
    pub rung: UiRungState,
    pub telemetry: UiTelemetry,
    pub recent_decisions: Vec<UiDecisionRow>,
    pub displays: Vec<UiDisplayRow>,
    pub game_rules: Vec<UiGameRuleRow>,
    pub capabilities: UiCapabilities,
    pub settings: UiSettings,
    pub about: UiAbout,
    pub notice: Option<UiNotice>,
    pub requested_page: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum V3UiCommand {
    Ready {
        #[allow(dead_code)]
        surface: String,
    },
    SetControlMode {
        mode: ControlMode,
    },
    SelectRung {
        rung: u8,
    },
    SetGameMode {
        mode: String,
    },
    SetAiMode {
        mode: AiMode,
    },
    SetGameRuleTier {
        exe: String,
        tier: GameTier,
    },
    SetIdleDelay {
        seconds: u64,
    },
    SetIslandBehavior {
        behavior: IslandBehavior,
    },
    SetIslandPlacement {
        placement: IslandPlacement,
    },
    SetLivingPresence {
        enabled: bool,
    },
    SetGearShiftToast {
        enabled: bool,
    },
    SetFullscreenHotkey {
        enabled: bool,
        modifiers: u32,
        vk: u32,
        #[allow(dead_code)]
        label: String,
    },
    ClearFullscreenHotkey,
    SetTheme {
        theme: ThemeMode,
    },
    SetAccent {
        accent: AccentColor,
    },
    SetGlass {
        glass: GlassMaterial,
    },
    SetThermalPreset {
        preset: ThermalPreset,
    },
    SetDryRun {
        enabled: bool,
    },
    RestoreStock,
    RelaunchElevated,
    CheckForUpdates,
    InstallUpdate,
    IgnoreUpdate {
        version: String,
    },
    SetUpdateRemindHours {
        hours: u32,
    },
    SetAutoCheckUpdates {
        enabled: bool,
    },
    OpenExternalUrl {
        url: String,
    },
    ReportIssueWithLogs,
    ExportDiagnostics,
    ResetLearnedRung {
        exe: String,
    },
    SetAdvancedOption {
        key: String,
        value: serde_json::Value,
    },
    OpenDashboard {
        page: Option<String>,
    },
    DismissPopover,
    DragWindow,
    ResizeWindow {
        direction: String,
    },
    WindowAction {
        action: String,
    },
    QuitApp,
    Refresh,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v3_command_json_matches_ui_contract_verbatim() {
        let samples = [
            r#"{"type":"ready","surface":"tray"}"#,
            r#"{"type":"setControlMode","mode":"manual"}"#,
            r#"{"type":"selectRung","rung":3}"#,
            r#"{"type":"setGameMode","mode":"smooth"}"#,
            r#"{"type":"setAiMode","mode":"efficiency"}"#,
            r#"{"type":"setGameRuleTier","exe":"ExampleGame.exe","tier":"competitive"}"#,
            r#"{"type":"setIdleDelay","seconds":120}"#,
            r#"{"type":"setIslandBehavior","behavior":"hover"}"#,
            r#"{"type":"setIslandPlacement","placement":"bottomRight"}"#,
            r#"{"type":"setLivingPresence","enabled":true}"#,
            r#"{"type":"setGearShiftToast","enabled":true}"#,
            r#"{"type":"setFullscreenHotkey","enabled":true,"modifiers":6,"vk":120,"label":"Ctrl + Shift + F9"}"#,
            r#"{"type":"clearFullscreenHotkey"}"#,
            r#"{"type":"setTheme","theme":"system"}"#,
            r#"{"type":"setAccent","accent":"arkeCopper"}"#,
            r#"{"type":"setGlass","glass":"acrylic"}"#,
            r#"{"type":"setThermalPreset","preset":"balanced76"}"#,
            r#"{"type":"setThermalPreset","preset":"open"}"#,
            r#"{"type":"setDryRun","enabled":false}"#,
            r#"{"type":"restoreStock"}"#,
            r#"{"type":"relaunchElevated"}"#,
            r#"{"type":"checkForUpdates"}"#,
            r#"{"type":"installUpdate"}"#,
            r#"{"type":"ignoreUpdate","version":"3.6.0"}"#,
            r#"{"type":"setUpdateRemindHours","hours":4}"#,
            r#"{"type":"setAutoCheckUpdates","enabled":true}"#,
            r#"{"type":"openExternalUrl","url":"https://github.com/zacariec/downshift"}"#,
            r#"{"type":"reportIssueWithLogs"}"#,
            r#"{"type":"exportDiagnostics"}"#,
            r#"{"type":"resetLearnedRung","exe":"cs2.exe"}"#,
            r#"{"type":"setAdvancedOption","key":"p8SafeIdle","value":true}"#,
            r#"{"type":"setAdvancedOption","key":"wirelessReceiver","value":"USB receiver 1"}"#,
            r#"{"type":"openDashboard","page":"settings"}"#,
            r#"{"type":"openDashboard","page":null}"#,
            r#"{"type":"dismissPopover"}"#,
            r#"{"type":"dragWindow"}"#,
            r#"{"type":"resizeWindow","direction":"se"}"#,
            r#"{"type":"windowAction","action":"close"}"#,
            r#"{"type":"quitApp"}"#,
            r#"{"type":"refresh"}"#,
        ];

        for raw in samples {
            let parsed: Result<V3UiCommand, _> = serde_json::from_str(raw);
            assert!(parsed.is_ok(), "Failed to parse UI command: {raw} -> {:?}", parsed.err());
        }
    }

    #[test]
    fn v3_snapshot_json_uses_exact_camel_case_keys() {
        let snap = V3UiSnapshot {
            schema_version: 3,
            mode: "observeOnly".into(),
            surface: "dashboard".into(),
            resolved_theme: "dark".into(),
            busy: false,
            workload: UiWorkload {
                kind: WorkloadKind::Game,
                label: "Gaming · Smooth".into(),
                signal: WorkloadSignal::Active,
                mode_group: Some("game".into()),
                active_mode: Some("smooth".into()),
                foreground_app: Some("ExampleGame.exe".into()),
                display_label: Some("Display 1 · 165 Hz".into()),
            },
            rung: UiRungState {
                control_mode: ControlMode::Auto,
                active_rung: 2,
                proposed_rung: 2,
                ceiling_rung: None,
                is_dry_run: true,
                is_clamped: false,
                is_stabilized: false,
                phase: GovernorPhase::Calibrating,
                phase_label: "Calibrating".into(),
                target_fps: Some(313.5),
                reason: "Observing.".into(),
                dry_run_line: "Dry run · observing without changing clocks".into(),
                rungs: vec![],
            },
            telemetry: UiTelemetry {
                temp_c: Some(64.0),
                power_w: Some(158.0),
                fps: None,
                fps_low_p99: None,
                fps_quality: FpsQuality::Warming,
                gpu_util_pct: Some(64.0),
                cpu_total_pct: Some(42.0),
                third_metric_kind: "fps".into(),
                stale: false,
            },
            recent_decisions: vec![],
            displays: vec![],
            game_rules: vec![],
            capabilities: UiCapabilities {
                gpu_name: "Detected GPU".into(),
                gpu_status: "Detected".into(),
                nvml_status: "Read-only".into(),
                etw_status: "Available".into(),
                pdh_status: "Available".into(),
                cpu_epp_status: "Observe only".into(),
                admin_status: "No".into(),
                hotkey_status: "Off".into(),
                same_screen_preview_status: "Borderless only (verified paths)".into(),
                thermal_target_c: Some(83.0),
                thermal_slowdown_c: Some(93.0),
            },
            settings: UiSettings {
                island_behavior: IslandBehavior::Hover,
                island_placement: IslandPlacement::BottomRight,
                auto_hide_fullscreen: true,
                living_presence: true,
                gear_shift_toast: true,
                fullscreen_hotkey_enabled: false,
                fullscreen_hotkey_chord: "Ctrl + Shift + F9".into(),
                fullscreen_hotkey_error: None,
                theme: ThemeMode::System,
                accent: AccentColor::ArkeCopper,
                glass: GlassMaterial::Acrylic,
                thermal_preset: ThermalPreset::Balanced76,
                dry_run: true,
                dry_run_locked_reason: Some("Locked".into()),
                ai_mode: AiMode::Efficiency,
                idle_delay_secs: 120,
                p8_safe_idle: true,
                nvenc_stream_bonus: false,
                io_stability_pack: false,
                wireless_receiver: "None selected".into(),
                update_remind_hours: 4,
            },
            about: UiAbout {
                version: "3.6.0".into(),
                build_sha: "local".into(),
                repo: "zacariec/downshift".into(),
                repo_url: "https://github.com/zacariec/downshift".into(),
                update_status: "idle".into(),
                latest_version: None,
                release_notes: None,
                release_url: None,
                download_progress: None,
                error: None,
                last_checked: None,
                auto_check_updates: true,
                ignored_version: None,
            },
            notice: None,
            requested_page: None,
        };

        let v: serde_json::Value = serde_json::to_value(&snap).unwrap();
        assert_eq!(v["schemaVersion"], 3);
        assert_eq!(v["mode"], "observeOnly");
        assert_eq!(v["workload"]["kind"], "game");
        assert_eq!(v["workload"]["modeGroup"], "game");
        assert_eq!(v["telemetry"]["fpsQuality"], "warming");
        assert_eq!(v["telemetry"]["thirdMetricKind"], "fps");
        assert_eq!(v["settings"]["islandBehavior"], "hover");
        assert_eq!(v["settings"]["islandPlacement"], "bottomRight");
        assert_eq!(v["settings"]["accent"], "arkeCopper");
        assert_eq!(v["settings"]["thermalPreset"], "balanced76");
        assert_eq!(v["settings"]["aiMode"], "efficiency");
        assert_eq!(v["capabilities"]["sameScreenPreviewStatus"], "Borderless only (verified paths)");
        assert_eq!(v["about"]["version"], "3.6.0");
        assert_eq!(v["settings"]["gearShiftToast"], true);
        assert_eq!(v["settings"]["updateRemindHours"], 4);
        assert_eq!(v["rung"]["phase"], "calibrating");
        assert_eq!(v["rung"]["phaseLabel"], "Calibrating");
        assert_eq!(v["rung"]["targetFps"], 313.5);
        assert_eq!(v["about"]["repo"], "zacariec/downshift");
        assert_eq!(v["about"]["updateStatus"], "idle");
        assert_eq!(v["about"]["autoCheckUpdates"], true);
    }
}
