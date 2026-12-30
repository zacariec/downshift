use crate::storage::{ensure_no_reparse_point, FileStore};
use crate::v3_types::{
    AccentColor, AiMode, GameTier, GlassMaterial, IslandBehavior, IslandPlacement, ThemeMode,
    ThermalPreset, V3_SCHEMA_VERSION,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const V3_CONFIG_FILE: &str = "v3-config.json";
const MAX_V3_CONFIG_BYTES: u64 = 512 * 1024;

pub const DEFAULT_HOTKEY_CHORD: &str = "Ctrl + Shift + F9";
/// `MOD_CONTROL (0x0002) | MOD_SHIFT (0x0004)`.
pub const DEFAULT_HOTKEY_MODIFIERS: u32 = 0x0002 | 0x0004;
/// `VK_F9`.
pub const DEFAULT_HOTKEY_VK: u32 = 0x78;

fn default_schema_version() -> u32 {
    V3_SCHEMA_VERSION
}
fn default_true() -> bool {
    true
}
fn default_idle_delay() -> u64 {
    120
}
fn default_hotkey_chord() -> String {
    DEFAULT_HOTKEY_CHORD.into()
}
fn default_hotkey_modifiers() -> u32 {
    DEFAULT_HOTKEY_MODIFIERS
}
fn default_hotkey_vk() -> u32 {
    DEFAULT_HOTKEY_VK
}
fn default_wireless_receiver() -> String {
    "None selected".into()
}
fn default_update_remind_hours() -> u32 {
    4
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct V3Config {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub island_placement: IslandPlacement,
    #[serde(default)]
    pub island_behavior: IslandBehavior,
    #[serde(default = "default_true")]
    pub auto_hide_fullscreen: bool,
    #[serde(default = "default_true")]
    pub living_presence: bool,
    #[serde(default = "default_true")]
    pub gear_shift_toast: bool,
    #[serde(default)]
    pub fullscreen_hotkey_enabled: bool,
    #[serde(default = "default_hotkey_chord")]
    pub fullscreen_hotkey_chord: String,
    #[serde(default = "default_hotkey_modifiers")]
    pub fullscreen_hotkey_modifiers: u32,
    #[serde(default = "default_hotkey_vk")]
    pub fullscreen_hotkey_vk: u32,
    #[serde(default)]
    pub theme: ThemeMode,
    #[serde(default)]
    pub accent: AccentColor,
    #[serde(default)]
    pub glass: GlassMaterial,
    #[serde(default)]
    pub thermal_preset: ThermalPreset,
    #[serde(default = "default_true")]
    pub dry_run: bool,
    #[serde(default)]
    pub ai_mode: AiMode,
    #[serde(default = "default_idle_delay")]
    pub idle_delay_secs: u64,
    #[serde(default = "default_true")]
    pub p8_safe_idle: bool,
    #[serde(default = "default_true")]
    pub auto_check_updates: bool,
    #[serde(default)]
    pub ignored_update_version: Option<String>,
    #[serde(default = "default_update_remind_hours")]
    pub update_remind_hours: u32,
    #[serde(default)]
    pub nvenc_stream_bonus: bool,
    #[serde(default)]
    pub io_stability_pack: bool,
    #[serde(default = "default_wireless_receiver")]
    pub wireless_receiver: String,
    #[serde(default)]
    pub game_tiers: BTreeMap<String, GameTier>,
    #[serde(default)]
    pub game_fps_caps: BTreeMap<String, f64>,
    #[serde(default)]
    pub learned_game_rungs: BTreeMap<String, u8>,
}

impl Default for V3Config {
    fn default() -> Self {
        Self {
            schema_version: V3_SCHEMA_VERSION,
            island_placement: IslandPlacement::BottomRight,
            island_behavior: IslandBehavior::Hover,
            auto_hide_fullscreen: true,
            living_presence: true,
            gear_shift_toast: true,
            fullscreen_hotkey_enabled: false,
            fullscreen_hotkey_chord: DEFAULT_HOTKEY_CHORD.into(),
            fullscreen_hotkey_modifiers: DEFAULT_HOTKEY_MODIFIERS,
            fullscreen_hotkey_vk: DEFAULT_HOTKEY_VK,
            theme: ThemeMode::System,
            accent: AccentColor::ArkeCopper,
            glass: GlassMaterial::Acrylic,
            thermal_preset: ThermalPreset::Balanced76,
            dry_run: false,
            ai_mode: AiMode::Efficiency,
            idle_delay_secs: 120,
            p8_safe_idle: true,
            auto_check_updates: true,
            ignored_update_version: None,
            update_remind_hours: 4,
            nvenc_stream_bonus: false,
            io_stability_pack: false,
            wireless_receiver: "None selected".into(),
            game_tiers: BTreeMap::new(),
            game_fps_caps: BTreeMap::new(),
            learned_game_rungs: BTreeMap::new(),
        }
    }
}

impl V3Config {
    pub fn observe_only_default() -> Self {
        let mut cfg = Self::default();
        cfg.dry_run = true;
        cfg
    }

    pub fn lookup_game_tier(&self, exe: &str) -> GameTier {
        self.game_tiers
            .get(&exe.to_ascii_lowercase())
            .copied()
            .unwrap_or(GameTier::Auto)
    }

    pub fn lookup_game_fps_cap(&self, exe: &str) -> Option<f64> {
        self.game_fps_caps
            .get(&exe.to_ascii_lowercase())
            .copied()
            .filter(|v| v.is_finite() && *v >= 20.0 && *v <= 1000.0)
    }

    pub fn lookup_learned_rung(&self, exe: &str) -> Option<u8> {
        self.learned_game_rungs
            .get(&exe.to_ascii_lowercase())
            .copied()
            .filter(|r| (2..=5).contains(r))
    }
}

pub fn v3_config_path(store: &FileStore) -> PathBuf {
    store.root().join(V3_CONFIG_FILE)
}

/// Load `v3-config.json` from `path`.
/// Never panics and never silently enables live writes on error:
/// corrupt, oversized, reparse-point, or unknown-schema files fall back to
/// `V3Config::observe_only_default()` with a clear warning notice.
pub fn load_v3_config(path: &Path) -> (V3Config, Option<String>) {
    if !path.exists() && fs::symlink_metadata(path).is_err() {
        return (V3Config::default(), None);
    }

    if let Err(e) = ensure_no_reparse_point(path) {
        return (
            V3Config::observe_only_default(),
            Some(format!(
                "v3-config.json rejected ({e}); starting observe-only with defaults."
            )),
        );
    }

    let meta = match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => m,
        _ => {
            return (
                V3Config::observe_only_default(),
                Some("v3-config.json is not a regular file; starting observe-only with defaults.".into()),
            );
        }
    };

    if meta.len() == 0 || meta.len() > MAX_V3_CONFIG_BYTES {
        return (
            V3Config::observe_only_default(),
            Some("v3-config.json is empty or oversized; starting observe-only with defaults.".into()),
        );
    }

    let raw = match fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            return (
                V3Config::observe_only_default(),
                Some(format!(
                    "v3-config.json could not be read ({e}); starting observe-only with defaults."
                )),
            );
        }
    };

    let text = match std::str::from_utf8(&raw) {
        Ok(t) => t.trim_start_matches('\u{FEFF}'),
        Err(_) => {
            return (
                V3Config::observe_only_default(),
                Some("v3-config.json is not valid UTF-8; starting observe-only with defaults.".into()),
            );
        }
    };

    let mut cfg: V3Config = match serde_json::from_str(text) {
        Ok(c) => c,
        Err(e) => {
            return (
                V3Config::observe_only_default(),
                Some(format!(
                    "v3-config.json is corrupt ({e}); starting observe-only with defaults."
                )),
            );
        }
    };

    if cfg.schema_version != V3_SCHEMA_VERSION {
        return (
            V3Config::observe_only_default(),
            Some(format!(
                "v3-config.json has unsupported schema version {} (expected {}); starting observe-only with defaults.",
                cfg.schema_version, V3_SCHEMA_VERSION
            )),
        );
    }

    // Phases 1-3 strictly enforce observe-only defaults for invalid idle delays.
    if !matches!(cfg.idle_delay_secs, 0 | 60 | 120 | 300) {
        cfg.idle_delay_secs = 120;
    }
    if !matches!(cfg.update_remind_hours, 0 | 2 | 4 | 12 | 24) {
        cfg.update_remind_hours = 4;
    }

    // Never allow config deserialization to turn dry_run off implicitly when schema is unknown.
    (cfg, None)
}

pub fn save_v3_config(store: &FileStore, cfg: &V3Config) -> io::Result<()> {
    let path = v3_config_path(store);
    let bytes = serde_json::to_vec_pretty(cfg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    store.atomic_write::<fn() -> io::Result<bool>>(&path, &bytes, false, None)
}

pub fn load_v3_config_from_store(store: &FileStore) -> (V3Config, Option<String>) {
    load_v3_config(&v3_config_path(store))
}
