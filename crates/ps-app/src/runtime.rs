//! Downshift v3.2 Phase 4 runtime.
//!
//! Safety & UX invariants:
//! - Elevated + `!read_only && !smoke` + desktop NVIDIA GPU enables journaled live NVML control
//!   via `JournalCoordinator<NvmlWriteGate>` with `Dry run` unlocked and OFF by default on fresh configs.
//! - `--smoke` and `--read-only` strictly bind non-writable `WindowsHardware` and lock `dry_run = true`.
//! - Standard-user (unelevated) runs safely read-only with one-click administrator relaunch.
//! - Toggling `Dry run` ON restores stock baseline immediately; clean exit calls `shutdown_restore()`.
//! - Preserves v1/v2 data files untouched; writes exclusively to `v3-config.json` and `v3-journal.json`.

use crate::diagnostics::{self, DiagnosticBundle, DiagnosticsRecorder};
use crate::ipc::{
    UiAbout, UiCapabilities, UiDecisionRow, UiDisplayRow, UiGameRuleRow, UiNotice, UiRungItem,
    UiRungState, UiSettings, UiTelemetry, UiWorkload, V3UiCommand, V3UiSnapshot,
};
use crate::island::{ToastKind, ToastPayload, GEAR_SHIFT_TOAST_MS, UPDATE_TOAST_MS};
use crate::updater::{self, ReleaseInfo, UpdateCheckResult, UpdateError, WinHttpTransport};
use chrono::Local;
use ps_core::{
    derive_rungs, load_journal, load_v3_config_from_store, save_v3_config, suggest_tier_from_refresh,
    v3_journal_path, AccentColor, AdaptiveGovernor, AdapterIdentity, AiMode, ControlMode,
    DecisionLogEntry, DeviceCapabilities, DisplayInfo, FileStore, ForegroundContext, FpsQuality,
    GameTier, GlassMaterial, GovernorDecision, HardwareBackend, IslandBehavior, IslandPlacement,
    IslandSummary, JournalCoordinator, NormalizedRung, Observation, PowerValuesMw,
    RecoveryJournal,
    ResolvedGameTier, RollbackStatus, SignalQuality, ThemeMode, V3Config, V3ThermalGuard,
    WorkloadClassifier, WorkloadKind, WorkloadSignal, WorkloadState, V3_SCHEMA_VERSION,
};
use ps_hw::{security, NvmlWriteGate, WindowsHardware};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const MAX_RECENT_DECISIONS: usize = 4;
const REASON_READ_ONLY: &str = "Started in read-only mode.";
const REASON_NEEDS_ADMIN: &str = "Run as administrator to enable live GPU control.";
const REASON_NO_WRITABLE_GPU: &str =
    "No writable NVIDIA GPU detected (read-only telemetry).";
const SAME_SCREEN_PREVIEW_STATUS: &str = "Borderless DWM (FSE -> 2nd display/hidden)";

pub struct AppRuntime {
    hw: Arc<WindowsHardware>,
    store: FileStore,
    coordinator: Mutex<Option<JournalCoordinator<NvmlWriteGate>>>,
    adapter_id: Option<AdapterIdentity>,
    can_live_write: bool,
    dry_run_locked: bool,
    dry_run_locked_reason: Option<String>,
    write_gen: AtomicU64,
    read_only_flag: bool,
    #[allow(dead_code)]
    smoke: bool,
    elevated: bool,
    monotonic_origin: Instant,
    inner: Mutex<RuntimeState>,
    poll_lock: Mutex<()>,
    worker: Mutex<Option<JoinHandle<()>>>,
    ui_visible: AtomicBool,
    stop_flag: AtomicBool,
    restored_on_shutdown: AtomicBool,
    notify_ui: Arc<dyn Fn() + Send + Sync>,
    shell_sync_handler: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    toast_handler: Mutex<Option<Arc<dyn Fn(ToastPayload) + Send + Sync>>>,
}

type ShellSyncKey = (WorkloadSignal, u8, String, bool, bool, bool, bool);

struct RuntimeState {
    config: V3Config,
    caps: DeviceCapabilities,
    rungs: [NormalizedRung; 6],
    classifier: WorkloadClassifier,
    governor: AdaptiveGovernor,
    thermal: V3ThermalGuard,
    last_obs: Observation,
    last_workload: WorkloadState,
    last_decision: GovernorDecision,
    last_summary: Arc<IslandSummary>,
    last_summary_seq: u64,
    displays: Vec<DisplayInfo>,
    recent_decisions: VecDeque<DecisionLogEntry>,
    diagnostics: DiagnosticsRecorder,
    last_logged_key: Option<(WorkloadKind, u8, bool)>,
    prev_toast_state: Option<(WorkloadKind, u8, bool)>,
    fullscreen_hotkey_error: Option<String>,
    hotkey_registered_label: Option<String>,
    preview_skip_reason: Option<String>,
    borderless_qualified: bool,
    last_fullscreen_state: bool,
    notice: Option<UiNotice>,
    notice_expires: Option<Instant>,
    busy: bool,
    system_dark: bool,
    reduced_motion: bool,
    journal_status_note: Option<String>,
    pdh_status: String,
    etw_status: String,
    nvml_status: String,
    verified_rung: Option<u8>,
    live_write_paused: bool,
    last_nvml_poll_ms: Option<u64>,
    last_shell_key: Option<ShellSyncKey>,
    update: UpdateState,
}

struct UpdateState {
    status: String,
    available: Option<ReleaseInfo>,
    latest_version: Option<String>,
    release_notes: Option<String>,
    release_url: Option<String>,
    download_progress: Option<u8>,
    error: Option<String>,
    last_checked: Option<String>,
    last_check_instant: Option<Instant>,
    last_remind_instant: Option<Instant>,
}

impl Default for UpdateState {
    fn default() -> Self {
        Self {
            status: "idle".into(),
            available: None,
            latest_version: None,
            release_notes: None,
            release_url: None,
            download_progress: None,
            error: None,
            last_checked: None,
            last_check_instant: None,
            last_remind_instant: None,
        }
    }
}

const UPDATE_STARTUP_DELAY: Duration = Duration::from_secs(15);
const UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(6 * 3600);

fn recovery_notice_for(outcome: &RollbackStatus) -> UiNotice {
    match outcome {
        RollbackStatus::Restored => UiNotice {
            text: "Recovered prior session · GPU restored to stock baseline.".into(),
            warn: false,
        },
        RollbackStatus::BlockedReboot { .. } => UiNotice {
            text: "Prior journal is from a previous boot; skipped blind replay.".into(),
            warn: true,
        },
        RollbackStatus::BlockedIdentityMismatch { .. } => UiNotice {
            text: "Prior journal GPU UUID/PCI did not match; skipped recovery.".into(),
            warn: true,
        },
        RollbackStatus::BlockedExternalOwner { .. } => UiNotice {
            text: "Another tuner changed GPU power limit; skipped recovery overwrite.".into(),
            warn: true,
        },
        RollbackStatus::Failed { reason } => UiNotice {
            text: format!("Recovery could not restore baseline: {reason}"),
            warn: true,
        },
        RollbackStatus::BlockedCorrupt { reason } => UiNotice {
            text: format!("Recovery journal was corrupt: {reason}"),
            warn: true,
        },
        RollbackStatus::Clean => UiNotice {
            text: "Prior journal was clean.".into(),
            warn: false,
        },
        RollbackStatus::Pending => UiNotice {
            text: "Recovery journal remained pending.".into(),
            warn: true,
        },
    }
}

impl AppRuntime {
    pub fn new(
        read_only_flag: bool,
        smoke: bool,
        system_dark: bool,
        reduced_motion: bool,
        notify_ui: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Arc<Self>, String> {
        let store = FileStore::live().map_err(|e| e.to_string())?;
        let elevated = security::is_process_elevated();
        let can_flag = !read_only_flag && !smoke && elevated;

        let enable_etw = !smoke && elevated;
        let enable_pdh = !smoke;
        let hw = Arc::new(WindowsHardware::new_v3(can_flag, enable_pdh, enable_etw));

        let (mut config, config_warn) = load_v3_config_from_store(&store);
        config.auto_hide_fullscreen = true;

        let caps_list = hw.discover_gpu_capabilities();
        let mut caps = caps_list.into_iter().next().unwrap_or_default();
        let displays = hw.enumerate_displays();

        let adapter_id = if !caps.uuid.is_empty() {
            Some(AdapterIdentity {
                uuid: caps.uuid.clone(),
                pci_bus: caps.pci_bus,
                adapter_index: caps.index,
                luid: caps.adapter_luid,
            })
        } else {
            None
        };

        let baseline_mw_opt = compute_stock_baseline_mw(caps.current_power_limit_mw, caps.default_power_mw);
        let has_writable_gpu = can_flag
            && caps.vendor == ps_core::GpuVendor::Nvidia
            && adapter_id.is_some()
            && baseline_mw_opt.is_some()
            && (caps.can_set_power_limit || caps.can_lock_clocks);

        let mut recovery_notice: Option<UiNotice> = None;
        let mut journal_status_note: Option<String> = None;
        let mut coordinator: Option<JournalCoordinator<NvmlWriteGate>> = None;

        if has_writable_gpu {
            let adapter = adapter_id.clone().unwrap();
            match load_journal(&v3_journal_path(&store)) {
                Ok(Some(prev_journal)) => {
                    let needs_recovery = prev_journal.pending.is_some()
                        || prev_journal.last_verified != prev_journal.baseline
                        || matches!(
                            prev_journal.rollback_status,
                            RollbackStatus::Pending | RollbackStatus::Failed { .. }
                        );
                    if needs_recovery {
                        let gate = NvmlWriteGate::new(Arc::clone(&hw));
                        let mut rec = JournalCoordinator::new(gate, store.clone(), prev_journal);
                        let outcome = rec.recover(hw.boot_stamp(), &adapter);
                        recovery_notice = Some(recovery_notice_for(&outcome));
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    recovery_notice = Some(UiNotice {
                        text: format!("v3 journal notice: {e}"),
                        warn: true,
                    });
                }
            }

            // Re-read live power limit after any recovery so fresh baseline reflects stock reality,
            // while never letting a stale lowered cap <= default poison the baseline.
            let sampled_limit = hw
                .sample_nvml_v3(Some(&adapter.uuid))
                .and_then(|s| s.power_limit_mw);
            let fresh_limit = compute_stock_baseline_mw(sampled_limit, caps.default_power_mw)
                .or(baseline_mw_opt);
            if let Some(mw) = fresh_limit {
                caps.current_power_limit_mw = Some(mw);
            }
            let baseline = PowerValuesMw {
                power_limit_mw: fresh_limit,
                min_clock_mhz: None,
                max_clock_mhz: None,
                clock_locked: false,
            };
            let fresh_journal = RecoveryJournal::new(
                "ps-v3".into(),
                hw.boot_stamp(),
                caps.driver_generation.clone(),
                adapter,
                baseline,
            );
            coordinator = Some(JournalCoordinator::new(
                NvmlWriteGate::new(Arc::clone(&hw)),
                store.clone(),
                fresh_journal,
            ));
        } else {
            journal_status_note = match load_journal(&v3_journal_path(&store)) {
                Ok(Some(_j)) => Some("Prior v3 journal found (read-only audit).".into()),
                Ok(None) => None,
                Err(e) => Some(format!("v3 journal notice: {e}")),
            };
        }

        let can_live_write = coordinator.is_some();
        let (dry_run_locked, dry_run_locked_reason) = if !can_live_write {
            config.dry_run = true;
            let reason = if read_only_flag || smoke {
                REASON_READ_ONLY
            } else if !elevated {
                REASON_NEEDS_ADMIN
            } else {
                REASON_NO_WRITABLE_GPU
            };
            (true, Some(reason.to_string()))
        } else {
            (false, None)
        };

        let rungs = derive_rungs(&caps);

        let nvml_status = if caps.vendor == ps_core::GpuVendor::Nvidia && !caps.uuid.is_empty() {
            if can_live_write {
                "Live (read/write)".to_string()
            } else {
                "Read-only".to_string()
            }
        } else {
            "Unavailable".to_string()
        };
        let etw_status = if hw.etw_active() {
            "Available".to_string()
        } else if !elevated {
            "Needs elevation".to_string()
        } else if smoke {
            "Skipped (smoke)".to_string()
        } else {
            "Unavailable".to_string()
        };
        let pdh_status = if enable_pdh {
            "Warming".to_string()
        } else {
            "Skipped (smoke)".to_string()
        };

        let mut classifier = WorkloadClassifier::new(config.idle_delay_secs);
        let mut governor = AdaptiveGovernor::new(dry_run_locked);
        let mut thermal = V3ThermalGuard::new(config.thermal_preset);
        thermal.set_gpu_thermal_limits(caps.thermal_target_c, caps.thermal_slowdown_c);
        let obs = Observation::default();
        let wl = classifier.step(&obs, &config.game_tiers);
        let decision = governor.evaluate(&obs, &wl, &config, &rungs, &mut thermal, None);

        let initial_notice = recovery_notice.or_else(|| {
            config_warn.map(|text| UiNotice { text, warn: true })
        });
        let notice_expires = initial_notice
            .as_ref()
            .map(|_| Instant::now() + Duration::from_secs(18));

        let initial_summary = Arc::new(build_island_summary(&wl, &decision, &obs));

        let runtime = Arc::new(Self {
            hw,
            store,
            coordinator: Mutex::new(coordinator),
            adapter_id,
            can_live_write,
            dry_run_locked,
            dry_run_locked_reason,
            write_gen: AtomicU64::new(0),
            read_only_flag,
            smoke,
            elevated,
            monotonic_origin: Instant::now(),
            inner: Mutex::new(RuntimeState {
                config,
                caps,
                rungs,
                classifier,
                governor,
                thermal,
                last_obs: obs,
                last_workload: wl,
                last_decision: decision,
                last_summary: initial_summary,
                last_summary_seq: 1,
                displays,
                recent_decisions: VecDeque::with_capacity(MAX_RECENT_DECISIONS),
                diagnostics: DiagnosticsRecorder::new(),
                last_logged_key: None,
                prev_toast_state: None,
                fullscreen_hotkey_error: None,
                hotkey_registered_label: None,
                preview_skip_reason: None,
                borderless_qualified: false,
                last_fullscreen_state: false,
                notice: initial_notice,
                notice_expires,
                busy: false,
                system_dark,
                reduced_motion,
                journal_status_note,
                pdh_status,
                etw_status,
                nvml_status,
                verified_rung: None,
                live_write_paused: false,
                last_nvml_poll_ms: None,
                last_shell_key: None,
                update: UpdateState::default(),
            }),
            poll_lock: Mutex::new(()),
            worker: Mutex::new(None),
            ui_visible: AtomicBool::new(false),
            stop_flag: AtomicBool::new(false),
            restored_on_shutdown: AtomicBool::new(false),
            notify_ui,
            shell_sync_handler: Mutex::new(None),
            toast_handler: Mutex::new(None),
        });

        // Take one immediate read-only sample so tray / smoke / first open have real telemetry.
        runtime.poll_once(true);
        Ok(runtime)
    }

    pub fn is_elevated(&self) -> bool {
        self.elevated
    }

    pub fn set_notice(&self, text: String, warn: bool, secs: u64) {
        if let Ok(mut st) = self.inner.lock() {
            st.notice = Some(UiNotice { text, warn });
            st.notice_expires = if secs > 0 {
                Some(Instant::now() + Duration::from_secs(secs))
            } else {
                None
            };
        }
        (self.notify_ui)();
    }

    pub fn store(&self) -> &FileStore {
        &self.store
    }

    pub fn set_ui_visible(&self, visible: bool) {
        self.ui_visible.store(visible, Ordering::Relaxed);
    }

    pub fn set_shell_sync_handler(&self, handler: Arc<dyn Fn() + Send + Sync>) {
        if let Ok(mut slot) = self.shell_sync_handler.lock() {
            *slot = Some(handler);
        }
    }

    fn sync_shell(&self) {
        let handler = self.shell_sync_handler.lock().ok().and_then(|g| g.clone());
        if let Some(h) = handler {
            h();
        }
    }

    fn notify_shell_and_ui(&self) {
        self.sync_shell();
        (self.notify_ui)();
    }

    pub fn set_toast_handler(&self, handler: Arc<dyn Fn(ToastPayload) + Send + Sync>) {
        if let Ok(mut slot) = self.toast_handler.lock() {
            *slot = Some(handler);
        }
    }

    fn send_toast(&self, payload: ToastPayload) {
        let handler = self.toast_handler.lock().ok().and_then(|g| g.clone());
        if let Some(h) = handler {
            h(payload);
        }
    }

    pub fn set_system_dark(&self, dark: bool) {
        if let Ok(mut st) = self.inner.lock() {
            st.system_dark = dark;
        }
        (self.notify_ui)();
    }

    pub fn set_reduced_motion(&self, reduced: bool) {
        if let Ok(mut st) = self.inner.lock() {
            st.reduced_motion = reduced;
        }
    }

    pub fn is_reduced_motion(&self) -> bool {
        self.inner
            .lock()
            .map(|st| st.reduced_motion)
            .unwrap_or(false)
    }

    pub fn resolved_dark_mode(&self) -> bool {
        let Ok(st) = self.inner.lock() else {
            return true;
        };
        match st.config.theme {
            ThemeMode::Dark => true,
            ThemeMode::Light => false,
            ThemeMode::System => st.system_dark,
        }
    }

    pub fn config_copy(&self) -> V3Config {
        self.inner
            .lock()
            .map(|st| st.config.clone())
            .unwrap_or_default()
    }

    #[allow(dead_code)]
    pub fn displays_copy(&self) -> Vec<DisplayInfo> {
        self.inner
            .lock()
            .map(|st| st.displays.clone())
            .unwrap_or_default()
    }

    pub fn island_context(
        &self,
    ) -> (
        Arc<IslandSummary>,
        u64,
        IslandBehavior,
        IslandPlacement,
        bool,
        bool,
        bool,
        Option<String>,
        Vec<DisplayInfo>,
    ) {
        let st = self.inner.lock().unwrap();
        (
            Arc::clone(&st.last_summary),
            st.last_summary_seq,
            st.config.island_behavior,
            st.config.island_placement,
            st.config.living_presence,
            st.last_obs.foreground.is_fullscreen_candidate,
            st.borderless_qualified,
            st.last_obs.foreground.display_id.clone(),
            st.displays.clone(),
        )
    }

    pub fn set_hotkey_runtime_status(&self, active_label: Option<String>, error: Option<String>) {
        if let Ok(mut st) = self.inner.lock() {
            st.hotkey_registered_label = active_label;
            st.fullscreen_hotkey_error = error;
        }
        (self.notify_ui)();
    }

    pub fn record_preview_skip_reason(&self, reason: String) {
        if let Ok(mut st) = self.inner.lock() {
            st.preview_skip_reason = Some(reason);
        }
    }

    pub fn refresh_displays(&self) {
        let displays = self.hw.enumerate_displays();
        if let Ok(mut st) = self.inner.lock() {
            st.displays = displays;
        }
        self.notify_shell_and_ui();
    }

    /// Persist a validated hotkey change into `v3-config.json` (called ONLY after OS registration
    /// succeeds, or when disabling/clearing).
    pub fn persist_hotkey_config(&self, enabled: bool, modifiers: u32, vk: u32, label: String) {
        let mut to_save = None;
        if let Ok(mut st) = self.inner.lock() {
            st.config.fullscreen_hotkey_enabled = enabled;
            st.config.fullscreen_hotkey_modifiers = modifiers;
            st.config.fullscreen_hotkey_vk = vk;
            st.config.fullscreen_hotkey_chord = label.clone();
            st.fullscreen_hotkey_error = None;
            st.hotkey_registered_label = if enabled && !label.is_empty() {
                Some(label)
            } else {
                None
            };
            if !self.read_only_flag {
                to_save = Some(st.config.clone());
            }
        }
        if let Some(cfg) = to_save {
            let _ = save_v3_config(&self.store, &cfg);
        }
        (self.notify_ui)();
    }

    pub fn persist_hotkey_clear(&self) {
        let mut to_save = None;
        if let Ok(mut st) = self.inner.lock() {
            st.config.fullscreen_hotkey_enabled = false;
            st.config.fullscreen_hotkey_chord.clear();
            st.fullscreen_hotkey_error = None;
            st.hotkey_registered_label = None;
            if !self.read_only_flag {
                to_save = Some(st.config.clone());
            }
        }
        if let Some(cfg) = to_save {
            let _ = save_v3_config(&self.store, &cfg);
        }
        (self.notify_ui)();
    }

    pub fn start_background_loop(self: &Arc<Self>) {
        let rt = Arc::clone(self);
        let handle = thread::Builder::new()
            .name("ps-v3-observe-loop".into())
            .spawn(move || {
                ps_hw::enable_background_thread_eco_qos();
                while !rt.stop_flag.load(Ordering::Relaxed) {
                    let ui_was_visible = rt.ui_visible.load(Ordering::Relaxed);
                    let (workload, phase) = rt
                        .inner
                        .lock()
                        .map(|st| (st.last_workload.observed_kind, st.last_decision.phase))
                        .unwrap_or((WorkloadKind::Desktop, ps_core::GovernorPhase::Idle));
                    let sleep_ms = compute_poll_interval_ms(ui_was_visible, workload, phase);
                    let mut waited = 0u64;
                    while waited < sleep_ms && !rt.stop_flag.load(Ordering::Relaxed) {
                        thread::sleep(Duration::from_millis(125));
                        waited += 125;
                        // Wake immediately when the user opens the tray/dashboard UI.
                        if !ui_was_visible && rt.ui_visible.load(Ordering::Relaxed) {
                            break;
                        }
                    }
                    if rt.stop_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    rt.poll_once(false);
                    rt.maybe_auto_check_updates();
                    rt.maybe_remind_update();
                }
            })
            .ok();

        if let Ok(mut slot) = self.worker.lock() {
            *slot = handle;
        }
    }

    /// Cleanly stop the background poll loop and join its thread (P0.2 shutdown hygiene).
    pub fn shutdown(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        let handle = self.worker.lock().ok().and_then(|mut g| g.take());
        if let Some(h) = handle {
            let _ = h.join();
        }
    }

    /// Clean exit path: stops the background worker thread and synchronously restores any owned
    /// clock locks / power limit changes back to the captured stock baseline before exiting.
    /// Idempotent across `quit_app()`, `WM_ENDSESSION`, console control handler, and `Drop`;
    /// reset whenever live writes resume.
    pub fn shutdown_restore(&self) {
        self.shutdown();
        if self.restored_on_shutdown.swap(true, Ordering::SeqCst) {
            return;
        }
        if !self.can_live_write {
            return;
        }
        let Some(ref adapter) = self.adapter_id else {
            return;
        };
        if let Ok(mut guard) = self.coordinator.lock() {
            if let Some(ref mut coord) = *guard {
                let _ = coord.force_shutdown_restore(adapter);
            }
        }
    }

    fn dispatch_live_rung_if_needed(&self) {
        if !self.can_live_write {
            return;
        }
        let Some(adapter) = self.adapter_id.clone() else {
            return;
        };

        let (target, now_ms, prev_rung, session_key, is_manual, is_thermal_clamp, is_game) = {
            let Ok(st) = self.inner.lock() else {
                return;
            };
            if st.config.dry_run || st.live_write_paused {
                return;
            }
            let wl = &st.last_workload;
            let decision = &st.last_decision;

            // For Competitive games in Auto mode:
            // - ALLOW unlocking to R5 (releasing any Desktop/Idle R0-R4 clock cap) or thermal clamping.
            // - BLOCK any non-thermal automatic downshift mid-match.
            // Once verified_rung == Some(5), the equality check below guarantees zero mid-match NVML writes.
            if wl.observed_kind == WorkloadKind::Game
                && wl.suggested_game_tier == Some(ResolvedGameTier::Competitive)
                && decision.control_mode != ControlMode::Manual
            {
                let is_unlock_to_r5 = decision.effective_rung == 5;
                let is_thermal_clamp = decision.is_clamped;
                let is_downshift = st
                    .verified_rung
                    .map_or(false, |prev| decision.effective_rung < prev);
                if (!is_unlock_to_r5 && !is_thermal_clamp) || (is_downshift && !is_thermal_clamp) {
                    return;
                }
            }

            if Some(decision.effective_rung) == st.verified_rung {
                return;
            }
            let Some(rung) = st.rungs.get(decision.effective_rung as usize).cloned() else {
                return;
            };
            (
                rung,
                st.last_obs.now_ms,
                st.verified_rung,
                wl.session_key.clone(),
                decision.control_mode == ControlMode::Manual,
                decision.is_clamped,
                wl.observed_kind == WorkloadKind::Game,
            )
        };

        // Never hold `inner` mutex across NVML I/O.
        self.restored_on_shutdown.store(false, Ordering::SeqCst);
        let req_gen = self.write_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let result = {
            let Ok(mut guard) = self.coordinator.lock() else {
                return;
            };
            let Some(ref mut coord) = *guard else {
                return;
            };
            coord.apply_rung(&adapter, &target, now_ms, req_gen)
        };

        {
            let Ok(mut st) = self.inner.lock() else {
                return;
            };
            match result {
                Ok(()) => {
                    st.verified_rung = Some(target.index);
                    if is_game && !is_manual && !is_thermal_clamp {
                        if let Some(from) = prev_rung {
                            if from != target.index {
                                st.governor.record_verified_live_auto_step(
                                    session_key.as_ref(),
                                    now_ms,
                                    from,
                                    target.index,
                                    false,
                                    false,
                                    false,
                                );
                            }
                        }
                    }
                }
                Err(e) => {
                    st.live_write_paused = true;
                    st.notice = Some(UiNotice {
                        text: format!("Live GPU control paused: {e}"),
                        warn: true,
                    });
                    st.notice_expires = None;
                }
            }
        }
        self.notify_shell_and_ui();
    }

    fn dispatch_live_async(self: &Arc<Self>) {
        if !self.can_live_write {
            return;
        }
        let rt = Arc::clone(self);
        thread::spawn(move || {
            rt.dispatch_live_rung_if_needed();
        });
    }

    fn restore_stock_async(self: &Arc<Self>, ok_message: &'static str) {
        if !self.can_live_write {
            return;
        }
        let rt = Arc::clone(self);
        thread::spawn(move || {
            let Some(adapter) = rt.adapter_id.clone() else {
                return;
            };
            let outcome = {
                let Ok(mut guard) = rt.coordinator.lock() else {
                    return;
                };
                let Some(ref mut coord) = *guard else {
                    return;
                };
                coord.restore_baseline(&adapter)
            };
            let notice = match outcome {
                RollbackStatus::Restored => UiNotice {
                    text: ok_message.into(),
                    warn: false,
                },
                other => recovery_notice_for(&other),
            };
            let warn = notice.warn;
            if let Ok(mut st) = rt.inner.lock() {
                st.notice = Some(notice);
                st.notice_expires = if warn {
                    None
                } else {
                    Some(Instant::now() + Duration::from_secs(8))
                };
            }
            (rt.notify_ui)();
        });
    }

    pub fn refresh_async(self: &Arc<Self>) {
        let rt = Arc::clone(self);
        thread::spawn(move || {
            // Manual refresh samples sensors without artificially advancing decision timers.
            rt.poll_once(true);
        });
    }

    fn maybe_auto_check_updates(self: &Arc<Self>) {
        if self.smoke {
            return;
        }
        let should_check = {
            let Ok(st) = self.inner.lock() else {
                return;
            };
            if !st.config.auto_check_updates {
                return;
            }
            if matches!(
                st.update.status.as_str(),
                "checking" | "downloading" | "verifying" | "installing"
            ) {
                return;
            }
            if self.monotonic_origin.elapsed() < UPDATE_STARTUP_DELAY {
                return;
            }
            match st.update.last_check_instant {
                None => true,
                Some(t) => t.elapsed() >= UPDATE_CHECK_INTERVAL,
            }
        };
        if should_check {
            self.check_for_updates_async(false);
        }
    }

    fn maybe_remind_update(&self) {
        if self.smoke {
            return;
        }
        let now = Instant::now();
        let toast = {
            let Ok(mut st) = self.inner.lock() else {
                return;
            };
            if st.update.status != "available" {
                return;
            }
            let eligible = should_show_update_reminder(
                st.update.latest_version.as_deref(),
                st.config.ignored_update_version.as_deref(),
                st.config.update_remind_hours,
                st.last_obs.foreground.is_fullscreen_candidate,
                st.config.island_behavior,
                st.update.last_remind_instant,
                now,
            );
            if !eligible {
                return;
            }
            let Some(ver) = st.update.latest_version.clone() else {
                return;
            };
            st.update.last_remind_instant = Some(now);
            let norm = normalize_version_tag(&ver);
            ToastPayload {
                kind: ToastKind::UpdateReminder,
                signal: WorkloadSignal::Active,
                text: format!("Update v{norm} ready · Click to open"),
                version: Some(norm),
                highlight_warn: false,
                duration_ms: UPDATE_TOAST_MS,
            }
        };
        self.send_toast(toast);
    }

    pub fn check_for_updates_async(self: &Arc<Self>, manual: bool) {
        if self.smoke {
            return;
        }
        let mut cfg_to_save: Option<V3Config> = None;
        {
            let Ok(mut st) = self.inner.lock() else {
                return;
            };
            if matches!(
                st.update.status.as_str(),
                "checking" | "downloading" | "verifying" | "installing"
            ) {
                return;
            }
            // Manual check explicitly clears any ignored version so users can re-evaluate.
            if manual && st.config.ignored_update_version.take().is_some() && !self.read_only_flag {
                cfg_to_save = Some(st.config.clone());
            }
            st.update.status = "checking".into();
            st.update.error = None;
            st.update.download_progress = None;
            st.update.last_check_instant = Some(Instant::now());
        }
        if let Some(cfg) = cfg_to_save {
            let _ = save_v3_config(&self.store, &cfg);
        }
        (self.notify_ui)();

        let rt = Arc::clone(self);
        thread::Builder::new()
            .name("ps-v3-update-check".into())
            .spawn(move || {
                let res = updater::check_latest_release(updater::APP_VERSION, &WinHttpTransport);
                let now_str = Local::now().format("%H:%M").to_string();
                {
                    let Ok(mut st) = rt.inner.lock() else {
                        return;
                    };
                    st.update.last_check_instant = Some(Instant::now());
                    match res {
                        Ok(UpdateCheckResult::Available(info)) => {
                            st.update.status = "available".into();
                            st.update.latest_version = Some(info.version.clone());
                            st.update.release_notes = if info.release_notes.is_empty() {
                                None
                            } else {
                                Some(info.release_notes.clone())
                            };
                            st.update.release_url = Some(info.release_url.clone());
                            st.update.available = Some(info);
                            st.update.error = None;
                            st.update.last_checked = Some(now_str);
                        }
                        Ok(UpdateCheckResult::UpToDate) => {
                            st.update.status = "upToDate".into();
                            st.update.available = None;
                            st.update.latest_version = None;
                            st.update.release_notes = None;
                            st.update.release_url = None;
                            st.update.error = None;
                            st.update.last_checked = Some(now_str);
                            if manual {
                                st.notice = Some(UiNotice {
                                    text: format!("You're up to date (v{}).", updater::APP_VERSION),
                                    warn: false,
                                });
                                st.notice_expires = Some(Instant::now() + Duration::from_secs(6));
                            }
                        }
                        Ok(UpdateCheckResult::NoReleasesYet) => {
                            st.update.status = "upToDate".into();
                            st.update.available = None;
                            st.update.latest_version = None;
                            st.update.release_notes = None;
                            st.update.release_url = None;
                            st.update.error = None;
                            st.update.last_checked = Some(now_str);
                            if manual {
                                st.notice = Some(UiNotice {
                                    text: "No published releases yet.".into(),
                                    warn: false,
                                });
                                st.notice_expires = Some(Instant::now() + Duration::from_secs(6));
                            }
                        }
                        Err(e) => {
                            if manual {
                                st.update.status = "error".into();
                                st.update.error = Some(e.to_string());
                            } else if st.update.available.is_some() {
                                st.update.status = "available".into();
                            } else {
                                st.update.status = "idle".into();
                            }
                        }
                    }
                }
                (rt.notify_ui)();
            })
            .ok();
    }

    pub fn install_update_async(
        self: &Arc<Self>,
        on_ready_to_quit: Arc<dyn Fn() + Send + Sync>,
    ) {
        if self.smoke {
            return;
        }
        let release = {
            let Ok(mut st) = self.inner.lock() else {
                return;
            };
            if matches!(
                st.update.status.as_str(),
                "downloading" | "verifying" | "installing"
            ) {
                return;
            }
            let Some(rel) = st.update.available.clone() else {
                return;
            };
            st.update.status = "downloading".into();
            st.update.download_progress = Some(0);
            st.update.error = None;
            rel
        };
        (self.notify_ui)();

        let rt = Arc::clone(self);
        thread::Builder::new()
            .name("ps-v3-update-install".into())
            .spawn(move || {
                let staging_root = rt.store.root().join("updates");
                let rt_prog = Arc::clone(&rt);
                let staged = updater::download_and_verify(
                    &release,
                    &staging_root,
                    &WinHttpTransport,
                    move |pct| {
                        if let Ok(mut st) = rt_prog.inner.lock() {
                            st.update.download_progress = Some(pct);
                        }
                        (rt_prog.notify_ui)();
                    },
                );
                let staged = match staged {
                    Ok(s) => s,
                    Err(e) => {
                        if let Ok(mut st) = rt.inner.lock() {
                            st.update.status = "error".into();
                            st.update.download_progress = None;
                            st.update.error = Some(e.to_string());
                        }
                        (rt.notify_ui)();
                        return;
                    }
                };

                if let Ok(mut st) = rt.inner.lock() {
                    st.update.status = "verifying".into();
                    st.update.download_progress = Some(100);
                }
                (rt.notify_ui)();

                let current_exe = match std::env::current_exe() {
                    Ok(p) => p,
                    Err(e) => {
                        if let Ok(mut st) = rt.inner.lock() {
                            st.update.status = "error".into();
                            st.update.download_progress = None;
                            st.update.error = Some(format!("Cannot locate current executable: {e}"));
                        }
                        (rt.notify_ui)();
                        return;
                    }
                };

                if let Ok(mut st) = rt.inner.lock() {
                    st.update.status = "installing".into();
                }
                (rt.notify_ui)();

                let rt_restore = Arc::clone(&rt);
                match updater::apply_staged_update(&staged, &current_exe, rt.elevated, move || {
                    rt_restore.shutdown_restore();
                }) {
                    Ok(()) => {
                        on_ready_to_quit();
                    }
                    Err(UpdateError::NeedsElevation(msg)) => {
                        if let Ok(mut st) = rt.inner.lock() {
                            st.update.status = "available".into();
                            st.update.download_progress = None;
                            st.update.error = Some(msg.clone());
                            st.notice = Some(UiNotice {
                                text: msg,
                                warn: true,
                            });
                            st.notice_expires = None;
                        }
                        (rt.notify_ui)();
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        if let Ok(mut st) = rt.inner.lock() {
                            st.update.status = "error".into();
                            st.update.download_progress = None;
                            st.update.error = Some(msg.clone());
                            st.notice = Some(UiNotice {
                                text: msg,
                                warn: true,
                            });
                            st.notice_expires = None;
                        }
                        (rt.notify_ui)();
                    }
                }
            })
            .ok();
    }

    fn now_ms(&self) -> u64 {
        self.monotonic_origin.elapsed().as_millis() as u64
    }

    /// Single read-only observation tick. Strictly zero hardware mutations.
    pub fn poll_once(&self, is_manual_refresh: bool) {
        let Ok(_guard) = self.poll_lock.try_lock() else {
            return;
        };

        // Inspect foreground FIRST so active gameplay skips heavy PDH / Toolhelp32 / NVML
        // compute-process scans completely.
        let fg: ForegroundContext = self.hw.inspect_foreground();
        let ui_visible = self.ui_visible.load(Ordering::Relaxed);

        let (
            target_uuid,
            sample_now_ms,
            in_focused_game,
            should_poll_nvml,
            carried_nvml,
        ) = {
            let st = self.inner.lock().unwrap();
            let now_ms = if is_manual_refresh {
                st.last_obs.now_ms
            } else {
                self.now_ms().max(st.last_obs.now_ms.saturating_add(1))
            };
            let uuid = if st.caps.uuid.is_empty() {
                None
            } else {
                Some(st.caps.uuid.clone())
            };
            let active_game_pid = st.last_workload.session_key.as_ref().map(|k| k.pid);
            let quiet_game = is_quiet_game_tick(
                is_manual_refresh,
                ui_visible,
                st.last_workload.observed_kind,
                active_game_pid,
                fg.pid,
                fg.is_own_or_shell,
                fg.is_minimized,
            );
            let is_comp = st.last_workload.suggested_game_tier
                == Some(ResolvedGameTier::Competitive);
            let poll_nvml = if quiet_game {
                should_poll_nvml_in_quiet_game(
                    is_comp,
                    st.verified_rung,
                    st.config.thermal_preset,
                    st.last_nvml_poll_ms,
                    now_ms,
                )
            } else {
                true
            };
            let carried = if !poll_nvml {
                Some((
                    st.last_obs.nvml_quality,
                    st.last_obs.gpu_temp_c,
                    st.last_obs.gpu_temp_quality,
                    st.last_obs.gpu_power_mw,
                    st.last_obs.gpu_power_limit_mw,
                    st.last_obs.gpu_clock_mhz,
                    st.last_obs.gpu_pstate,
                    st.last_obs.gpu_util_pct,
                    st.last_obs.gpu_mem_util_pct,
                    st.last_obs.gpu_uuid.clone(),
                ))
            } else {
                None
            };
            (uuid, now_ms, quiet_game, poll_nvml, carried)
        };

        let nvml = if should_poll_nvml {
            self.hw
                .sample_nvml_v3_with_options(target_uuid.as_deref(), !in_focused_game)
        } else {
            None
        };
        let cpu = self.hw.sample_cpu_v3();
        let pdh = if in_focused_game {
            None
        } else {
            self.hw.sample_pdh()
        };
        let bg_ai_procs = if self.smoke || in_focused_game {
            Vec::new()
        } else {
            self.hw.scan_background_ai_processes()
        };
        let idle_secs = self.hw.user_idle_secs();

        let fps = match fg.pid {
            Some(pid) if !fg.is_own_or_shell && !fg.is_minimized => {
                Some(self.hw.sample_fps_metrics(pid, fg.process_start_time_100ns))
            }
            _ => None,
        };

        let mut learned_cfg_to_save: Option<V3Config> = None;
        let mut gear_toast_to_send: Option<ToastPayload> = None;
        let should_sync_shell;
        {
            let mut st = self.inner.lock().unwrap();
            if should_poll_nvml {
                st.last_nvml_poll_ms = Some(sample_now_ms);
            }

            let active_display = fg
                .display_id
                .as_deref()
                .and_then(|id| st.displays.iter().find(|d| d.id == id).cloned())
                .or_else(|| {
                    st.displays
                        .iter()
                        .find(|d| d.primary)
                        .cloned()
                        .or_else(|| st.displays.first().cloned())
                });

            let (fg_3d, fg_compute, tot_3d, tot_compute, vdec, venc, pdh_q) = match &pdh {
                Some(map) => {
                    let pid = fg.pid.unwrap_or(0);
                    (
                        if pid > 0 { map.pid_3d_pct(pid) } else { None },
                        if pid > 0 { map.pid_compute_pct(pid) } else { None },
                        map.total_3d_pct(),
                        map.total_compute_pct(),
                        map.total_video_decode_pct(),
                        map.total_video_encode_pct(),
                        map.quality,
                    )
                }
                None => (None, None, None, None, None, None, SignalQuality::Unavailable),
            };

            let (fps_p50, fps_low, fps_cnt, fps_win, fps_q) = match &fps {
                Some(m) => (
                    m.median_fps,
                    m.low_p99_fps,
                    m.interval_count as u32,
                    m.window_ms,
                    m.quality,
                ),
                None => (None, None, 0, 0, FpsQuality::Unavailable),
            };

            let (
                nvml_q,
                temp_c,
                temp_q,
                power_mw,
                limit_mw,
                clock_mhz,
                pstate,
                gpu_util,
                gpu_mem_util,
                nvml_compute_procs,
                mut nvml_compute_vram,
                nvml_compute_pids,
                gpu_uuid,
            ) = match &nvml {
                Some(n) => (
                    n.nvml_quality,
                    n.temp_c,
                    n.temp_quality,
                    n.power_mw,
                    n.power_limit_mw,
                    n.clock_mhz,
                    n.pstate,
                    n.gpu_util_pct,
                    n.mem_util_pct,
                    n.compute_procs,
                    n.compute_vram_mb,
                    n.compute_pids.as_slice(),
                    n.uuid.clone(),
                ),
                None => match carried_nvml {
                    Some((q, t, tq, p, pl, clk, ps, u, mu, uuid)) => (
                        q,
                        t,
                        tq,
                        p,
                        pl,
                        clk,
                        ps,
                        u,
                        mu,
                        None,
                        None,
                        &[][..],
                        uuid,
                    ),
                    None => (
                        SignalQuality::Unavailable,
                        None,
                        SignalQuality::Unavailable,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        &[][..],
                        None,
                    ),
                },
            };

            // Supplement NVML compute VRAM from WDDM PDH when NVML reports 0 MB / NOT_AVAILABLE.
            if nvml_compute_procs.unwrap_or(0) > 0 && nvml_compute_vram.unwrap_or(0) == 0 {
                if let Some(ref map) = pdh {
                    let sum: u64 = nvml_compute_pids
                        .iter()
                        .filter_map(|&pid| map.pid_vram_mb(pid))
                        .sum();
                    if sum > 0 {
                        nvml_compute_vram = Some(sum);
                    }
                }
            }

            // Pick the most active background AI engine process using WDDM PDH metrics.
            let mut bg_ai_process: Option<String> = None;
            let mut bg_ai_vram_mb: Option<u64> = None;
            let mut bg_ai_compute_pct: Option<f64> = None;
            let mut bg_ai_3d_pct: Option<f64> = None;
            if let Some(ref map) = pdh {
                let mut best_score: (u8, i64, u64) = (0, -1, 0);
                for (pid, name) in &bg_ai_procs {
                    let c_pct = map.pid_compute_pct(*pid).unwrap_or(0.0);
                    let d3_pct = map.pid_3d_pct(*pid).unwrap_or(0.0);
                    let vram = map.pid_vram_mb(*pid).unwrap_or(0);
                    let active_tier = if c_pct >= 12.0 || d3_pct >= 15.0 {
                        2u8
                    } else if vram >= 512 {
                        1u8
                    } else {
                        0u8
                    };
                    let act_score = ((c_pct + d3_pct) * 100.0).round() as i64;
                    let score = (active_tier, act_score, vram);
                    if score > best_score && (active_tier > 0 || bg_ai_process.is_none()) {
                        best_score = score;
                        bg_ai_process = Some(name.clone());
                        bg_ai_vram_mb = (vram > 0).then_some(vram);
                        bg_ai_compute_pct = Some(c_pct);
                        bg_ai_3d_pct = Some(d3_pct);
                    }
                }
            } else if let Some((_, first_name)) = bg_ai_procs.first() {
                bg_ai_process = Some(first_name.clone());
            }

            let shared_gpu_busy = tot_3d.unwrap_or(0.0) >= 25.0 && tot_compute.unwrap_or(0.0) >= 25.0;

            let obs = Observation {
                now_ms: sample_now_ms,
                session_discontinuity: false,
                gpu_uuid,
                gpu_temp_c: temp_c,
                gpu_temp_quality: temp_q,
                gpu_power_mw: power_mw,
                gpu_power_limit_mw: limit_mw,
                gpu_clock_mhz: clock_mhz,
                gpu_pstate: pstate,
                gpu_util_pct: gpu_util,
                nvml_quality: nvml_q,
                cpu_total_pct: cpu.total_pct,
                cpu_top_core_pct: cpu.top_core_pct,
                user_idle_secs: idle_secs,
                fg_3d_pct: fg_3d,
                total_3d_pct: tot_3d,
                fg_compute_pct: fg_compute,
                total_compute_pct: tot_compute,
                video_decode_pct: vdec,
                video_encode_pct: venc,
                fg_vram_mb: fg.pid.and_then(|pid| pdh.as_ref().and_then(|m| m.pid_vram_mb(pid))),
                nvml_compute_procs,
                nvml_compute_vram_mb: nvml_compute_vram,
                gpu_mem_util_pct: gpu_mem_util,
                bg_ai_process,
                bg_ai_vram_mb,
                bg_ai_compute_pct,
                bg_ai_3d_pct,
                pdh_quality: pdh_q,
                fps_p50,
                fps_low_p99: fps_low,
                fps_interval_count: fps_cnt,
                fps_window_ms: fps_win,
                fps_quality: fps_q,
                fps_resize_gap: false,
                fps_frame_gen_or_cap_suspected: false,
                shared_gpu_busy,
                foreground: fg.clone(),
                active_display,
            };

            st.nvml_status = match nvml_q {
                SignalQuality::Fresh => {
                    if self.can_live_write {
                        "Live (read/write)".into()
                    } else {
                        "Read-only".into()
                    }
                }
                SignalQuality::Warming => "Warming".into(),
                SignalQuality::Stale => "Stale".into(),
                SignalQuality::Denied => "Denied".into(),
                SignalQuality::Lost => "Lost".into(),
                SignalQuality::Unavailable => "Unavailable".into(),
            };
            if let Some(ref map) = pdh {
                st.pdh_status = match map.quality {
                    SignalQuality::Fresh => "Available".into(),
                    SignalQuality::Warming => "Warming".into(),
                    SignalQuality::Stale => "Stale".into(),
                    SignalQuality::Denied => "Denied".into(),
                    SignalQuality::Lost => "Lost".into(),
                    SignalQuality::Unavailable => map
                        .degraded_reason
                        .clone()
                        .unwrap_or_else(|| "Unavailable".into()),
                };
            } else if in_focused_game {
                st.pdh_status = "Paused (gaming)".into();
            }
            if self.hw.etw_active() {
                st.etw_status = match fps_q {
                    FpsQuality::Qualified => "Qualified".into(),
                    FpsQuality::Warming => "Warming".into(),
                    FpsQuality::Stale => "Stale".into(),
                    FpsQuality::Denied => "Denied".into(),
                    FpsQuality::Lost => "Lost".into(),
                    FpsQuality::Unavailable => "Available".into(),
                };
            }

            // On exiting fullscreen, surface any suppressed preview explanation once.
            let was_fs = st.last_fullscreen_state;
            let now_fs = obs.foreground.is_fullscreen_candidate;
            st.last_fullscreen_state = now_fs;
            if was_fs && !now_fs {
                if let Some(skip_reason) = st.preview_skip_reason.take() {
                    st.notice = Some(UiNotice {
                        text: skip_reason,
                        warn: false,
                    });
                    st.notice_expires = Some(Instant::now() + Duration::from_secs(12));
                }
            }

            // Qualify borderless DWM games for same-screen click-through preview pill;
            // keep exclusive fullscreen (`QUNS_RUNNING_D3D_FULL_SCREEN`) hidden / 2nd display.
            st.borderless_qualified = now_fs && !obs.foreground.is_exclusive_fullscreen;

            let st: &mut RuntimeState = &mut *st;
            let verified_rung = st.verified_rung;
            let wl = st.classifier.step(&obs, &st.config.game_tiers);
            let decision = st.governor.evaluate(
                &obs,
                &wl,
                &st.config,
                &st.rungs,
                &mut st.thermal,
                verified_rung,
            );

            // Persist newly learned gear when calibration settles (live, non-readonly only).
            if let Some((ref exe, rung)) = decision.learned_rung_update {
                if !self.read_only_flag
                    && !st.config.dry_run
                    && st.config.learned_game_rungs.get(exe).copied() != Some(rung)
                {
                    st.config.learned_game_rungs.insert(exe.clone(), rung);
                    learned_cfg_to_save = Some(st.config.clone());
                }
            }

            st.diagnostics.record(&obs, &wl, &decision);

            // Track up to 4 meaningful decision changes (no spam on identical samples).
            let key = (
                wl.observed_kind,
                decision.effective_rung,
                decision.is_clamped,
            );
            if st.last_logged_key != Some(key) {
                st.last_logged_key = Some(key);
                let row = DecisionLogEntry {
                    timestamp_ms: obs.now_ms,
                    time: Local::now().format("%H:%M:%S").to_string(),
                    rung: format!("R{}", decision.effective_rung),
                    simulated: decision.is_dry_run,
                    reason: decision.reason.clone(),
                };
                st.recent_decisions.push_front(row);
                st.recent_decisions.truncate(MAX_RECENT_DECISIONS);
            }

            // Emit unobtrusive gear-shift island toast when active rung changes (skip initial tick).
            if let Some((prev_kind, prev_rung, prev_clamped)) = st.prev_toast_state {
                let changed = decision.effective_rung != prev_rung
                    || (decision.is_clamped && !prev_clamped);
                if changed
                    && !is_manual_refresh
                    && st.config.gear_shift_toast
                    && st.config.island_behavior != IslandBehavior::Off
                {
                    let text = format_gear_shift_toast(prev_kind, prev_rung, &wl, &decision, &obs);
                    let signal = if decision.is_clamped {
                        WorkloadSignal::Attention
                    } else {
                        wl.signal
                    };
                    gear_toast_to_send = Some(ToastPayload {
                        kind: ToastKind::GearShift,
                        signal,
                        text,
                        version: None,
                        highlight_warn: decision.is_clamped,
                        duration_ms: GEAR_SHIFT_TOAST_MS,
                    });
                }
            }
            st.prev_toast_state = Some((
                wl.observed_kind,
                decision.effective_rung,
                decision.is_clamped,
            ));

            let new_summary = build_island_summary(&wl, &decision, &obs);
            let summary_changed = *st.last_summary != new_summary;
            if summary_changed {
                st.last_summary = Arc::new(new_summary);
                st.last_summary_seq = st.last_summary_seq.wrapping_add(1);
            }
            let shell_key: ShellSyncKey = (
                st.last_summary.signal,
                decision.effective_rung,
                wl.label.clone(),
                now_fs,
                st.borderless_qualified,
                decision.is_clamped,
                decision.is_dry_run,
            );
            let shell_key_changed = st.last_shell_key.as_ref() != Some(&shell_key);
            if shell_key_changed {
                st.last_shell_key = Some(shell_key);
            }
            should_sync_shell = if in_focused_game {
                summary_changed || shell_key_changed
            } else {
                true
            };
            st.last_obs = obs;
            st.last_workload = wl;
            st.last_decision = decision;

            if is_manual_refresh {
                st.notice = Some(UiNotice {
                    text: if self.can_live_write && !st.config.dry_run {
                        "Readings refreshed.".into()
                    } else {
                        "Readings refreshed (observe-only).".into()
                    },
                    warn: false,
                });
                st.notice_expires = Some(Instant::now() + Duration::from_secs(5));
            }
        }

        if let Some(cfg) = learned_cfg_to_save {
            let _ = save_v3_config(&self.store, &cfg);
        }

        if let Some(toast) = gear_toast_to_send {
            self.send_toast(toast);
        }

        if !is_manual_refresh {
            self.dispatch_live_rung_if_needed();
        }

        if should_sync_shell {
            self.sync_shell();
        }
        (self.notify_ui)();
    }

    /// Universal tray tooltip & muted Arke signal hex (zero RTX 5090 hardcodes).
    pub fn tray_summary(&self) -> (&'static str, String) {
        let st = self.inner.lock().unwrap();
        let color = match st.last_workload.signal {
            WorkloadSignal::Idle => "91AC96",
            WorkloadSignal::Active => "A6BFD2",
            WorkloadSignal::Compute => "AAA9C9",
            WorkloadSignal::Attention => "D3AC73",
        };
        let gpu_label = if st.caps.name.is_empty() || st.caps.name == "Unknown GPU" {
            "GPU"
        } else {
            &st.caps.name
        };
        let temp = st
            .last_obs
            .gpu_temp_c
            .map(|t| format!("{t:.0}°C"))
            .unwrap_or_else(|| "—".into());
        let pwr = st
            .last_obs
            .gpu_power_mw
            .map(|mw| format!("{:.0} W", mw as f64 / 1000.0))
            .unwrap_or_else(|| "—".into());
        let prefix = if self.can_live_write && !st.config.dry_run {
            "Live"
        } else if self.can_live_write && st.config.dry_run {
            "Dry run"
        } else if !self.elevated {
            "Read-only"
        } else {
            "Observe only"
        };
        let tip = format!(
            "{prefix} · {} · R{}\n{gpu_label}  {temp}  {pwr}",
            st.last_workload.label, st.last_decision.effective_rung
        );
        (color, tip)
    }

    pub fn snapshot(&self, surface: &str, requested_page: Option<String>) -> V3UiSnapshot {
        let mut st = self.inner.lock().unwrap();
        if let Some(exp) = st.notice_expires {
            if Instant::now() >= exp && !st.busy {
                st.notice = None;
                st.notice_expires = None;
            }
        }

        let resolved_theme = match st.config.theme {
            ThemeMode::Dark => "dark",
            ThemeMode::Light => "light",
            ThemeMode::System => {
                if st.system_dark {
                    "dark"
                } else {
                    "light"
                }
            }
        };

        let mode_group = match st.last_workload.observed_kind {
            WorkloadKind::Game => Some("game".to_string()),
            WorkloadKind::LocalAi => Some("localAi".to_string()),
            _ => None,
        };
        let active_mode = match st.last_workload.observed_kind {
            WorkloadKind::Game => st.last_workload.suggested_game_tier.map(|t| {
                match t {
                    ResolvedGameTier::Competitive => "competitive",
                    ResolvedGameTier::Smooth => "smooth",
                    ResolvedGameTier::Heavy => "heavy",
                }
                .to_string()
            }),
            WorkloadKind::LocalAi => Some(
                match st.config.ai_mode {
                    AiMode::Efficiency => "efficiency",
                    AiMode::Max => "max",
                    AiMode::Whisper => "whisper",
                }
                .to_string(),
            ),
            _ => None,
        };

        let display_label = st.last_obs.active_display.as_ref().map(|d| {
            if let Some(hz) = d.refresh_hz() {
                format!("{} · {:.0} Hz", d.name, hz)
            } else {
                d.name.clone()
            }
        });

        let signal = if st.last_decision.is_clamped {
            WorkloadSignal::Attention
        } else {
            st.last_workload.signal
        };

        let third_metric_kind = if st.last_workload.observed_kind == WorkloadKind::Game {
            "fps"
        } else {
            "gpuLoad"
        };

        let stale = st.last_obs.nvml_quality != SignalQuality::Fresh
            && st.last_obs.nvml_quality != SignalQuality::Warming;

        let rungs_ui: Vec<UiRungItem> = st
            .rungs
            .iter()
            .map(|r| UiRungItem {
                index: r.index,
                code: r.code.clone(),
                label: r.label.clone(),
                detail: r.detail.clone(),
                available: r.available,
            })
            .collect();

        let recent_decisions: Vec<UiDecisionRow> = st
            .recent_decisions
            .iter()
            .take(MAX_RECENT_DECISIONS)
            .map(|d| UiDecisionRow {
                time: d.time.clone(),
                rung: d.rung.clone(),
                simulated: d.simulated,
                reason: d.reason.clone(),
            })
            .collect();

        let displays_ui: Vec<UiDisplayRow> = st
            .displays
            .iter()
            .map(|d| {
                let (suggested, _tentative) = suggest_tier_from_refresh(d.refresh_hz());
                let default_tier = match suggested {
                    Some(ResolvedGameTier::Competitive) => "competitive",
                    Some(ResolvedGameTier::Heavy) => "heavy",
                    _ => "smooth",
                };
                UiDisplayRow {
                    id: d.id.clone(),
                    name: d.name.clone(),
                    primary: d.primary,
                    width: d.width,
                    height: d.height,
                    refresh_hz: d.refresh_hz(),
                    default_tier: default_tier.to_string(),
                }
            })
            .collect();

        let mut game_rules: Vec<UiGameRuleRow> = st
            .config
            .game_tiers
            .iter()
            .map(|(exe, tier)| UiGameRuleRow {
                id: format!("rule-{exe}"),
                exe: exe.clone(),
                tier: *tier,
                hint: if st.last_decision.cpu_bottleneck_uncertain
                    && st
                        .last_obs
                        .foreground
                        .exe
                        .as_deref()
                        .map(|f| f.eq_ignore_ascii_case(exe))
                        .unwrap_or(false)
                {
                    Some("Uncertain headroom · try Smooth".into())
                } else {
                    None
                },
                learned_rung: st.config.lookup_learned_rung(exe),
            })
            .collect();

        // Include games with learned gears even when no manual tier override is set.
        for (exe, &rung) in &st.config.learned_game_rungs {
            if (2..=5).contains(&rung) && !game_rules.iter().any(|r| r.exe.eq_ignore_ascii_case(exe)) {
                game_rules.push(UiGameRuleRow {
                    id: format!("learned-{exe}"),
                    exe: exe.clone(),
                    tier: GameTier::Auto,
                    hint: None,
                    learned_rung: Some(rung),
                });
            }
        }

        // Include active foreground game inline so the user can tag it directly from Rules.
        if st.last_workload.observed_kind == WorkloadKind::Game {
            if let Some(fg_exe) = st.last_obs.foreground.exe.clone() {
                if !game_rules
                    .iter()
                    .any(|r| r.exe.eq_ignore_ascii_case(&fg_exe))
                {
                    let learned = st.config.lookup_learned_rung(&fg_exe);
                    game_rules.insert(
                        0,
                        UiGameRuleRow {
                            id: format!("fg-{fg_exe}"),
                            exe: fg_exe,
                            tier: GameTier::Auto,
                            hint: if st.last_decision.cpu_bottleneck_uncertain {
                                Some("CPU bound · try Smooth".into())
                            } else {
                                None
                            },
                            learned_rung: learned,
                        },
                    );
                }
            }
        }

        let gpu_status = if st.caps.uuid.is_empty() {
            "Unavailable".to_string()
        } else {
            "Detected".to_string()
        };

        let hotkey_status = if st.fullscreen_hotkey_error.is_some() {
            "Conflict".to_string()
        } else if let Some(ref lbl) = st.hotkey_registered_label {
            lbl.clone()
        } else {
            "Off".to_string()
        };

        let notice = st.notice.clone().or_else(|| {
            st.journal_status_note.as_ref().map(|t| UiNotice {
                text: t.clone(),
                warn: false,
            })
        });

        let is_dry_run = self.dry_run_locked || st.config.dry_run;
        let mode = if self.can_live_write && !is_dry_run {
            "live"
        } else if self.can_live_write && is_dry_run {
            "dryRun"
        } else {
            "observeOnly"
        };

        V3UiSnapshot {
            schema_version: V3_SCHEMA_VERSION,
            mode: mode.to_string(),
            surface: surface.to_string(),
            resolved_theme: resolved_theme.to_string(),
            busy: st.busy,
            workload: UiWorkload {
                kind: st.last_workload.observed_kind,
                label: st.last_workload.label.clone(),
                signal,
                mode_group,
                active_mode,
                foreground_app: st.last_obs.foreground.exe.clone(),
                display_label,
            },
            rung: UiRungState {
                control_mode: st.last_decision.control_mode,
                active_rung: st.last_decision.effective_rung,
                proposed_rung: st.last_decision.proposed_rung,
                ceiling_rung: st.last_decision.ceiling_rung,
                is_dry_run,
                is_clamped: st.last_decision.is_clamped,
                is_stabilized: st.last_decision.is_stabilized,
                phase: st.last_decision.phase,
                phase_label: st.last_decision.phase_label.clone(),
                target_fps: st.last_decision.target_fps,
                reason: st.last_decision.reason.clone(),
                dry_run_line: st.last_decision.dry_run_line.clone(),
                rungs: rungs_ui,
            },
            telemetry: UiTelemetry {
                temp_c: st.last_obs.gpu_temp_c,
                power_w: st.last_obs.gpu_power_mw.map(|mw| mw as f64 / 1000.0),
                fps: st.last_obs.fps_p50,
                fps_low_p99: st.last_obs.fps_low_p99,
                fps_quality: st.last_obs.fps_quality,
                gpu_util_pct: st.last_obs.gpu_util_pct,
                cpu_total_pct: st.last_obs.cpu_total_pct,
                third_metric_kind: third_metric_kind.to_string(),
                stale,
            },
            recent_decisions,
            displays: displays_ui,
            game_rules,
            capabilities: UiCapabilities {
                gpu_name: st.caps.name.clone(),
                gpu_status,
                nvml_status: st.nvml_status.clone(),
                etw_status: st.etw_status.clone(),
                pdh_status: st.pdh_status.clone(),
                cpu_epp_status: "Observe only".to_string(),
                admin_status: if self.elevated { "Yes" } else { "No" }.to_string(),
                hotkey_status,
                same_screen_preview_status: SAME_SCREEN_PREVIEW_STATUS.to_string(),
                thermal_target_c: st.caps.thermal_target_c,
                thermal_slowdown_c: st.caps.thermal_slowdown_c,
            },
            settings: UiSettings {
                island_behavior: st.config.island_behavior,
                island_placement: st.config.island_placement,
                auto_hide_fullscreen: true,
                living_presence: st.config.living_presence,
                gear_shift_toast: st.config.gear_shift_toast,
                fullscreen_hotkey_enabled: st.config.fullscreen_hotkey_enabled,
                fullscreen_hotkey_chord: st.config.fullscreen_hotkey_chord.clone(),
                fullscreen_hotkey_error: st.fullscreen_hotkey_error.clone(),
                theme: st.config.theme,
                accent: st.config.accent,
                glass: st.config.glass,
                thermal_preset: st.config.thermal_preset,
                dry_run: is_dry_run,
                dry_run_locked_reason: self.dry_run_locked_reason.clone(),
                ai_mode: st.config.ai_mode,
                idle_delay_secs: st.config.idle_delay_secs,
                p8_safe_idle: st.config.p8_safe_idle,
                nvenc_stream_bonus: st.config.nvenc_stream_bonus,
                io_stability_pack: st.config.io_stability_pack,
                wireless_receiver: st.config.wireless_receiver.clone(),
                update_remind_hours: st.config.update_remind_hours,
            },
            about: UiAbout {
                version: updater::APP_VERSION.to_string(),
                build_sha: updater::BUILD_SHA.to_string(),
                repo: updater::GITHUB_REPO.to_string(),
                repo_url: updater::GITHUB_REPO_URL.to_string(),
                update_status: st.update.status.clone(),
                latest_version: st.update.latest_version.clone(),
                release_notes: st.update.release_notes.clone(),
                release_url: st.update.release_url.clone(),
                download_progress: st.update.download_progress,
                error: st.update.error.clone(),
                last_checked: st.update.last_checked.clone(),
                auto_check_updates: st.config.auto_check_updates,
                ignored_version: st.config.ignored_update_version.clone(),
            },
            notice,
            requested_page,
        }
    }

    /// Process pure runtime state commands (window/hotkey actions are handled by `AppUi` first).
    /// Returns `(theme_or_glass_changed, island_changed)`.
    pub fn handle_command(self: &Arc<Self>, cmd: V3UiCommand) -> (bool, bool) {
        let mut theme_changed = false;
        let mut island_changed = false;
        let mut to_save: Option<V3Config> = None;
        let mut trigger_live = false;
        let mut trigger_restore: Option<&'static str> = None;

        {
            let mut st_guard = self.inner.lock().unwrap();
            let st: &mut RuntimeState = &mut *st_guard;
            match cmd {
                V3UiCommand::SetControlMode { mode } => {
                    st.governor.set_control_mode(mode);
                    let vr = st.verified_rung;
                    let decision = st.governor.evaluate(
                        &st.last_obs,
                        &st.last_workload,
                        &st.config,
                        &st.rungs,
                        &mut st.thermal,
                        vr,
                    );
                    st.last_summary = Arc::new(build_island_summary(&st.last_workload, &decision, &st.last_obs));
                    st.last_summary_seq = st.last_summary_seq.wrapping_add(1);
                    st.last_decision = decision;
                    island_changed = true;
                    trigger_live = self.can_live_write && !st.config.dry_run;
                }
                V3UiCommand::SelectRung { rung } => {
                    st.governor.select_manual_rung(rung.min(5));
                    let vr = st.verified_rung;
                    let decision = st.governor.evaluate(
                        &st.last_obs,
                        &st.last_workload,
                        &st.config,
                        &st.rungs,
                        &mut st.thermal,
                        vr,
                    );
                    let row = DecisionLogEntry {
                        timestamp_ms: st.last_obs.now_ms,
                        time: Local::now().format("%H:%M:%S").to_string(),
                        rung: format!("R{}", decision.effective_rung),
                        simulated: decision.is_dry_run,
                        reason: decision.reason.clone(),
                    };
                    st.recent_decisions.push_front(row);
                    st.recent_decisions.truncate(MAX_RECENT_DECISIONS);
                    st.last_summary = Arc::new(build_island_summary(&st.last_workload, &decision, &st.last_obs));
                    st.last_summary_seq = st.last_summary_seq.wrapping_add(1);
                    st.last_decision = decision;
                    island_changed = true;
                    trigger_live = self.can_live_write && !st.config.dry_run;
                }
                V3UiCommand::SetGameMode { mode } => {
                    let tier = match mode.as_str() {
                        "competitive" => GameTier::Competitive,
                        "heavy" => GameTier::Heavy,
                        _ => GameTier::Smooth,
                    };
                    if let Some(fg_exe) = st.last_obs.foreground.exe.clone() {
                        st.config.game_tiers.insert(fg_exe.to_ascii_lowercase(), tier);
                        if !self.read_only_flag {
                            to_save = Some(st.config.clone());
                        }
                    }
                    let vr = st.verified_rung;
                    let wl = st.classifier.step(&st.last_obs, &st.config.game_tiers);
                    let decision = st.governor.evaluate(
                        &st.last_obs,
                        &wl,
                        &st.config,
                        &st.rungs,
                        &mut st.thermal,
                        vr,
                    );
                    st.last_workload = wl;
                    st.last_summary = Arc::new(build_island_summary(&st.last_workload, &decision, &st.last_obs));
                    st.last_summary_seq = st.last_summary_seq.wrapping_add(1);
                    st.last_decision = decision;
                    island_changed = true;
                    trigger_live = self.can_live_write && !st.config.dry_run;
                }
                V3UiCommand::SetAiMode { mode } => {
                    st.config.ai_mode = mode;
                    if !self.read_only_flag {
                        to_save = Some(st.config.clone());
                    }
                    let vr = st.verified_rung;
                    let decision = st.governor.evaluate(
                        &st.last_obs,
                        &st.last_workload,
                        &st.config,
                        &st.rungs,
                        &mut st.thermal,
                        vr,
                    );
                    st.last_decision = decision;
                    trigger_live = self.can_live_write && !st.config.dry_run;
                }
                V3UiCommand::SetGameRuleTier { exe, tier } => {
                    let key = exe.trim().to_ascii_lowercase();
                    if !key.is_empty() {
                        if tier == GameTier::Auto {
                            st.config.game_tiers.remove(&key);
                        } else {
                            st.config.game_tiers.insert(key, tier);
                        }
                        if !self.read_only_flag {
                            to_save = Some(st.config.clone());
                        }
                    }
                }
                V3UiCommand::ResetLearnedRung { exe } => {
                    let key = exe.trim().to_ascii_lowercase();
                    if !key.is_empty() && st.config.learned_game_rungs.remove(&key).is_some() {
                        st.notice = Some(UiNotice {
                            text: format!("Reset learned gear for {key}."),
                            warn: false,
                        });
                        st.notice_expires = Some(Instant::now() + Duration::from_secs(6));
                        if !self.read_only_flag {
                            to_save = Some(st.config.clone());
                        }
                    }
                }
                V3UiCommand::SetIdleDelay { seconds } => {
                    if matches!(seconds, 0 | 60 | 120 | 300) {
                        st.config.idle_delay_secs = seconds;
                        st.classifier.set_idle_delay_secs(seconds);
                        if !self.read_only_flag {
                            to_save = Some(st.config.clone());
                        }
                    }
                }
                V3UiCommand::SetIslandBehavior { behavior } => {
                    st.config.island_behavior = behavior;
                    if !self.read_only_flag {
                        to_save = Some(st.config.clone());
                    }
                    island_changed = true;
                }
                V3UiCommand::SetIslandPlacement { placement } => {
                    st.config.island_placement = placement;
                    if !self.read_only_flag {
                        to_save = Some(st.config.clone());
                    }
                    island_changed = true;
                }
                V3UiCommand::SetLivingPresence { enabled } => {
                    st.config.living_presence = enabled;
                    if !self.read_only_flag {
                        to_save = Some(st.config.clone());
                    }
                    island_changed = true;
                }
                V3UiCommand::SetGearShiftToast { enabled } => {
                    st.config.gear_shift_toast = enabled;
                    if !self.read_only_flag {
                        to_save = Some(st.config.clone());
                    }
                }
                V3UiCommand::IgnoreUpdate { version } => {
                    let norm = normalize_version_tag(&version);
                    if !norm.is_empty() {
                        st.config.ignored_update_version = Some(norm.clone());
                        st.notice = Some(UiNotice {
                            text: format!("Ignored update v{norm} until a newer release."),
                            warn: false,
                        });
                        st.notice_expires = Some(Instant::now() + Duration::from_secs(6));
                        if !self.read_only_flag {
                            to_save = Some(st.config.clone());
                        }
                    }
                }
                V3UiCommand::SetUpdateRemindHours { hours } => {
                    if matches!(hours, 0 | 2 | 4 | 12 | 24) {
                        st.config.update_remind_hours = hours;
                        if hours > 0 {
                            st.update.last_remind_instant = None;
                        }
                        if !self.read_only_flag {
                            to_save = Some(st.config.clone());
                        }
                    }
                }
                V3UiCommand::SetTheme { theme } => {
                    st.config.theme = theme;
                    theme_changed = true;
                    if !self.read_only_flag {
                        to_save = Some(st.config.clone());
                    }
                }
                V3UiCommand::SetAccent { accent } => {
                    st.config.accent = accent;
                    if !self.read_only_flag {
                        to_save = Some(st.config.clone());
                    }
                }
                V3UiCommand::SetGlass { glass } => {
                    st.config.glass = glass;
                    theme_changed = true;
                    if !self.read_only_flag {
                        to_save = Some(st.config.clone());
                    }
                }
                V3UiCommand::SetThermalPreset { preset } => {
                    st.config.thermal_preset = preset;
                    st.thermal.set_preset(preset);
                    let vr = st.verified_rung;
                    let decision = st.governor.evaluate(
                        &st.last_obs,
                        &st.last_workload,
                        &st.config,
                        &st.rungs,
                        &mut st.thermal,
                        vr,
                    );
                    st.last_summary = Arc::new(build_island_summary(&st.last_workload, &decision, &st.last_obs));
                    st.last_summary_seq = st.last_summary_seq.wrapping_add(1);
                    st.last_decision = decision;
                    island_changed = true;
                    trigger_live = self.can_live_write && !st.config.dry_run;
                    if !self.read_only_flag {
                        to_save = Some(st.config.clone());
                    }
                }
                V3UiCommand::SetDryRun { enabled } => {
                    if self.dry_run_locked || !self.can_live_write {
                        st.config.dry_run = true;
                    } else if enabled {
                        st.config.dry_run = true;
                        st.verified_rung = None;
                        st.live_write_paused = false;
                        let decision = st.governor.evaluate(
                            &st.last_obs,
                            &st.last_workload,
                            &st.config,
                            &st.rungs,
                            &mut st.thermal,
                            None,
                        );
                        st.last_summary = Arc::new(build_island_summary(
                            &st.last_workload,
                            &decision,
                            &st.last_obs,
                        ));
                        st.last_summary_seq = st.last_summary_seq.wrapping_add(1);
                        st.last_decision = decision;
                        st.notice = Some(UiNotice {
                            text: "Dry run enabled · restoring GPU to stock baseline…".into(),
                            warn: false,
                        });
                        st.notice_expires = Some(Instant::now() + Duration::from_secs(6));
                        island_changed = true;
                        trigger_restore =
                            Some("Dry run enabled · GPU restored to stock baseline.");
                        if !self.read_only_flag {
                            to_save = Some(st.config.clone());
                        }
                    } else {
                        self.restored_on_shutdown.store(false, Ordering::SeqCst);
                        st.config.dry_run = false;
                        st.verified_rung = None;
                        st.live_write_paused = false;
                        let decision = st.governor.evaluate(
                            &st.last_obs,
                            &st.last_workload,
                            &st.config,
                            &st.rungs,
                            &mut st.thermal,
                            None,
                        );
                        st.last_summary = Arc::new(build_island_summary(
                            &st.last_workload,
                            &decision,
                            &st.last_obs,
                        ));
                        st.last_summary_seq = st.last_summary_seq.wrapping_add(1);
                        st.last_decision = decision;
                        st.notice = Some(UiNotice {
                            text: "Live GPU control enabled.".into(),
                            warn: false,
                        });
                        st.notice_expires = Some(Instant::now() + Duration::from_secs(6));
                        island_changed = true;
                        trigger_live = true;
                        if !self.read_only_flag {
                            to_save = Some(st.config.clone());
                        }
                    }
                }
                V3UiCommand::RestoreStock => {
                    if self.can_live_write {
                        st.config.dry_run = true;
                        st.verified_rung = None;
                        st.live_write_paused = false;
                        let decision = st.governor.evaluate(
                            &st.last_obs,
                            &st.last_workload,
                            &st.config,
                            &st.rungs,
                            &mut st.thermal,
                            None,
                        );
                        st.last_summary = Arc::new(build_island_summary(
                            &st.last_workload,
                            &decision,
                            &st.last_obs,
                        ));
                        st.last_summary_seq = st.last_summary_seq.wrapping_add(1);
                        st.last_decision = decision;
                        st.notice = Some(UiNotice {
                            text: "Restoring GPU to stock baseline…".into(),
                            warn: false,
                        });
                        st.notice_expires = Some(Instant::now() + Duration::from_secs(6));
                        island_changed = true;
                        trigger_restore = Some("GPU restored to stock baseline.");
                        if !self.read_only_flag {
                            to_save = Some(st.config.clone());
                        }
                    } else {
                        st.notice = Some(UiNotice {
                            text: REASON_NEEDS_ADMIN.into(),
                            warn: true,
                        });
                        st.notice_expires = Some(Instant::now() + Duration::from_secs(8));
                    }
                }
                V3UiCommand::SetAdvancedOption { key, value } => {
                    match key.as_str() {
                        "p8SafeIdle" => {
                            if let Some(b) = value.as_bool() {
                                st.config.p8_safe_idle = b;
                            }
                        }
                        "nvencStreamBonus" => {
                            if let Some(b) = value.as_bool() {
                                st.config.nvenc_stream_bonus = b;
                            }
                        }
                        "ioStabilityPack" => {
                            if let Some(b) = value.as_bool() {
                                st.config.io_stability_pack = b;
                            }
                        }
                        "wirelessReceiver" => {
                            if let Some(s) = value.as_str() {
                                st.config.wireless_receiver = s.chars().take(64).collect();
                            }
                        }
                        _ => {}
                    }
                    if !self.read_only_flag {
                        to_save = Some(st.config.clone());
                    }
                }
                V3UiCommand::CheckForUpdates => {
                    drop(st_guard);
                    self.check_for_updates_async(true);
                    return (false, false);
                }
                V3UiCommand::SetAutoCheckUpdates { enabled } => {
                    st.config.auto_check_updates = enabled;
                    if !self.read_only_flag {
                        to_save = Some(st.config.clone());
                    }
                }
                V3UiCommand::Refresh => {
                    drop(st_guard);
                    self.refresh_async();
                    return (false, false);
                }
                // Handled directly by AppUi
                V3UiCommand::Ready { .. }
                | V3UiCommand::RelaunchElevated
                | V3UiCommand::InstallUpdate
                | V3UiCommand::OpenExternalUrl { .. }
                | V3UiCommand::ReportIssueWithLogs
                | V3UiCommand::ExportDiagnostics
                | V3UiCommand::SetFullscreenHotkey { .. }
                | V3UiCommand::ClearFullscreenHotkey
                | V3UiCommand::OpenDashboard { .. }
                | V3UiCommand::DismissPopover
                | V3UiCommand::DragWindow
                | V3UiCommand::ResizeWindow { .. }
                | V3UiCommand::WindowAction { .. }
                | V3UiCommand::QuitApp => {}
            }
        }

        if let Some(cfg) = to_save {
            let _ = save_v3_config(&self.store, &cfg);
        }

        if let Some(ok_msg) = trigger_restore {
            self.restore_stock_async(ok_msg);
        } else if trigger_live {
            self.dispatch_live_async();
        }

        self.notify_shell_and_ui();
        (theme_changed, island_changed)
    }

    pub fn build_diagnostics_bundle(&self) -> DiagnosticBundle {
        let st = self.inner.lock().unwrap();
        let admin_status = if self.elevated { "Yes" } else { "No" };
        st.diagnostics.build_bundle(
            &st.caps,
            &st.displays,
            &st.config,
            admin_status,
            &st.nvml_status,
            &st.etw_status,
            &st.pdh_status,
        )
    }

    pub fn diagnostics_dir(&self) -> std::path::PathBuf {
        diagnostics::diagnostics_dir(&self.store)
    }

    pub fn resolved_glass(&self) -> GlassMaterial {
        self.inner
            .lock()
            .map(|st| st.config.glass)
            .unwrap_or(GlassMaterial::Acrylic)
    }

    #[allow(dead_code)]
    pub fn resolved_accent(&self) -> AccentColor {
        self.inner
            .lock()
            .map(|st| st.config.accent)
            .unwrap_or(AccentColor::ArkeCopper)
    }
}

impl Drop for AppRuntime {
    fn drop(&mut self) {
        self.shutdown_restore();
    }
}

/// Decide whether a poll tick runs in quiet game mode (skipping PDH, Toolhelp32,
/// and NVML compute-process scans completely).
pub(crate) fn is_quiet_game_tick(
    is_manual_refresh: bool,
    ui_visible: bool,
    prev_workload: WorkloadKind,
    active_game_pid: Option<u32>,
    fg_pid: Option<u32>,
    fg_is_own_or_shell: bool,
    fg_is_minimized: bool,
) -> bool {
    !is_manual_refresh
        && !ui_visible
        && prev_workload == WorkloadKind::Game
        && !fg_is_own_or_shell
        && !fg_is_minimized
        && matches!((active_game_pid, fg_pid), (Some(a), Some(f)) if a == f)
}

/// Throttle lightweight NVML polling to every 10 s when an explicitly Competitive
/// game is already verified at R5 with `ThermalPreset::Open` and UI hidden.
pub(crate) fn should_poll_nvml_in_quiet_game(
    is_competitive: bool,
    verified_rung: Option<u8>,
    thermal_preset: ps_core::ThermalPreset,
    last_nvml_poll_ms: Option<u64>,
    now_ms: u64,
) -> bool {
    if !(is_competitive
        && verified_rung == Some(5)
        && thermal_preset == ps_core::ThermalPreset::Open)
    {
        return true;
    }
    match last_nvml_poll_ms {
        None => true,
        Some(prev) => now_ms.saturating_sub(prev) >= 10_000,
    }
}

/// Adaptive polling cadence for `ps-v3-observe-loop`.
/// - `ui_visible == true`: `1_000 ms`
/// - Active Game + `Calibrating` (UI hidden): `2_000 ms`
/// - Active Game + `Cruising` / `Locked` / `Stabilized` (UI hidden): `4_000 ms`
/// - Desktop / Idle / AI (UI hidden): `2_000 ms`
pub(crate) fn compute_poll_interval_ms(
    ui_visible: bool,
    workload: WorkloadKind,
    phase: ps_core::GovernorPhase,
) -> u64 {
    if ui_visible {
        1_000
    } else if workload == WorkloadKind::Game {
        match phase {
            ps_core::GovernorPhase::Calibrating => 2_000,
            ps_core::GovernorPhase::Cruising
            | ps_core::GovernorPhase::Locked
            | ps_core::GovernorPhase::Stabilized => 4_000,
            _ => 2_000,
        }
    } else {
        2_000
    }
}

/// Compute stock baseline power limit (mW), preserving an intentional >default user OC
/// while ensuring a stale lowered cap (`<= default`) from an unclean prior exit never poisons it.
pub fn compute_stock_baseline_mw(
    current_power_limit_mw: Option<u32>,
    default_power_mw: Option<u32>,
) -> Option<u32> {
    match (current_power_limit_mw, default_power_mw) {
        (Some(cur), Some(def)) if cur > def => Some(cur),
        (_, Some(def)) => Some(def),
        (Some(cur), None) => Some(cur),
        (None, None) => None,
    }
}

fn build_island_summary(
    wl: &WorkloadState,
    decision: &GovernorDecision,
    obs: &Observation,
) -> IslandSummary {
    let metric_text = if wl.observed_kind == WorkloadKind::Game
        && obs.fps_quality == FpsQuality::Qualified
    {
        if let Some(fps) = obs.fps_p50 {
            format!("{fps:.0} fps")
        } else {
            String::new()
        }
    } else if let Some(t) = obs.gpu_temp_c {
        format!("{t:.0}°C")
    } else {
        String::new()
    };

    let stale = obs.nvml_quality != SignalQuality::Fresh
        && obs.nvml_quality != SignalQuality::Warming;

    IslandSummary {
        workload_label: wl.label.clone(),
        signal: if decision.is_clamped {
            WorkloadSignal::Attention
        } else {
            wl.signal
        },
        rung_code: format!("R{}", decision.effective_rung),
        is_dry_run: decision.is_dry_run,
        is_clamped: decision.is_clamped,
        is_stabilized: decision.is_stabilized,
        phase: decision.phase,
        phase_label: decision.phase_label.clone(),
        metric_text,
        stale,
        reason: decision.reason.clone(),
    }
}

pub fn normalize_version_tag(ver: &str) -> String {
    ver.trim().trim_start_matches(['v', 'V']).to_string()
}

/// Decide whether a periodic desktop-only update reminder toast should fire.
pub fn should_show_update_reminder(
    latest_version: Option<&str>,
    ignored_version: Option<&str>,
    remind_hours: u32,
    is_fullscreen: bool,
    island_behavior: IslandBehavior,
    last_reminded: Option<Instant>,
    now: Instant,
) -> bool {
    if remind_hours == 0 || is_fullscreen || island_behavior == IslandBehavior::Off {
        return false;
    }
    let Some(latest) = latest_version.map(normalize_version_tag).filter(|s| !s.is_empty()) else {
        return false;
    };
    if let Some(ignored) = ignored_version.map(normalize_version_tag).filter(|s| !s.is_empty()) {
        if latest.eq_ignore_ascii_case(&ignored) {
            return false;
        }
    }
    match last_reminded {
        None => true,
        Some(prev) => {
            now.saturating_duration_since(prev) >= Duration::from_secs(u64::from(remind_hours) * 3600)
        }
    }
}

/// Format a concise gear-shift toast summary for the Dynamic Island pill.
pub fn format_gear_shift_toast(
    from_kind: WorkloadKind,
    from_rung: u8,
    to_wl: &WorkloadState,
    to_dec: &GovernorDecision,
    obs: &Observation,
) -> String {
    use ps_core::GovernorPhase;
    let to_rung = to_dec.effective_rung;
    if to_dec.is_clamped {
        if let Some(temp) = obs.gpu_temp_c {
            return format!("R{from_rung} → R{to_rung} · Thermal limit · {temp:.0}°C");
        }
        return format!("R{from_rung} → R{to_rung} · Thermal limit");
    }

    match to_wl.observed_kind {
        WorkloadKind::Game => {
            let exe = obs
                .foreground
                .exe
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("Game");
            if to_dec.phase == GovernorPhase::Calibrating {
                format!("R{from_rung} → R{to_rung} · {exe} · calibrating")
            } else if obs.fps_quality == FpsQuality::Qualified {
                if let Some(fps) = obs.fps_p50 {
                    format!("R{from_rung} → R{to_rung} · {fps:.0} FPS")
                } else {
                    format!("R{from_rung} → R{to_rung} · {exe}")
                }
            } else {
                format!("R{from_rung} → R{to_rung} · {exe}")
            }
        }
        WorkloadKind::LocalAi => {
            if from_kind != WorkloadKind::LocalAi {
                format!("R{from_rung} → R{to_rung} · {}", to_wl.label)
            } else {
                format!("R{from_rung} → R{to_rung} · Local AI")
            }
        }
        _ => format!("R{from_rung} → R{to_rung} · {}", to_wl.label),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ps_core::{ConstrainedTarget, GovernorPhase, RungIntent};

    fn dummy_dec(rung: u8, phase: GovernorPhase, clamped: bool) -> GovernorDecision {
        GovernorDecision {
            observed_workload: WorkloadKind::Game,
            control_mode: ControlMode::Auto,
            user_intent_rung: None,
            proposed_rung: rung,
            ceiling_rung: clamped.then_some(rung),
            effective_rung: rung,
            constrained: ConstrainedTarget {
                rung,
                intent: RungIntent::Cap {
                    max_clock_mhz: None,
                    power_limit_mw: None,
                },
                max_clock_mhz: None,
                power_limit_mw: None,
                ceiling_rung: clamped.then_some(rung),
                clamped_by_thermal: clamped,
                thermal_blocked_release: false,
                protection_unavailable: false,
                blocked_reason: None,
            },
            verified_rung: None,
            is_dry_run: false,
            is_clamped: clamped,
            is_stabilized: false,
            is_frozen: false,
            freeze_reason: None,
            cpu_bottleneck_uncertain: false,
            resolved_game_tier: None,
            tier_tentative: false,
            phase,
            phase_label: phase.label().into(),
            target_fps: None,
            learned_rung_update: None,
            reason: String::new(),
            dry_run_line: String::new(),
        }
    }

    #[test]
    fn v35_gear_shift_toast_formatting() {
        let mut obs = Observation::default();
        obs.foreground.exe = Some("cs2.exe".into());
        obs.fps_quality = FpsQuality::Qualified;
        obs.fps_p50 = Some(312.0);
        obs.gpu_temp_c = Some(81.0);

        let mut wl = WorkloadState::default();
        wl.observed_kind = WorkloadKind::Game;
        assert_eq!(
            format_gear_shift_toast(
                WorkloadKind::Desktop,
                1,
                &wl,
                &dummy_dec(4, GovernorPhase::Calibrating, false),
                &obs
            ),
            "R1 → R4 · cs2.exe · calibrating"
        );
        assert_eq!(
            format_gear_shift_toast(
                WorkloadKind::Game,
                4,
                &wl,
                &dummy_dec(3, GovernorPhase::Downshifting, false),
                &obs
            ),
            "R4 → R3 · 312 FPS"
        );
        assert_eq!(
            format_gear_shift_toast(
                WorkloadKind::Game,
                5,
                &wl,
                &dummy_dec(3, GovernorPhase::ThermalLimit, true),
                &obs
            ),
            "R5 → R3 · Thermal limit · 81°C"
        );

        wl.observed_kind = WorkloadKind::LocalAi;
        wl.label = "Local AI · ollama.exe".into();
        assert_eq!(
            format_gear_shift_toast(
                WorkloadKind::Desktop,
                1,
                &wl,
                &dummy_dec(4, GovernorPhase::Cruising, false),
                &obs
            ),
            "R1 → R4 · Local AI · ollama.exe"
        );
    }

    #[test]
    fn v35_update_reminder_eligibility_respects_ignore_fullscreen_and_interval() {
        let t0 = Instant::now();
        // Eligible initially on desktop.
        assert!(should_show_update_reminder(
            Some("3.6.0"),
            None,
            4,
            false,
            IslandBehavior::Hover,
            None,
            t0
        ));
        // Blocked in fullscreen.
        assert!(!should_show_update_reminder(
            Some("3.6.0"),
            None,
            4,
            true,
            IslandBehavior::Hover,
            None,
            t0
        ));
        // Blocked when remind_hours == 0 or Island Off.
        assert!(!should_show_update_reminder(
            Some("3.6.0"),
            None,
            0,
            false,
            IslandBehavior::Hover,
            None,
            t0
        ));
        assert!(!should_show_update_reminder(
            Some("3.6.0"),
            None,
            4,
            false,
            IslandBehavior::Off,
            None,
            t0
        ));
        // Blocked when ignored (handles leading 'v').
        assert!(!should_show_update_reminder(
            Some("v3.6.0"),
            Some("3.6.0"),
            4,
            false,
            IslandBehavior::Hover,
            None,
            t0
        ));
        // Newer release tag reminds even if older version was ignored.
        assert!(should_show_update_reminder(
            Some("3.7.0"),
            Some("3.6.0"),
            4,
            false,
            IslandBehavior::Hover,
            None,
            t0
        ));
        // Interval gating.
        assert!(!should_show_update_reminder(
            Some("3.6.0"),
            None,
            4,
            false,
            IslandBehavior::Hover,
            Some(t0),
            t0 + Duration::from_secs(3 * 3600)
        ));
        assert!(should_show_update_reminder(
            Some("3.6.0"),
            None,
            4,
            false,
            IslandBehavior::Hover,
            Some(t0),
            t0 + Duration::from_secs(4 * 3600)
        ));
    }

    #[test]
    fn v36_stock_baseline_ignores_stale_lowered_cap_but_preserves_user_oc() {
        // Stale lowered Downshift cap (<= default) must NOT poison baseline.
        assert_eq!(compute_stock_baseline_mw(Some(250_000), Some(350_000)), Some(350_000));
        assert_eq!(compute_stock_baseline_mw(Some(350_000), Some(350_000)), Some(350_000));
        // Intentional user OC (> default) IS preserved.
        assert_eq!(compute_stock_baseline_mw(Some(400_000), Some(350_000)), Some(400_000));
        // Missing default falls back to current; missing both is None.
        assert_eq!(compute_stock_baseline_mw(Some(320_000), None), Some(320_000));
        assert_eq!(compute_stock_baseline_mw(None, Some(350_000)), Some(350_000));
        assert_eq!(compute_stock_baseline_mw(None, None), None);
    }

    #[test]
    fn v361_poll_interval_cadence_and_quiet_game_helpers() {
        // Polling cadence
        assert_eq!(
            compute_poll_interval_ms(true, WorkloadKind::Game, GovernorPhase::Cruising),
            1_000
        );
        assert_eq!(
            compute_poll_interval_ms(true, WorkloadKind::Desktop, GovernorPhase::Idle),
            1_000
        );
        assert_eq!(
            compute_poll_interval_ms(false, WorkloadKind::Game, GovernorPhase::Calibrating),
            2_000
        );
        assert_eq!(
            compute_poll_interval_ms(false, WorkloadKind::Game, GovernorPhase::Cruising),
            4_000
        );
        assert_eq!(
            compute_poll_interval_ms(false, WorkloadKind::Game, GovernorPhase::Locked),
            4_000
        );
        assert_eq!(
            compute_poll_interval_ms(false, WorkloadKind::Game, GovernorPhase::Stabilized),
            4_000
        );
        assert_eq!(
            compute_poll_interval_ms(false, WorkloadKind::Desktop, GovernorPhase::Idle),
            2_000
        );
        assert_eq!(
            compute_poll_interval_ms(false, WorkloadKind::Idle, GovernorPhase::Idle),
            2_000
        );
        assert_eq!(
            compute_poll_interval_ms(false, WorkloadKind::LocalAi, GovernorPhase::Cruising),
            2_000
        );

        // Quiet-mode eligibility
        assert!(is_quiet_game_tick(false, false, WorkloadKind::Game, Some(42), Some(42), false, false));
        assert!(!is_quiet_game_tick(true, false, WorkloadKind::Game, Some(42), Some(42), false, false));
        assert!(!is_quiet_game_tick(false, true, WorkloadKind::Game, Some(42), Some(42), false, false));
        assert!(!is_quiet_game_tick(false, false, WorkloadKind::Desktop, Some(42), Some(42), false, false));
        assert!(!is_quiet_game_tick(false, false, WorkloadKind::Game, Some(42), Some(99), false, false));
        assert!(!is_quiet_game_tick(false, false, WorkloadKind::Game, Some(42), Some(42), true, false));
        assert!(!is_quiet_game_tick(false, false, WorkloadKind::Game, Some(42), Some(42), false, true));
        assert!(!is_quiet_game_tick(false, false, WorkloadKind::Game, None, Some(42), false, false));

        // Competitive R5 Open NVML 10s throttle
        use ps_core::ThermalPreset;
        assert!(should_poll_nvml_in_quiet_game(true, Some(5), ThermalPreset::Open, None, 1_000));
        assert!(!should_poll_nvml_in_quiet_game(true, Some(5), ThermalPreset::Open, Some(1_000), 9_000));
        assert!(should_poll_nvml_in_quiet_game(true, Some(5), ThermalPreset::Open, Some(1_000), 11_000));
        assert!(should_poll_nvml_in_quiet_game(true, Some(4), ThermalPreset::Open, Some(1_000), 5_000));
        assert!(should_poll_nvml_in_quiet_game(true, Some(5), ThermalPreset::Balanced76, Some(1_000), 5_000));
        assert!(should_poll_nvml_in_quiet_game(false, Some(5), ThermalPreset::Open, Some(1_000), 5_000));
    }
}
