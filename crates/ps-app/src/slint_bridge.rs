//! Slint bridge for Downshift v3.5.
//!
//! Maps `V3UiSnapshot` directly into Slint properties & `VecModel`s (zero JSON parsing),
//! validates hotkey chords in pure Rust, and routes Slint callbacks to `V3UiCommand`.

use crate::hotkey::{format_chord, validate_chord, MOD_ALT, MOD_CONTROL, MOD_SHIFT};
use crate::ipc::{UiAbout, V3UiCommand, V3UiSnapshot};
use ps_core::{
    AccentColor, AiMode, ControlMode, FpsQuality, GameTier, GlassMaterial, GovernorPhase,
    IslandBehavior, IslandPlacement, ThemeMode, ThermalPreset, WorkloadSignal,
};
use slint::platform::Key;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

fn key_str(k: Key) -> SharedString {
    k.into()
}

fn key_eq(text: &str, k: Key) -> bool {
    text == key_str(k).as_str()
}
use std::rc::Rc;

slint::include_modules!();

pub const DEFAULT_HOTKEY_MODIFIERS: u32 = MOD_CONTROL | MOD_SHIFT;
pub const DEFAULT_HOTKEY_VK: u32 = 0x78; // VK_F9
pub const DEFAULT_HOTKEY_LABEL: &str = "Ctrl + Shift + F9";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecorderOutcome {
    Ignored,
    Updated,
    Cancelled,
    Commit {
        modifiers: u32,
        vk: u32,
        label: String,
    },
}

#[derive(Debug, Clone, Default)]
pub struct HotkeyRecorderState {
    pub active: bool,
    pub error: Option<String>,
    pub pending_commit: Option<(u32, u32, String, String)>,
    pub draft_text: Option<String>,
}

impl HotkeyRecorderState {
    pub fn start(&mut self) {
        self.active = true;
        self.error = None;
        self.pending_commit = None;
        self.draft_text = Some("Press 2 modifiers + F1–F11…".to_string());
    }

    pub fn cancel(&mut self) {
        self.active = false;
        self.error = None;
        self.pending_commit = None;
        self.draft_text = None;
    }

    pub fn handle_key_down(
        &mut self,
        text: &str,
        ctrl: bool,
        shift: bool,
        alt: bool,
        meta: bool,
        repeat: bool,
    ) -> RecorderOutcome {
        if !self.active {
            return RecorderOutcome::Ignored;
        }
        if repeat {
            return RecorderOutcome::Updated;
        }

        // Escape alone cancels recording
        if key_eq(text, Key::Escape) && !ctrl && !shift && !alt && !meta {
            self.cancel();
            return RecorderOutcome::Cancelled;
        }

        // Reject Win / Meta chords
        if meta || key_eq(text, Key::Meta) || key_eq(text, Key::MetaR) {
            self.pending_commit = None;
            self.error = Some("Win key chords are reserved by Windows.".to_string());
            self.draft_text = Some("Press 2 modifiers + F1–F11…".to_string());
            return RecorderOutcome::Updated;
        }

        // Modifier-only press: show live held preview
        if is_modifier_text(text) {
            let mut held = Vec::new();
            if ctrl {
                held.push("Ctrl");
            }
            if shift {
                held.push("Shift");
            }
            if alt {
                held.push("Alt");
            }
            self.error = None;
            self.pending_commit = None;
            self.draft_text = Some(if held.is_empty() {
                "Press 2 modifiers + F1–F11…".to_string()
            } else {
                format!("{} + …", held.join(" + "))
            });
            return RecorderOutcome::Updated;
        }

        // Reject OS navigation and security keys
        if is_os_nav_key(text) {
            self.pending_commit = None;
            self.error = Some(
                "OS navigation and security keys cannot be bound. Choose F1–F11.".to_string(),
            );
            self.draft_text = Some("Press 2 modifiers + F1–F11…".to_string());
            return RecorderOutcome::Updated;
        }

        let fk = parse_function_key_vk(text);
        let modifiers = (if ctrl { MOD_CONTROL } else { 0 })
            | (if shift { MOD_SHIFT } else { 0 })
            | (if alt { MOD_ALT } else { 0 });

        let Some(vk) = fk else {
            self.pending_commit = None;
            if ctrl && alt {
                self.error = Some(
                    "Ctrl + Alt text chords conflict with AltGr. Use 2 modifiers + F1–F11."
                        .to_string(),
                );
            } else if modifiers == 0 {
                self.error = Some("Bare keys cannot be bound. Use 2 modifiers + F1–F11.".to_string());
            } else {
                self.error =
                    Some("Choose a function key from F1 to F11 with 2 modifiers.".to_string());
            }
            self.draft_text = Some("Press 2 modifiers + F1–F11…".to_string());
            return RecorderOutcome::Updated;
        };

        match validate_chord(modifiers, vk) {
            Ok(chord) => {
                let label = chord.format_label();
                self.error = None;
                self.pending_commit = Some((chord.modifiers, chord.vk, label.clone(), text.to_string()));
                self.draft_text = Some(format!("Release to save {label}…"));
                RecorderOutcome::Updated
            }
            Err(err) => {
                self.pending_commit = None;
                self.error = Some(err);
                self.draft_text = Some("Press 2 modifiers + F1–F11…".to_string());
                RecorderOutcome::Updated
            }
        }
    }

    pub fn handle_key_up(
        &mut self,
        text: &str,
        ctrl: bool,
        shift: bool,
        alt: bool,
    ) -> RecorderOutcome {
        if !self.active {
            return RecorderOutcome::Ignored;
        }
        let Some((modifiers, vk, label, primary_key)) = self.pending_commit.clone() else {
            if is_modifier_text(text) {
                let rem_ctrl = ctrl && !key_eq(text, Key::Control) && !key_eq(text, Key::ControlR);
                let rem_shift = shift && !key_eq(text, Key::Shift) && !key_eq(text, Key::ShiftR);
                let rem_alt = alt && !key_eq(text, Key::Alt) && !key_eq(text, Key::AltGr);
                let mut held = Vec::new();
                if rem_ctrl {
                    held.push("Ctrl");
                }
                if rem_shift {
                    held.push("Shift");
                }
                if rem_alt {
                    held.push("Alt");
                }
                self.draft_text = Some(if held.is_empty() {
                    "Press 2 modifiers + F1–F11…".to_string()
                } else {
                    format!("{} + …", held.join(" + "))
                });
            }
            return RecorderOutcome::Updated;
        };
        let matches_primary = text == primary_key || parse_function_key_vk(text) == Some(vk);
        if !matches_primary && !is_modifier_text(text) {
            return RecorderOutcome::Updated;
        }
        self.cancel();
        RecorderOutcome::Commit {
            modifiers,
            vk,
            label,
        }
    }
}

fn is_modifier_text(text: &str) -> bool {
    key_eq(text, Key::Control)
        || key_eq(text, Key::ControlR)
        || key_eq(text, Key::Shift)
        || key_eq(text, Key::ShiftR)
        || key_eq(text, Key::Alt)
        || key_eq(text, Key::AltGr)
        || key_eq(text, Key::Meta)
        || key_eq(text, Key::MetaR)
}

fn is_os_nav_key(text: &str) -> bool {
    key_eq(text, Key::Tab)
        || key_eq(text, Key::Backtab)
        || key_eq(text, Key::Return)
        || text == " "
        || key_eq(text, Key::Backspace)
        || key_eq(text, Key::Delete)
        || key_eq(text, Key::Home)
        || key_eq(text, Key::End)
        || key_eq(text, Key::PageUp)
        || key_eq(text, Key::PageDown)
        || key_eq(text, Key::Insert)
        || key_eq(text, Key::UpArrow)
        || key_eq(text, Key::DownArrow)
        || key_eq(text, Key::LeftArrow)
        || key_eq(text, Key::RightArrow)
        || key_eq(text, Key::CapsLock)
        || key_eq(text, Key::ScrollLock)
        || key_eq(text, Key::Pause)
        || key_eq(text, Key::SysReq)
        || key_eq(text, Key::Menu)
}

pub fn parse_function_key_vk(text: &str) -> Option<u32> {
    if key_eq(text, Key::F1) {
        Some(0x70)
    } else if key_eq(text, Key::F2) {
        Some(0x71)
    } else if key_eq(text, Key::F3) {
        Some(0x72)
    } else if key_eq(text, Key::F4) {
        Some(0x73)
    } else if key_eq(text, Key::F5) {
        Some(0x74)
    } else if key_eq(text, Key::F6) {
        Some(0x75)
    } else if key_eq(text, Key::F7) {
        Some(0x76)
    } else if key_eq(text, Key::F8) {
        Some(0x77)
    } else if key_eq(text, Key::F9) {
        Some(0x78)
    } else if key_eq(text, Key::F10) {
        Some(0x79)
    } else if key_eq(text, Key::F11) {
        Some(0x7A)
    } else if key_eq(text, Key::F12) {
        Some(0x7B)
    } else {
        None
    }
}

pub fn parse_chord_label(label: &str) -> (u32, u32, String) {
    let mut mods = 0u32;
    let mut vk = 0u32;
    for part in label.split('+').map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let up = part.to_ascii_uppercase();
        if up == "CTRL" || up == "CONTROL" {
            mods |= MOD_CONTROL;
        } else if up == "SHIFT" {
            mods |= MOD_SHIFT;
        } else if up == "ALT" {
            mods |= MOD_ALT;
        } else if let Some(rest) = up.strip_prefix('F') {
            if let Ok(n) = rest.parse::<u32>() {
                if (1..=11).contains(&n) {
                    vk = 0x70 + (n - 1);
                }
            }
        }
    }
    if mods == 0 || vk == 0 {
        (
            DEFAULT_HOTKEY_MODIFIERS,
            DEFAULT_HOTKEY_VK,
            DEFAULT_HOTKEY_LABEL.to_string(),
        )
    } else {
        (mods, vk, format_chord(mods, vk))
    }
}

/// Returns compact tray width (`304` DIP) on narrow/short work areas, else `328` DIP.
pub fn compact_tray_width_dip(work_w_dip: f64, work_h_dip: f64) -> f64 {
    if work_w_dip < 420.0 || work_h_dip < 640.0 {
        304.0
    } else {
        328.0
    }
}

pub fn fmt_metric(val: Option<f64>, stale: bool) -> String {
    let Some(v) = val else {
        return "—".to_string();
    };
    if stale || !v.is_finite() {
        return "—".to_string();
    }
    format_with_commas(v.round() as i64)
}

fn format_with_commas(n: i64) -> String {
    let neg = n < 0;
    let s = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3 + usize::from(neg));
    if neg {
        out.push('-');
    }
    let bytes = s.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

pub fn fps_quality_label(q: FpsQuality) -> &'static str {
    match q {
        FpsQuality::Qualified => "",
        FpsQuality::Warming => "Warming",
        FpsQuality::Unavailable => "Unavailable",
        FpsQuality::Stale => "Stale",
        FpsQuality::Denied => "Denied",
        FpsQuality::Lost => "Lost",
    }
}

pub fn signal_str(s: WorkloadSignal) -> &'static str {
    match s {
        WorkloadSignal::Idle => "idle",
        WorkloadSignal::Active => "active",
        WorkloadSignal::Compute => "compute",
        WorkloadSignal::Attention => "attention",
    }
}

pub fn phase_str(p: GovernorPhase) -> &'static str {
    match p {
        GovernorPhase::Idle => "idle",
        GovernorPhase::Calibrating => "calibrating",
        GovernorPhase::Cruising => "cruising",
        GovernorPhase::Upshifting => "upshifting",
        GovernorPhase::Downshifting => "downshifting",
        GovernorPhase::Stabilized => "stabilized",
        GovernorPhase::ThermalLimit => "thermalLimit",
        GovernorPhase::Locked => "locked",
    }
}

pub fn glass_str(g: GlassMaterial) -> &'static str {
    match g {
        GlassMaterial::Acrylic => "acrylic",
        GlassMaterial::Mica => "mica",
        GlassMaterial::Solid => "solid",
    }
}

pub fn accent_str(a: AccentColor) -> &'static str {
    match a {
        AccentColor::WinBlue => "winBlue",
        AccentColor::ArkeCopper => "arkeCopper",
        AccentColor::Graphite => "graphite",
        AccentColor::SlateIndigo => "slateIndigo",
        AccentColor::DeepPine => "deepPine",
    }
}

pub fn theme_str(t: ThemeMode) -> &'static str {
    match t {
        ThemeMode::System => "system",
        ThemeMode::Dark => "dark",
        ThemeMode::Light => "light",
    }
}

pub fn ai_mode_str(m: AiMode) -> &'static str {
    match m {
        AiMode::Efficiency => "efficiency",
        AiMode::Max => "max",
        AiMode::Whisper => "whisper",
    }
}

pub fn game_tier_str(t: GameTier) -> &'static str {
    match t {
        GameTier::Auto => "auto",
        GameTier::Competitive => "competitive",
        GameTier::Smooth => "smooth",
        GameTier::Heavy => "heavy",
    }
}

pub fn title_case_tier(s: &str) -> &'static str {
    match s {
        "competitive" => "Competitive",
        "smooth" => "Smooth",
        "heavy" => "Heavy",
        _ => "Auto",
    }
}

pub fn island_behavior_str(b: IslandBehavior) -> &'static str {
    match b {
        IslandBehavior::Hover => "hover",
        IslandBehavior::Click => "click",
        IslandBehavior::Off => "off",
    }
}

pub fn island_placement_str(p: IslandPlacement) -> &'static str {
    match p {
        IslandPlacement::BottomRight => "bottomRight",
        IslandPlacement::TopCenter => "topCenter",
    }
}

pub fn thermal_preset_str(p: ThermalPreset) -> &'static str {
    match p {
        ThermalPreset::Cool72 => "cool72",
        ThermalPreset::Balanced76 => "balanced76",
        ThermalPreset::High80 => "high80",
        ThermalPreset::Open => "open",
    }
}

pub fn format_thermal_ui(
    preset: ThermalPreset,
    gpu_target_c: Option<f64>,
    gpu_slowdown_c: Option<f64>,
) -> (String, String, String, String) {
    let cool = ThermalPreset::Cool72
        .resolve_thresholds(gpu_target_c, gpu_slowdown_c)
        .map(|t| format!("Cool {:.0}°C", t.r4_c))
        .unwrap_or_else(|| "Cool".into());
    let bal = ThermalPreset::Balanced76
        .resolve_thresholds(gpu_target_c, gpu_slowdown_c)
        .map(|t| format!("Balanced {:.0}°C", t.r4_c))
        .unwrap_or_else(|| "Balanced".into());
    let high = ThermalPreset::High80
        .resolve_thresholds(gpu_target_c, gpu_slowdown_c)
        .map(|t| format!("High {:.0}°C", t.r4_c))
        .unwrap_or_else(|| "High".into());
    let detected = match (gpu_target_c, gpu_slowdown_c) {
        (Some(t), Some(s)) => format!(" · GPU target {t:.0}°C / slowdown {s:.0}°C"),
        (Some(t), None) => format!(" · GPU target {t:.0}°C"),
        (None, Some(s)) => format!(" · GPU slowdown {s:.0}°C"),
        (None, None) => String::new(),
    };
    let caption = match preset.resolve_thresholds(gpu_target_c, gpu_slowdown_c) {
        None => format!("Open: VBIOS only · auto downshift stays active{detected}"),
        Some(t) => format!(
            "R4 {:.0}°C · R3 {:.0}°C · R2 {:.0}°C · R1 {:.0}°C{detected}",
            t.r4_c, t.r3_c, t.r2_c, t.r1_c
        ),
    };
    (cool, bal, high, caption)
}

pub fn idle_delay_label(seconds: u64) -> &'static str {
    match seconds {
        60 => "After 1 min",
        120 => "After 2 min",
        300 => "After 5 min",
        0 => "Off",
        _ => "After 2 min",
    }
}

pub fn format_context_line(snap: &V3UiSnapshot) -> String {
    let mut parts = Vec::new();
    if let Some(ref app) = snap.workload.foreground_app {
        if !app.is_empty() {
            parts.push(app.clone());
        }
    }
    if let Some(ref disp) = snap.workload.display_label {
        if !disp.is_empty() {
            parts.push(disp.clone());
        }
    }
    if let Some(target) = snap.rung.target_fps {
        if target.is_finite() {
            parts.push(format!("Target {} fps", target.round() as i64));
        }
    }
    parts.join(" · ")
}

/// Returns `(status_text, is_warn, is_busy)`.
pub fn update_status_summary(about: &UiAbout) -> (String, bool, bool) {
    let status = about.update_status.as_str();
    let latest = about.latest_version.as_deref().unwrap_or("");
    let pct = about.download_progress.unwrap_or(0);
    let busy = matches!(status, "checking" | "downloading" | "verifying" | "installing");

    let mut text = String::from("Not checked yet");
    let mut warn = false;

    match status {
        "checking" => text = "Checking…".to_string(),
        "upToDate" => text = "Up to date".to_string(),
        "available" => {
            text = if !latest.is_empty() {
                format!("Update available · v{latest}")
            } else {
                "Update available".to_string()
            };
        }
        "downloading" => {
            text = if !latest.is_empty() {
                format!("Downloading v{latest}… {pct}%")
            } else {
                format!("Downloading… {pct}%")
            };
        }
        "verifying" => text = "Verifying…".to_string(),
        "installing" => text = "Installing…".to_string(),
        "error" => {
            text = about
                .error
                .clone()
                .unwrap_or_else(|| "Update check failed.".to_string());
            warn = true;
        }
        _ => {}
    }

    if status == "available" {
        if let Some(ref err) = about.error {
            text = err.clone();
            warn = true;
        }
    }
    if !warn && matches!(status, "upToDate" | "available" | "idle") {
        if let Some(ref checked) = about.last_checked {
            text = format!("{text} · Checked {checked}");
        }
    }

    (text, warn, busy)
}

pub fn build_metrics(snap: &V3UiSnapshot, compact: bool) -> MetricsValues {
    let t = &snap.telemetry;
    let temp_value = fmt_metric(t.temp_c, t.stale);
    let temp_unit = if temp_value == "—" { "" } else { "°C" };
    let power_value = fmt_metric(t.power_w, t.stale);
    let power_unit = if power_value == "—" { "" } else { "W" };

    let is_fps = t.third_metric_kind == "fps";
    let mut third_label = if is_fps {
        if compact {
            "FPS"
        } else {
            "Frame rate"
        }
    } else {
        "GPU load"
    };
    let mut third_value = "—".to_string();
    let mut third_unit = "";
    let mut third_sub = String::new();
    let mut third_warn = false;

    if is_fps {
        let q_label = fps_quality_label(t.fps_quality);
        if !t.stale && t.fps_quality == FpsQuality::Qualified && t.fps.is_some_and(f64::is_finite) {
            third_value = fmt_metric(t.fps, false);
            third_unit = if compact { "" } else { "fps" };
            if !compact {
                if let Some(low) = t.fps_low_p99 {
                    if low.is_finite() {
                        third_sub = format!("{} low", low.round() as i64);
                    }
                }
            }
        } else if !q_label.is_empty() {
            third_sub = q_label.to_string();
            third_warn = matches!(t.fps_quality, FpsQuality::Denied | FpsQuality::Lost);
        } else if t.stale {
            third_sub = "Stale".to_string();
        }
    } else {
        third_label = "GPU load";
        third_value = fmt_metric(t.gpu_util_pct, t.stale);
        third_unit = if third_value == "—" { "" } else { "%" };
        if t.stale {
            third_sub = "Stale".to_string();
        }
    }

    MetricsValues {
        temp_value,
        temp_unit,
        power_value,
        power_unit,
        third_label,
        third_value,
        third_unit,
        third_sub,
        third_warn,
    }
}

pub struct MetricsValues {
    pub temp_value: String,
    pub temp_unit: &'static str,
    pub power_value: String,
    pub power_unit: &'static str,
    pub third_label: &'static str,
    pub third_value: String,
    pub third_unit: &'static str,
    pub third_sub: String,
    pub third_warn: bool,
}

fn default_rungs() -> Vec<RungItemData> {
    let labels = ["Idle quiet", "Cool", "Balanced", "Efficiency", "High", "Unlocked"];
    (0..6)
        .map(|i| RungItemData {
            index: i,
            code: SharedString::from(format!("R{i}")),
            label: SharedString::from(labels[i as usize]),
            detail: SharedString::from(format!("R{i} · {}", labels[i as usize])),
            available: true,
        })
        .collect()
}

pub fn build_rung_items(snap: &V3UiSnapshot) -> Vec<RungItemData> {
    if snap.rung.rungs.len() == 6 {
        snap.rung
            .rungs
            .iter()
            .map(|r| RungItemData {
                index: r.index as i32,
                code: SharedString::from(&r.code),
                label: SharedString::from(&r.label),
                detail: SharedString::from(if r.detail.is_empty() {
                    &r.label
                } else {
                    &r.detail
                }),
                available: r.available,
            })
            .collect()
    } else {
        default_rungs()
    }
}

pub fn sync_vec_model<T: Clone + PartialEq + 'static>(model: &Rc<VecModel<T>>, next: &[T]) {
    let cur_len = model.row_count();
    if cur_len != next.len() {
        model.set_vec(next.to_vec());
        return;
    }
    for (i, item) in next.iter().enumerate() {
        if model.row_data(i).as_ref() != Some(item) {
            model.set_row_data(i, item.clone());
        }
    }
}

/// Persistent `VecModel` handles so live snapshot ticks patch in place without tearing down UI rows.
pub struct SlintModels {
    pub tray_rungs: Rc<VecModel<RungItemData>>,
    pub dash_rungs: Rc<VecModel<RungItemData>>,
    pub decisions: Rc<VecModel<DecisionRowData>>,
    pub displays: Rc<VecModel<DisplayRowData>>,
    pub game_rules: Rc<VecModel<GameRuleRowData>>,
}

impl SlintModels {
    pub fn new(tray: &TrayWindow, dash: &DashboardWindow) -> Self {
        let init_rungs = default_rungs();
        let tray_rungs = Rc::new(VecModel::from(init_rungs.clone()));
        let dash_rungs = Rc::new(VecModel::from(init_rungs));
        let decisions = Rc::new(VecModel::default());
        let displays = Rc::new(VecModel::default());
        let game_rules = Rc::new(VecModel::default());

        tray.set_rungs(ModelRc::from(tray_rungs.clone()));
        dash.set_rungs(ModelRc::from(dash_rungs.clone()));
        dash.set_recent_decisions(ModelRc::from(decisions.clone()));
        dash.set_displays(ModelRc::from(displays.clone()));
        dash.set_game_rules(ModelRc::from(game_rules.clone()));

        Self {
            tray_rungs,
            dash_rungs,
            decisions,
            displays,
            game_rules,
        }
    }
}

fn apply_theme_global(
    theme: ArkeTheme<'_>,
    snap: &V3UiSnapshot,
    reduced_motion: bool,
    reduced_transparency: bool,
) {
    theme.set_dark(snap.resolved_theme != "light");
    theme.set_glass(SharedString::from(glass_str(snap.settings.glass)));
    theme.set_accent_key(SharedString::from(accent_str(snap.settings.accent)));
    theme.set_reduced_motion(reduced_motion);
    theme.set_reduced_transparency(reduced_transparency);
}

pub fn apply_theme(
    tray: &TrayWindow,
    dash: &DashboardWindow,
    snap: &V3UiSnapshot,
    reduced_motion: bool,
    reduced_transparency: bool,
) {
    apply_theme_global(
        tray.global::<ArkeTheme>(),
        snap,
        reduced_motion,
        reduced_transparency,
    );
    apply_theme_global(
        dash.global::<ArkeTheme>(),
        snap,
        reduced_motion,
        reduced_transparency,
    );
}

pub fn sync_hotkey_ui(dash: &DashboardWindow, snap: &V3UiSnapshot, rec: &HotkeyRecorderState) {
    let st = &snap.settings;
    let caps = &snap.capabilities;
    let saved = st.fullscreen_hotkey_chord.as_str();

    let field_text = if rec.active {
        rec.draft_text
            .as_deref()
            .unwrap_or("Press 2 modifiers + F1–F11…")
    } else if !saved.is_empty() {
        saved
    } else {
        "Off"
    };

    let (status_text, status_error) = if let Some(ref e) = rec.error {
        (e.as_str(), true)
    } else if let Some(ref e) = st.fullscreen_hotkey_error {
        (e.as_str(), true)
    } else {
        (caps.same_screen_preview_status.as_str(), false)
    };

    dash.set_hotkey_enabled(st.fullscreen_hotkey_enabled);
    dash.set_hotkey_recording(rec.active);
    dash.set_hotkey_field_text(SharedString::from(field_text));
    dash.set_hotkey_field_empty(!rec.active && saved.is_empty());
    dash.set_hotkey_status_text(SharedString::from(status_text));
    dash.set_hotkey_status_error(status_error);
    dash.set_hotkey_can_clear(!saved.is_empty() || st.fullscreen_hotkey_enabled || rec.active);
}

pub fn sync_tray(
    tray: &TrayWindow,
    models: &SlintModels,
    snap: &V3UiSnapshot,
    compact: bool,
    visible: bool,
) {
    let is_manual_hold = snap.rung.control_mode == ControlMode::Manual && !snap.rung.is_clamped;
    let metrics = build_metrics(snap, true);
    let rungs = build_rung_items(snap);
    sync_vec_model(&models.tray_rungs, &rungs);

    tray.set_compact(compact);
    tray.set_surface_visible(visible);
    tray.set_workload_label(SharedString::from(if snap.workload.label.is_empty() {
        "Downshift"
    } else {
        &snap.workload.label
    }));
    tray.set_signal(SharedString::from(signal_str(snap.workload.signal)));
    tray.set_manual_hold(is_manual_hold);
    tray.set_phase(SharedString::from(phase_str(snap.rung.phase)));
    tray.set_phase_label(SharedString::from(&snap.rung.phase_label));

    if let Some(ref n) = snap.notice {
        tray.set_notice_text(SharedString::from(&n.text));
        tray.set_notice_warn(n.warn);
    } else {
        tray.set_notice_text(SharedString::default());
        tray.set_notice_warn(false);
    }

    tray.set_reason_text(SharedString::from(&snap.rung.reason));
    tray.set_is_dry_run(snap.rung.is_dry_run);
    tray.set_dry_run_line(SharedString::from(if snap.rung.dry_run_line.is_empty() {
        "Dry run · observing without changing clocks"
    } else {
        &snap.rung.dry_run_line
    }));

    tray.set_temp_value(SharedString::from(metrics.temp_value));
    tray.set_temp_unit(SharedString::from(metrics.temp_unit));
    tray.set_power_value(SharedString::from(metrics.power_value));
    tray.set_power_unit(SharedString::from(metrics.power_unit));
    tray.set_third_label(SharedString::from(metrics.third_label));
    tray.set_third_value(SharedString::from(metrics.third_value));
    tray.set_third_unit(SharedString::from(metrics.third_unit));
    tray.set_third_sub(SharedString::from(metrics.third_sub));
    tray.set_third_warn(metrics.third_warn);

    tray.set_control_mode(SharedString::from(match snap.rung.control_mode {
        ControlMode::Manual => "manual",
        ControlMode::Auto => "auto",
    }));
    tray.set_active_rung(snap.rung.active_rung as i32);
    tray.set_proposed_rung(snap.rung.proposed_rung as i32);
    tray.set_ceiling_rung(snap.rung.ceiling_rung.map(|c| c as i32).unwrap_or(-1));
    tray.set_mode_group(SharedString::from(
        snap.workload.mode_group.as_deref().unwrap_or(""),
    ));
    tray.set_active_mode(SharedString::from(
        snap.workload.active_mode.as_deref().unwrap_or(""),
    ));
    tray.set_ai_mode(SharedString::from(ai_mode_str(snap.settings.ai_mode)));
}

pub fn sync_dashboard(
    dash: &DashboardWindow,
    models: &SlintModels,
    snap: &V3UiSnapshot,
    rec: &HotkeyRecorderState,
    hovered_rung: Option<i32>,
    visible: bool,
) {
    let is_manual_hold = snap.rung.control_mode == ControlMode::Manual && !snap.rung.is_clamped;
    let metrics = build_metrics(snap, false);
    let rungs = build_rung_items(snap);
    sync_vec_model(&models.dash_rungs, &rungs);

    let decisions: Vec<DecisionRowData> = snap
        .recent_decisions
        .iter()
        .take(4)
        .map(|d| {
            let already_prefixed = d
                .reason
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("preview");
            let origin = if d.simulated {
                if already_prefixed {
                    ""
                } else {
                    "Simulated"
                }
            } else {
                "Applied"
            };
            DecisionRowData {
                time: SharedString::from(if d.time.is_empty() { "—" } else { &d.time }),
                rung: SharedString::from(if d.rung.is_empty() { "—" } else { &d.rung }),
                simulated: d.simulated,
                reason: SharedString::from(&d.reason),
                origin_tag: SharedString::from(origin),
            }
        })
        .collect();
    sync_vec_model(&models.decisions, &decisions);

    let displays: Vec<DisplayRowData> = snap
        .displays
        .iter()
        .map(|d| {
            let name = if d.primary {
                format!("{} · Primary", d.name)
            } else {
                d.name.clone()
            };
            let spec = if d.width > 0 && d.height > 0 {
                if let Some(hz) = d.refresh_hz {
                    format!("{} × {} · {:.0} Hz", d.width, d.height, hz)
                } else {
                    format!("{} × {}", d.width, d.height)
                }
            } else if let Some(hz) = d.refresh_hz {
                format!("{:.0} Hz", hz)
            } else {
                String::new()
            };
            DisplayRowData {
                id: SharedString::from(&d.id),
                name: SharedString::from(name),
                spec: SharedString::from(spec),
                tier_label: SharedString::from(format!("Auto {}", title_case_tier(&d.default_tier))),
            }
        })
        .collect();
    sync_vec_model(&models.displays, &displays);

    let game_rules: Vec<GameRuleRowData> = snap
        .game_rules
        .iter()
        .map(|g| GameRuleRowData {
            id: SharedString::from(&g.id),
            exe: SharedString::from(&g.exe),
            tier: SharedString::from(game_tier_str(g.tier)),
            hint: SharedString::from(g.hint.as_deref().unwrap_or("")),
            has_learned: g.learned_rung.is_some(),
            learned_label: SharedString::from(
                g.learned_rung
                    .map(|r| format!("Learned R{r}"))
                    .unwrap_or_default(),
            ),
        })
        .collect();
    sync_vec_model(&models.game_rules, &game_rules);

    dash.set_surface_visible(visible);
    dash.set_mode(SharedString::from(&snap.mode));
    dash.set_workload_label(SharedString::from(if snap.workload.label.is_empty() {
        "Desktop"
    } else {
        &snap.workload.label
    }));
    dash.set_context_line(SharedString::from(format_context_line(snap)));
    dash.set_signal(SharedString::from(signal_str(snap.workload.signal)));
    dash.set_manual_hold(is_manual_hold);
    dash.set_phase(SharedString::from(phase_str(snap.rung.phase)));
    dash.set_phase_label(SharedString::from(&snap.rung.phase_label));

    if let Some(ref n) = snap.notice {
        dash.set_notice_text(SharedString::from(&n.text));
        dash.set_notice_warn(n.warn);
    } else {
        dash.set_notice_text(SharedString::default());
        dash.set_notice_warn(false);
    }

    let update_ignored = snap
        .about
        .latest_version
        .as_deref()
        .zip(snap.about.ignored_version.as_deref())
        .map(|(latest, ignored)| {
            latest.trim_start_matches(['v', 'V']).eq_ignore_ascii_case(
                ignored.trim_start_matches(['v', 'V']),
            )
        })
        .unwrap_or(false);
    let update_notice =
        if snap.notice.is_none() && snap.about.update_status == "available" && !update_ignored {
            snap.about
                .latest_version
                .as_ref()
                .map(|v| format!("Update v{v} available in Settings → About."))
                .unwrap_or_default()
        } else {
            String::new()
        };
    dash.set_update_notice_text(SharedString::from(update_notice));

    dash.set_control_mode(SharedString::from(match snap.rung.control_mode {
        ControlMode::Manual => "manual",
        ControlMode::Auto => "auto",
    }));
    dash.set_is_dry_run(snap.rung.is_dry_run);
    dash.set_is_stabilized(snap.rung.is_stabilized);
    dash.set_dry_run_line(SharedString::from(if snap.rung.dry_run_line.is_empty() {
        "Dry run · observing without changing clocks"
    } else {
        &snap.rung.dry_run_line
    }));
    dash.set_reason_text(SharedString::from(if snap.rung.reason.is_empty() {
        "Observing current workload."
    } else {
        &snap.rung.reason
    }));

    dash.set_temp_value(SharedString::from(metrics.temp_value));
    dash.set_temp_unit(SharedString::from(metrics.temp_unit));
    dash.set_power_value(SharedString::from(metrics.power_value));
    dash.set_power_unit(SharedString::from(metrics.power_unit));
    dash.set_third_label(SharedString::from(metrics.third_label));
    dash.set_third_value(SharedString::from(metrics.third_value));
    dash.set_third_unit(SharedString::from(metrics.third_unit));
    dash.set_third_sub(SharedString::from(metrics.third_sub));
    dash.set_third_warn(metrics.third_warn);

    dash.set_active_rung(snap.rung.active_rung as i32);
    dash.set_proposed_rung(snap.rung.proposed_rung as i32);
    dash.set_ceiling_rung(snap.rung.ceiling_rung.map(|c| c as i32).unwrap_or(-1));

    let eff_idx = hovered_rung
        .filter(|&i| (0..=5).contains(&i))
        .unwrap_or_else(|| {
            if snap.rung.is_dry_run {
                snap.rung.proposed_rung.min(5) as i32
            } else {
                snap.rung.active_rung.min(5) as i32
            }
        });
    let detail = rungs
        .get(eff_idx as usize)
        .map(|r| r.detail.clone())
        .unwrap_or_default();
    dash.set_rung_detail_text(detail);

    // Rules
    dash.set_ai_mode(SharedString::from(ai_mode_str(snap.settings.ai_mode)));
    dash.set_idle_delay_value(SharedString::from(snap.settings.idle_delay_secs.to_string()));
    dash.set_idle_delay_label(SharedString::from(idle_delay_label(
        snap.settings.idle_delay_secs,
    )));

    // Settings — Island
    dash.set_island_behavior(SharedString::from(island_behavior_str(
        snap.settings.island_behavior,
    )));
    dash.set_island_placement(SharedString::from(island_placement_str(
        snap.settings.island_placement,
    )));
    dash.set_living_presence(snap.settings.living_presence);
    dash.set_gear_shift_toast(snap.settings.gear_shift_toast);
    sync_hotkey_ui(dash, snap, rec);

    // Settings — Appearance
    dash.set_theme_pref(SharedString::from(theme_str(snap.settings.theme)));
    dash.set_accent_pref(SharedString::from(accent_str(snap.settings.accent)));
    dash.set_glass_pref(SharedString::from(glass_str(snap.settings.glass)));

    // Settings — Safety
    let (cool_lbl, bal_lbl, high_lbl, therm_caption) = format_thermal_ui(
        snap.settings.thermal_preset,
        snap.capabilities.thermal_target_c,
        snap.capabilities.thermal_slowdown_c,
    );
    dash.set_thermal_preset(SharedString::from(thermal_preset_str(
        snap.settings.thermal_preset,
    )));
    dash.set_thermal_cool_label(SharedString::from(cool_lbl));
    dash.set_thermal_balanced_label(SharedString::from(bal_lbl));
    dash.set_thermal_high_label(SharedString::from(high_lbl));
    dash.set_thermal_caption(SharedString::from(therm_caption));
    let dry_locked = snap.settings.dry_run_locked_reason.is_some();
    dash.set_dry_run_setting(snap.settings.dry_run);
    dash.set_dry_run_locked(dry_locked);
    dash.set_dry_run_title(SharedString::from(if snap.mode == "live" {
        "Dry run"
    } else {
        "Dry run (observe only)"
    }));
    dash.set_dry_run_sub(SharedString::from(
        if let Some(ref reason) = snap.settings.dry_run_locked_reason {
            reason.as_str()
        } else if snap.mode == "live" {
            "Live GPU control active. Turn on to restore stock and observe."
        } else {
            "Simulate decisions without changing hardware limits."
        },
    ));
    dash.set_show_elevate_btn(dry_locked && snap.capabilities.admin_status == "No");
    dash.set_show_restore_stock_btn(snap.mode == "live");

    // Settings — About & Updates
    let sha_suffix = if snap.about.build_sha.is_empty() || snap.about.build_sha == "local" {
        String::new()
    } else {
        format!(" · {}", snap.about.build_sha)
    };
    dash.set_about_version_label(SharedString::from(format!(
        "Downshift v{}{sha_suffix}",
        snap.about.version
    )));
    dash.set_about_repo_label(SharedString::from(&snap.about.repo));
    dash.set_about_repo_url(SharedString::from(&snap.about.repo_url));
    let (upd_text, upd_warn, upd_busy) = update_status_summary(&snap.about);
    dash.set_update_status(SharedString::from(&snap.about.update_status));
    dash.set_update_status_text(SharedString::from(if update_ignored && snap.about.update_status == "available" {
        format!("{upd_text} · Ignored")
    } else {
        upd_text
    }));
    dash.set_update_status_warn(upd_warn);
    dash.set_update_busy(upd_busy);
    dash.set_update_available(snap.about.update_status == "available");
    dash.set_update_ignored(update_ignored);
    dash.set_latest_update_version(SharedString::from(
        snap.about.latest_version.as_deref().unwrap_or(""),
    ));
    dash.set_update_remind_hours(SharedString::from(
        snap.settings.update_remind_hours.to_string(),
    ));
    dash.set_release_url(SharedString::from(
        snap.about.release_url.as_deref().unwrap_or(""),
    ));
    dash.set_auto_check_updates(snap.about.auto_check_updates);

    // Settings — Advanced
    dash.set_cap_gpu_name(SharedString::from(&snap.capabilities.gpu_name));
    dash.set_cap_gpu_status(SharedString::from(&snap.capabilities.gpu_status));
    dash.set_cap_nvml_status(SharedString::from(&snap.capabilities.nvml_status));
    dash.set_cap_etw_status(SharedString::from(&snap.capabilities.etw_status));
    dash.set_cap_pdh_status(SharedString::from(&snap.capabilities.pdh_status));
    dash.set_cap_epp_status(SharedString::from(&snap.capabilities.cpu_epp_status));
    dash.set_cap_admin_status(SharedString::from(&snap.capabilities.admin_status));
    dash.set_cap_hotkey_status(SharedString::from(&snap.capabilities.hotkey_status));
    dash.set_cap_preview_status(SharedString::from(
        &snap.capabilities.same_screen_preview_status,
    ));
    dash.set_p8_safe_idle(snap.settings.p8_safe_idle);
    dash.set_nvenc_stream_bonus(snap.settings.nvenc_stream_bonus);
    dash.set_io_stability_pack(snap.settings.io_stability_pack);
    dash.set_wireless_receiver(SharedString::from(&snap.settings.wireless_receiver));
}

pub fn parse_control_mode(s: &str) -> ControlMode {
    if s == "manual" {
        ControlMode::Manual
    } else {
        ControlMode::Auto
    }
}

pub fn parse_ai_mode(s: &str) -> AiMode {
    match s {
        "max" => AiMode::Max,
        "whisper" => AiMode::Whisper,
        _ => AiMode::Efficiency,
    }
}

pub fn parse_game_tier(s: &str) -> GameTier {
    match s {
        "competitive" => GameTier::Competitive,
        "smooth" => GameTier::Smooth,
        "heavy" => GameTier::Heavy,
        _ => GameTier::Auto,
    }
}

pub fn parse_island_behavior(s: &str) -> IslandBehavior {
    match s {
        "click" => IslandBehavior::Click,
        "off" => IslandBehavior::Off,
        _ => IslandBehavior::Hover,
    }
}

pub fn parse_island_placement(s: &str) -> IslandPlacement {
    match s {
        "topCenter" => IslandPlacement::TopCenter,
        _ => IslandPlacement::BottomRight,
    }
}

pub fn parse_theme_mode(s: &str) -> ThemeMode {
    match s {
        "dark" => ThemeMode::Dark,
        "light" => ThemeMode::Light,
        _ => ThemeMode::System,
    }
}

pub fn parse_accent(s: &str) -> AccentColor {
    match s {
        "winBlue" => AccentColor::WinBlue,
        "graphite" => AccentColor::Graphite,
        "slateIndigo" => AccentColor::SlateIndigo,
        "deepPine" => AccentColor::DeepPine,
        _ => AccentColor::ArkeCopper,
    }
}

pub fn parse_glass(s: &str) -> GlassMaterial {
    match s {
        "mica" => GlassMaterial::Mica,
        "solid" => GlassMaterial::Solid,
        _ => GlassMaterial::Acrylic,
    }
}

pub fn parse_thermal_preset(s: &str) -> ThermalPreset {
    match s {
        "cool72" => ThermalPreset::Cool72,
        "high80" => ThermalPreset::High80,
        "open" => ThermalPreset::Open,
        _ => ThermalPreset::Balanced76,
    }
}

pub fn wire_callbacks(
    tray: &TrayWindow,
    dash: &DashboardWindow,
    dispatch: Rc<dyn Fn(V3UiCommand)>,
    on_hotkey_action: Rc<dyn Fn(HotkeyAction)>,
    on_rung_hover: Rc<dyn Fn(Option<i32>)>,
) {
    // Tray callbacks
    {
        let d = dispatch.clone();
        tray.on_open_dashboard(move |page| {
            let p = if page.is_empty() {
                None
            } else {
                Some(page.to_string())
            };
            d(V3UiCommand::OpenDashboard { page: p });
        });
    }
    {
        let d = dispatch.clone();
        tray.on_dismiss(move || d(V3UiCommand::DismissPopover));
    }
    {
        let d = dispatch.clone();
        tray.on_quit_app(move || d(V3UiCommand::QuitApp));
    }
    {
        let d = dispatch.clone();
        tray.on_control_mode_changed(move |m| {
            d(V3UiCommand::SetControlMode {
                mode: parse_control_mode(m.as_str()),
            });
        });
    }
    {
        let d = dispatch.clone();
        tray.on_rung_selected(move |r| {
            if (0..=5).contains(&r) {
                d(V3UiCommand::SelectRung { rung: r as u8 });
            }
        });
    }
    {
        let d = dispatch.clone();
        tray.on_game_mode_changed(move |m| {
            d(V3UiCommand::SetGameMode {
                mode: m.to_string(),
            });
        });
    }
    {
        let d = dispatch.clone();
        tray.on_ai_mode_changed(move |m| {
            d(V3UiCommand::SetAiMode {
                mode: parse_ai_mode(m.as_str()),
            });
        });
    }

    // Dashboard window chrome
    {
        let d = dispatch.clone();
        dash.on_drag_window(move || d(V3UiCommand::DragWindow));
    }
    {
        let d = dispatch.clone();
        dash.on_resize_window(move |dir| {
            d(V3UiCommand::ResizeWindow {
                direction: dir.to_string(),
            })
        });
    }
    {
        let d = dispatch.clone();
        dash.on_window_minimize(move || {
            d(V3UiCommand::WindowAction {
                action: "minimize".into(),
            })
        });
    }
    {
        let d = dispatch.clone();
        dash.on_window_maximize(move || {
            d(V3UiCommand::WindowAction {
                action: "maximize".into(),
            })
        });
    }
    {
        let d = dispatch.clone();
        dash.on_window_close(move || {
            d(V3UiCommand::WindowAction {
                action: "close".into(),
            })
        });
    }

    // Dashboard navigation & Now
    {
        let dash_weak = dash.as_weak();
        let hk = on_hotkey_action.clone();
        let rh = on_rung_hover.clone();
        dash.on_page_changed(move |p| {
            hk(HotkeyAction::Cancel);
            rh(None);
            if let Some(d) = dash_weak.upgrade() {
                d.set_active_page(p);
            }
        });
    }
    {
        let d = dispatch.clone();
        dash.on_control_mode_changed(move |m| {
            d(V3UiCommand::SetControlMode {
                mode: parse_control_mode(m.as_str()),
            });
        });
    }
    {
        let d = dispatch.clone();
        dash.on_rung_selected(move |r| {
            if (0..=5).contains(&r) {
                d(V3UiCommand::SelectRung { rung: r as u8 });
            }
        });
    }
    {
        let rh = on_rung_hover;
        dash.on_rung_hovered(move |idx| {
            if (0..=5).contains(&idx) {
                rh(Some(idx));
            } else {
                rh(None);
            }
        });
    }

    // Rules
    {
        let d = dispatch.clone();
        dash.on_game_rule_tier_changed(move |exe, tier| {
            d(V3UiCommand::SetGameRuleTier {
                exe: exe.to_string(),
                tier: parse_game_tier(tier.as_str()),
            });
        });
    }
    {
        let d = dispatch.clone();
        dash.on_reset_learned_rung(move |exe| {
            d(V3UiCommand::ResetLearnedRung {
                exe: exe.to_string(),
            });
        });
    }
    {
        let d = dispatch.clone();
        dash.on_ai_mode_changed(move |m| {
            d(V3UiCommand::SetAiMode {
                mode: parse_ai_mode(m.as_str()),
            });
        });
    }
    {
        let d = dispatch.clone();
        dash.on_idle_delay_changed(move |val| {
            if let Ok(seconds) = val.parse::<u64>() {
                if matches!(seconds, 0 | 60 | 120 | 300) {
                    d(V3UiCommand::SetIdleDelay { seconds });
                }
            }
        });
    }

    // Settings — Island & Hotkey
    {
        let d = dispatch.clone();
        dash.on_island_behavior_changed(move |b| {
            d(V3UiCommand::SetIslandBehavior {
                behavior: parse_island_behavior(b.as_str()),
            });
        });
    }
    {
        let d = dispatch.clone();
        dash.on_island_placement_changed(move |p| {
            d(V3UiCommand::SetIslandPlacement {
                placement: parse_island_placement(p.as_str()),
            });
        });
    }
    {
        let d = dispatch.clone();
        dash.on_living_presence_toggled(move |enabled| {
            d(V3UiCommand::SetLivingPresence { enabled });
        });
    }
    {
        let d = dispatch.clone();
        dash.on_gear_shift_toast_toggled(move |enabled| {
            d(V3UiCommand::SetGearShiftToast { enabled });
        });
    }
    {
        let hk = on_hotkey_action.clone();
        dash.on_hotkey_toggled(move |enabled| hk(HotkeyAction::Toggle(enabled)));
    }
    {
        let hk = on_hotkey_action.clone();
        dash.on_hotkey_start_recording(move || hk(HotkeyAction::Start));
    }
    {
        let hk = on_hotkey_action.clone();
        dash.on_hotkey_cancel_recording(move || hk(HotkeyAction::Cancel));
    }
    {
        let hk = on_hotkey_action.clone();
        dash.on_hotkey_clear(move || hk(HotkeyAction::Clear));
    }
    {
        let hk = on_hotkey_action.clone();
        dash.on_hotkey_focus_lost(move || hk(HotkeyAction::Cancel));
    }
    {
        let hk = on_hotkey_action.clone();
        dash.on_hotkey_key_down(move |text, ctrl, shift, alt, meta, repeat| {
            hk(HotkeyAction::KeyDown {
                text: text.to_string(),
                ctrl,
                shift,
                alt,
                meta,
                repeat,
            });
            true
        });
    }
    {
        let hk = on_hotkey_action;
        dash.on_hotkey_key_up(move |text, ctrl, shift, alt, _meta, _repeat| {
            hk(HotkeyAction::KeyUp {
                text: text.to_string(),
                ctrl,
                shift,
                alt,
            });
            true
        });
    }

    // Settings — Appearance & Safety
    {
        let d = dispatch.clone();
        dash.on_theme_changed(move |t| {
            d(V3UiCommand::SetTheme {
                theme: parse_theme_mode(t.as_str()),
            });
        });
    }
    {
        let d = dispatch.clone();
        dash.on_accent_changed(move |a| {
            d(V3UiCommand::SetAccent {
                accent: parse_accent(a.as_str()),
            });
        });
    }
    {
        let d = dispatch.clone();
        dash.on_glass_changed(move |g| {
            d(V3UiCommand::SetGlass {
                glass: parse_glass(g.as_str()),
            });
        });
    }
    {
        let d = dispatch.clone();
        dash.on_thermal_preset_changed(move |p| {
            d(V3UiCommand::SetThermalPreset {
                preset: parse_thermal_preset(p.as_str()),
            });
        });
    }
    {
        let d = dispatch.clone();
        dash.on_dry_run_toggled(move |enabled| {
            d(V3UiCommand::SetDryRun { enabled });
        });
    }
    {
        let d = dispatch.clone();
        dash.on_relaunch_elevated(move || d(V3UiCommand::RelaunchElevated));
    }
    {
        let d = dispatch.clone();
        dash.on_restore_stock(move || d(V3UiCommand::RestoreStock));
    }

    // Settings — About & Updates
    {
        let d = dispatch.clone();
        dash.on_report_issue(move || d(V3UiCommand::ReportIssueWithLogs));
    }
    {
        let d = dispatch.clone();
        dash.on_export_diagnostics(move || d(V3UiCommand::ExportDiagnostics));
    }
    {
        let d = dispatch.clone();
        dash.on_open_external_url(move |url| {
            d(V3UiCommand::OpenExternalUrl {
                url: url.to_string(),
            });
        });
    }
    {
        let d = dispatch.clone();
        dash.on_check_for_updates(move || d(V3UiCommand::CheckForUpdates));
    }
    {
        let d = dispatch.clone();
        dash.on_install_update(move || d(V3UiCommand::InstallUpdate));
    }
    {
        let d = dispatch.clone();
        dash.on_ignore_update(move |version| {
            d(V3UiCommand::IgnoreUpdate {
                version: version.to_string(),
            });
        });
    }
    {
        let d = dispatch.clone();
        dash.on_update_remind_hours_changed(move |val| {
            if let Ok(hours) = val.parse::<u32>() {
                if matches!(hours, 0 | 2 | 4 | 12 | 24) {
                    d(V3UiCommand::SetUpdateRemindHours { hours });
                }
            }
        });
    }
    {
        let d = dispatch.clone();
        dash.on_auto_check_updates_toggled(move |enabled| {
            d(V3UiCommand::SetAutoCheckUpdates { enabled });
        });
    }

    // Settings — Advanced
    {
        let d = dispatch.clone();
        dash.on_advanced_option_bool(move |key, val| {
            d(V3UiCommand::SetAdvancedOption {
                key: key.to_string(),
                value: serde_json::Value::Bool(val),
            });
        });
    }
    {
        let d = dispatch;
        dash.on_wireless_receiver_changed(move |val| {
            d(V3UiCommand::SetAdvancedOption {
                key: "wirelessReceiver".into(),
                value: serde_json::Value::String(val.to_string()),
            });
        });
    }
}

pub enum HotkeyAction {
    Toggle(bool),
    Start,
    Cancel,
    Clear,
    KeyDown {
        text: String,
        ctrl: bool,
        shift: bool,
        alt: bool,
        meta: bool,
        repeat: bool,
    },
    KeyUp {
        text: String,
        ctrl: bool,
        shift: bool,
        alt: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkey_recorder_accepts_two_mods_plus_f1_to_f11_and_normalizes() {
        let mut rec = HotkeyRecorderState::default();
        rec.start();

        let f9 = key_str(Key::F9);
        assert_eq!(
            rec.handle_key_down(f9.as_str(), true, false, true, false, false),
            RecorderOutcome::Updated
        );
        assert!(rec.error.is_none());
        assert_eq!(
            rec.draft_text.as_deref(),
            Some("Release to save Ctrl + Alt + F9…")
        );

        let committed = rec.handle_key_up(f9.as_str(), true, false, true);
        assert_eq!(
            committed,
            RecorderOutcome::Commit {
                modifiers: MOD_CONTROL | MOD_ALT,
                vk: 0x78,
                label: "Ctrl + Alt + F9".into(),
            }
        );
        assert!(!rec.active);
    }

    #[test]
    fn hotkey_recorder_rejects_bare_win_f12_single_three_and_nav_keys() {
        let mut rec = HotkeyRecorderState::default();
        rec.start();

        // Bare key
        rec.handle_key_down(key_str(Key::F5).as_str(), false, false, false, false, false);
        assert!(rec.error.as_deref().unwrap_or("").contains("Bare keys"));

        // Single modifier
        rec.handle_key_down(key_str(Key::F5).as_str(), true, false, false, false, false);
        assert!(rec.error.as_deref().unwrap_or("").contains("2 modifiers"));

        // Three modifiers
        rec.handle_key_down(key_str(Key::F5).as_str(), true, true, true, false, false);
        assert!(rec.error.as_deref().unwrap_or("").contains("2 modifiers"));

        // Win/Meta (left and right)
        rec.handle_key_down(key_str(Key::F5).as_str(), true, false, false, true, false);
        assert!(rec.error.as_deref().unwrap_or("").contains("Win key"));
        rec.handle_key_down(key_str(Key::MetaR).as_str(), false, false, false, false, false);
        assert!(rec.error.as_deref().unwrap_or("").contains("Win key"));

        // F12
        rec.handle_key_down(key_str(Key::F12).as_str(), true, true, false, false, false);
        assert!(rec.error.as_deref().unwrap_or("").contains("F12"));

        // OS nav key
        rec.handle_key_down(key_str(Key::Tab).as_str(), true, true, false, false, false);
        assert!(rec.error.as_deref().unwrap_or("").contains("OS navigation"));

        // Escape cancels
        assert_eq!(
            rec.handle_key_down(key_str(Key::Escape).as_str(), false, false, false, false, false),
            RecorderOutcome::Cancelled
        );
        assert!(!rec.active);
    }

    #[test]
    fn hotkey_recorder_shows_live_modifier_preview() {
        let mut rec = HotkeyRecorderState::default();
        rec.start();
        rec.handle_key_down(key_str(Key::Control).as_str(), true, true, false, false, false);
        assert_eq!(rec.draft_text.as_deref(), Some("Ctrl + Shift + …"));
        assert!(rec.pending_commit.is_none());

        rec.handle_key_up(key_str(Key::Shift).as_str(), true, false, false);
        assert_eq!(rec.draft_text.as_deref(), Some("Ctrl + …"));

        rec.handle_key_up(key_str(Key::Control).as_str(), false, false, false);
        assert_eq!(rec.draft_text.as_deref(), Some("Press 2 modifiers + F1–F11…"));
    }

    #[test]
    fn metric_formatting_and_commas_match_ui_contract() {
        assert_eq!(fmt_metric(None, false), "—");
        assert_eq!(fmt_metric(Some(64.4), true), "—");
        assert_eq!(fmt_metric(Some(f64::NAN), false), "—");
        assert_eq!(fmt_metric(Some(64.4), false), "64");
        assert_eq!(fmt_metric(Some(148.6), false), "149");
        assert_eq!(fmt_metric(Some(1234.0), false), "1,234");
    }

    #[test]
    fn compact_tray_threshold_selects_304_or_328() {
        assert_eq!(compact_tray_width_dip(1920.0, 1040.0), 328.0);
        assert_eq!(compact_tray_width_dip(419.0, 1000.0), 304.0);
        assert_eq!(compact_tray_width_dip(1024.0, 639.0), 304.0);
    }

    #[test]
    fn update_status_summary_handles_states() {
        let mut about = UiAbout {
            version: "3.6.1".into(),
            build_sha: "local".into(),
            repo: "zacariec/downshift".into(),
            repo_url: "https://github.com/zacariec/downshift".into(),
            update_status: "available".into(),
            latest_version: Some("3.6.1".into()),
            release_notes: None,
            release_url: None,
            download_progress: None,
            error: None,
            last_checked: Some("12:34".into()),
            auto_check_updates: true,
            ignored_version: None,
        };
        let (text, warn, busy) = update_status_summary(&about);
        assert_eq!(text, "Update available · v3.6.1 · Checked 12:34");
        assert!(!warn);
        assert!(!busy);

        about.update_status = "downloading".into();
        about.download_progress = Some(42);
        let (text, warn, busy) = update_status_summary(&about);
        assert_eq!(text, "Downloading v3.6.1… 42%");
        assert!(!warn);
        assert!(busy);

        about.update_status = "error".into();
        about.error = Some("Network error".into());
        let (text, warn, busy) = update_status_summary(&about);
        assert_eq!(text, "Network error");
        assert!(warn);
        assert!(!busy);
    }

    #[test]
    fn parse_chord_label_normalizes_or_defaults() {
        assert_eq!(
            parse_chord_label("Alt + Ctrl + F3"),
            (MOD_CONTROL | MOD_ALT, 0x72, "Ctrl + Alt + F3".into())
        );
        assert_eq!(
            parse_chord_label(""),
            (
                DEFAULT_HOTKEY_MODIFIERS,
                DEFAULT_HOTKEY_VK,
                DEFAULT_HOTKEY_LABEL.into()
            )
        );
    }

    #[test]
    fn v36_thermal_preset_roundtrip_and_dynamic_labels() {
        assert_eq!(thermal_preset_str(ThermalPreset::Open), "open");
        assert_eq!(parse_thermal_preset("open"), ThermalPreset::Open);
        assert_eq!(parse_thermal_preset("cool72"), ThermalPreset::Cool72);
        assert_eq!(parse_thermal_preset("balanced76"), ThermalPreset::Balanced76);
        assert_eq!(parse_thermal_preset("high80"), ThermalPreset::High80);

        let (cool, bal, high, cap) =
            format_thermal_ui(ThermalPreset::Balanced76, Some(83.0), Some(93.0));
        assert_eq!(cool, "Cool 76°C");
        assert_eq!(bal, "Balanced 80°C");
        assert_eq!(high, "High 83°C");
        assert_eq!(
            cap,
            "R4 80°C · R3 83°C · R2 86°C · R1 89°C · GPU target 83°C / slowdown 93°C"
        );

        let (_, _, _, open_cap) =
            format_thermal_ui(ThermalPreset::Open, Some(83.0), Some(93.0));
        assert_eq!(
            open_cap,
            "Open: VBIOS only · auto downshift stays active · GPU target 83°C / slowdown 93°C"
        );

        let (_, _, _, no_hw_cap) = format_thermal_ui(ThermalPreset::Open, None, None);
        assert_eq!(no_hw_cap, "Open: VBIOS only · auto downshift stays active");
    }
}
