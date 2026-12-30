pub mod engine;
pub mod hardware;
pub mod profile;
pub mod profiler;
pub mod rules;
pub mod state;
pub mod storage;
pub mod thermal;
pub mod v3_classifier;
pub mod v3_config;
pub mod v3_governor;
pub mod v3_journal;
pub mod v3_thermal;
pub mod v3_types;

pub use engine::{ApplyOutcome, EngineError, ProfileEngine};
pub use hardware::{
    HardwareBackend, IoAuditStatus, MockHardware, PowerPlan, ProcessSnapshot, TelemetryReading,
};
pub use profile::{PowerGuids, ProfileId, ProfileSpec, CS2_PLAN_NAME, HOT_PLAN_NAME};
pub use profiler::{GameProfiler, ProfilerConfig};
pub use rules::{RuleDecision, RuleEvaluator};
pub use state::{
    AppConfig, AutoRule, BottleneckKind, DraftStatus, GameDraft, IoPackConfig, RuleMatchKind,
    SavedState, SwitchMode, ThemePreference, ThermalConfig, ThermalStep,
};
pub use storage::FileStore;
pub use thermal::{ThermalGuard, ThermalStatus};
pub use v3_classifier::{is_known_ai_hint, is_media_or_desktop_excluded, suggest_tier_from_refresh, WorkloadClassifier};
pub use v3_config::{
    load_v3_config, load_v3_config_from_store, save_v3_config, v3_config_path, V3Config,
    DEFAULT_HOTKEY_CHORD, DEFAULT_HOTKEY_MODIFIERS, DEFAULT_HOTKEY_VK, V3_CONFIG_FILE,
};
pub use v3_governor::{AdaptiveGovernor, AntiFlapRatchet};
pub use v3_journal::{
    load_journal, save_journal, v3_journal_path, AdapterIdentity, JournalCoordinator,
    JournalOpKind, JournalOpStatus, NoWriter, PendingOperation, PowerValuesMw, RecoveryJournal,
    RollbackStatus, WriteGate, V3_JOURNAL_FILE,
};
pub use v3_thermal::ThermalGuard as V3ThermalGuard;
pub use v3_types::{
    derive_rungs, AccentColor, AiMode, ConstrainedTarget, ControlMode, DecisionLogEntry,
    DeviceCapabilities, DisplayInfo, ForegroundContext, FpsQuality, GameSessionKey, GameTier,
    GlassMaterial, GovernorDecision, GovernorPhase, GpuVendor, IslandBehavior, IslandPlacement,
    IslandSummary, NormalizedRung, Observation, PciBusId, ResolvedGameTier, RungIntent,
    SignalQuality, ThemeMode, ThermalPreset, ThermalThresholds, WorkloadKind, WorkloadSignal,
    WorkloadState, V3_SCHEMA_VERSION,
};
