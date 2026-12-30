use ps_core::{
    derive_rungs, load_journal, load_v3_config, save_journal, save_v3_config,
    suggest_tier_from_refresh, v3_config_path, v3_journal_path, AccentColor, AdaptiveGovernor,
    AdapterIdentity, AiMode, AntiFlapRatchet, ControlMode, DeviceCapabilities, DisplayInfo,
    FileStore, ForegroundContext, FpsQuality, GameSessionKey, GameTier, GlassMaterial,
    GovernorPhase, GpuVendor, IslandBehavior, IslandPlacement, JournalCoordinator, JournalOpKind,
    JournalOpStatus, NoWriter, Observation, PciBusId, PendingOperation, PowerValuesMw,
    RecoveryJournal, ResolvedGameTier, RollbackStatus, RungIntent, SignalQuality, ThemeMode,
    ThermalPreset, V3Config, V3ThermalGuard, WorkloadClassifier, WorkloadKind, WriteGate,
};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!(
            "Downshift.v3.Tests.{tag}.{}",
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&p).unwrap();
        Self { path: p }
    }

    fn store(&self) -> FileStore {
        FileStore::new(self.path.join("data"), self.path.join("Config.wtf"), vec![])
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn rtx_5090_caps() -> DeviceCapabilities {
    DeviceCapabilities {
        vendor: GpuVendor::Nvidia,
        name: "NVIDIA GeForce RTX 5090".into(),
        uuid: "GPU-5090-UUID".into(),
        index: 0,
        pci_bus: Some(PciBusId {
            domain: 0,
            bus: 1,
            device: 0,
            function: 0,
        }),
        min_power_mw: Some(400_000),
        default_power_mw: Some(600_000),
        max_power_mw: Some(600_000),
        current_power_limit_mw: Some(600_000),
        min_clock_mhz: Some(210),
        max_clock_mhz: Some(3090),
        vram_total_mb: Some(32607),
        can_query_temp: true,
        can_query_power: true,
        can_query_clock: true,
        can_query_util: true,
        can_query_pstate: true,
        can_set_power_limit: false,
        can_lock_clocks: false,
        ..Default::default()
    }
}

fn quiet_obs(now_ms: u64, user_idle_secs: u64) -> Observation {
    Observation {
        now_ms,
        gpu_uuid: Some("GPU-5090-UUID".into()),
        gpu_temp_c: Some(40.0),
        gpu_temp_quality: SignalQuality::Fresh,
        gpu_util_pct: Some(2.0),
        nvml_quality: SignalQuality::Fresh,
        cpu_total_pct: Some(3.0),
        cpu_top_core_pct: Some(8.0),
        user_idle_secs: Some(user_idle_secs),
        fg_3d_pct: Some(1.0),
        total_3d_pct: Some(2.0),
        fg_compute_pct: Some(0.0),
        total_compute_pct: Some(0.0),
        video_decode_pct: Some(0.0),
        video_encode_pct: Some(0.0),
        pdh_quality: SignalQuality::Fresh,
        fps_quality: FpsQuality::Unavailable,
        ..Default::default()
    }
}

fn game_obs(
    now_ms: u64,
    exe: &str,
    hz_num: u32,
    hz_den: u32,
    gpu_util: f64,
    fps_p50: f64,
    fps_low: f64,
    temp_c: f64,
) -> Observation {
    Observation {
        now_ms,
        gpu_uuid: Some("GPU-5090-UUID".into()),
        gpu_temp_c: Some(temp_c),
        gpu_temp_quality: SignalQuality::Fresh,
        gpu_util_pct: Some(gpu_util),
        nvml_quality: SignalQuality::Fresh,
        cpu_total_pct: Some(35.0),
        cpu_top_core_pct: Some(80.0),
        user_idle_secs: Some(0),
        fg_3d_pct: Some(gpu_util),
        total_3d_pct: Some(gpu_util),
        fg_compute_pct: Some(0.0),
        total_compute_pct: Some(0.0),
        video_decode_pct: Some(0.0),
        video_encode_pct: Some(0.0),
        pdh_quality: SignalQuality::Fresh,
        fps_p50: Some(fps_p50),
        fps_low_p99: Some(fps_low),
        fps_interval_count: 400,
        fps_window_ms: 6_000,
        fps_quality: FpsQuality::Qualified,
        foreground: ForegroundContext {
            pid: Some(4242),
            process_start_time_100ns: Some(999_001),
            exe: Some(exe.into()),
            is_fullscreen_candidate: true,
            display_id: Some("DISPLAY1".into()),
            refresh_num: Some(hz_num),
            refresh_den: Some(hz_den),
            ..Default::default()
        },
        active_display: Some(DisplayInfo {
            id: "DISPLAY1".into(),
            name: "Display 1".into(),
            primary: true,
            width: 3840,
            height: 2160,
            refresh_num: hz_num,
            refresh_den: hz_den,
            dpi: 144,
            rc_work: (0, 0, 3840, 2112),
            rc_monitor: (0, 0, 3840, 2160),
        }),
        ..Default::default()
    }
}

#[test]
fn normalized_rungs_exact_r3_rule_r0_release_and_dedup() {
    let caps = rtx_5090_caps();
    let rungs = derive_rungs(&caps);
    assert!(matches!(rungs[0].intent, RungIntent::Release { .. }));
    assert!(matches!(
        rungs[3].intent,
        RungIntent::Cap {
            power_limit_mw: Some(430_000),
            max_clock_mhz: Some(2160),
        }
    ));
    assert!(matches!(
        rungs[4].intent,
        RungIntent::Cap {
            power_limit_mw: Some(500_000),
            max_clock_mhz: Some(2530),
        }
    ));
    assert!(matches!(
        rungs[5].intent,
        RungIntent::Unlocked {
            power_limit_mw: Some(600_000),
        }
    ));

    // RTX 4070 example: 100..200 W, 2800 MHz -> R3 = 115 W (115_000 mW), 1960 MHz.
    let mut rtx4070 = rtx_5090_caps();
    rtx4070.min_power_mw = Some(100_000);
    rtx4070.default_power_mw = Some(200_000);
    rtx4070.max_power_mw = Some(220_000);
    rtx4070.max_clock_mhz = Some(2800);
    let r4070 = derive_rungs(&rtx4070);
    assert!(matches!(
        r4070[3].intent,
        RungIntent::Cap {
            power_limit_mw: Some(115_000),
            max_clock_mhz: Some(1960),
        }
    ));

    // Invalid power envelope -> power limits omitted (None), never fabricated.
    let mut invalid = rtx_5090_caps();
    invalid.min_power_mw = Some(500_000);
    invalid.default_power_mw = Some(400_000);
    assert!(!invalid.has_valid_power_envelope());
    let inv_rungs = derive_rungs(&invalid);
    assert!(matches!(
        inv_rungs[3].intent,
        RungIntent::Cap {
            power_limit_mw: None,
            ..
        }
    ));

    // Collapsed duplicate rungs (e.g. fixed power, no clock cap) are deduplicated.
    let mut collapsed = DeviceCapabilities {
        min_power_mw: Some(150_000),
        default_power_mw: Some(150_000),
        max_power_mw: Some(150_000),
        max_clock_mhz: None,
        ..Default::default()
    };
    collapsed.vendor = GpuVendor::Nvidia;
    let cr = derive_rungs(&collapsed);
    assert!(cr[1].available);
    assert!(!cr[2].available);
    assert_eq!(cr[2].collapsed_into, Some(1));
    assert!(!cr[3].available);
    assert!(!cr[4].available);
}

#[test]
fn v3_config_defaults_atomic_roundtrip_and_corrupt_fallback() {
    let dir = TempDir::new("config");
    let store = dir.store();
    let cfg = V3Config::default();
    assert_eq!(cfg.island_placement, IslandPlacement::BottomRight);
    assert_eq!(cfg.island_behavior, IslandBehavior::Hover);
    assert!(cfg.auto_hide_fullscreen);
    assert!(cfg.living_presence);
    assert!(!cfg.fullscreen_hotkey_enabled);
    assert_eq!(cfg.fullscreen_hotkey_chord, "Ctrl + Shift + F9");
    assert_eq!(cfg.accent, AccentColor::ArkeCopper);
    assert_eq!(cfg.thermal_preset, ThermalPreset::Balanced76);
    assert!(!cfg.dry_run, "Phase 4 fresh default config has dry_run = false");
    assert!(V3Config::observe_only_default().dry_run, "observe_only_default must keep dry_run = true");
    assert_eq!(cfg.idle_delay_secs, 120);
    assert_eq!(cfg.theme, ThemeMode::System);
    assert_eq!(cfg.glass, GlassMaterial::Acrylic);
    assert_eq!(cfg.ai_mode, AiMode::Efficiency);

    // Missing file returns V3Config::default() (dry_run = false).
    let missing_path = dir.path.join("does-not-exist-v3-config.json");
    let (missing_cfg, missing_warn) = load_v3_config(&missing_path);
    assert!(missing_warn.is_none());
    assert!(!missing_cfg.dry_run);

    save_v3_config(&store, &cfg).unwrap();
    let (loaded, warn) = load_v3_config(&v3_config_path(&store));
    assert!(warn.is_none());
    assert_eq!(loaded, cfg);

    // Valid JSON omitting dryRun keeps safe serde default (dry_run = true).
    let p = v3_config_path(&store);
    fs::write(&p, r#"{"schemaVersion": 3}"#).unwrap();
    let (omitted, omitted_warn) = load_v3_config(&p);
    assert!(omitted_warn.is_none());
    assert!(omitted.dry_run);

    // Corrupt JSON -> observe-only defaults + clear warning.
    fs::write(&p, "{not-valid-json").unwrap();
    let (fallback, warn) = load_v3_config(&p);
    assert!(fallback.dry_run);
    assert!(warn.is_some());

    // Unknown schema version -> observe-only defaults + clear warning.
    fs::write(&p, r#"{"schemaVersion": 99, "dryRun": false}"#).unwrap();
    let (fallback2, warn2) = load_v3_config(&p);
    assert!(fallback2.dry_run);
    assert!(warn2.unwrap().contains("schema version"));
}

#[test]
fn no_writer_blocks_all_writes_in_phases_1_to_3() {
    let dir = TempDir::new("nowriter");
    let store = dir.store();
    let adapter = AdapterIdentity {
        uuid: "GPU-5090-UUID".into(),
        pci_bus: Some(PciBusId {
            domain: 0,
            bus: 1,
            device: 0,
            function: 0,
        }),
        adapter_index: 0,
        luid: None,
    };
    let baseline = PowerValuesMw {
        power_limit_mw: Some(600_000),
        min_clock_mhz: None,
        max_clock_mhz: None,
        clock_locked: false,
    };
    let journal = RecoveryJournal::new("owner".into(), 100, Some("570.0".into()), adapter.clone(), baseline);
    let mut coord = JournalCoordinator::new(NoWriter, store, journal);
    assert!(!coord.writer().can_write());
    assert!(coord.apply_power_limit(&adapter, 430_000, 1_000, 1).is_err());
    assert!(NoWriter.set_gpu_locked_clocks(&adapter, 210, 2160).is_err());
    assert!(NoWriter.reset_gpu_locked_clocks(&adapter).is_err());
}

#[derive(Clone, Default)]
struct MockWriteGate {
    state: Arc<Mutex<PowerValuesMw>>,
    writes: Arc<AtomicUsize>,
    fail_next_write: Arc<AtomicBool>,
    fail_next_clock_lock: Arc<AtomicBool>,
    fail_next_reset: Arc<AtomicBool>,
    stale_readback_after_write: Arc<AtomicBool>,
    rounding_offset_mw: Arc<std::sync::atomic::AtomicI32>,
}

impl WriteGate for MockWriteGate {
    fn can_write(&self) -> bool {
        true
    }
    fn writer_name(&self) -> &'static str {
        "MockWriteGate"
    }
    fn set_power_limit_mw(&self, _adapter: &AdapterIdentity, mw: u32) -> io::Result<()> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        if self.fail_next_write.swap(false, Ordering::SeqCst) {
            return Err(io::Error::new(io::ErrorKind::Other, "injected write failure"));
        }
        if !self.stale_readback_after_write.swap(false, Ordering::SeqCst) {
            let offset = self.rounding_offset_mw.load(Ordering::SeqCst);
            let actual = (mw as i64 + offset as i64).max(0) as u32;
            self.state.lock().unwrap().power_limit_mw = Some(actual);
        }
        Ok(())
    }
    fn set_gpu_locked_clocks(
        &self,
        _adapter: &AdapterIdentity,
        min_mhz: u32,
        max_mhz: u32,
    ) -> io::Result<()> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        if self.fail_next_clock_lock.swap(false, Ordering::SeqCst) {
            return Err(io::Error::new(io::ErrorKind::Other, "injected clock lock failure"));
        }
        let mut st = self.state.lock().unwrap();
        st.min_clock_mhz = Some(min_mhz);
        st.max_clock_mhz = Some(max_mhz);
        st.clock_locked = true;
        Ok(())
    }
    fn reset_gpu_locked_clocks(&self, _adapter: &AdapterIdentity) -> io::Result<()> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        if self.fail_next_reset.swap(false, Ordering::SeqCst) {
            return Err(io::Error::new(io::ErrorKind::Other, "injected reset failure"));
        }
        let mut st = self.state.lock().unwrap();
        st.min_clock_mhz = None;
        st.max_clock_mhz = None;
        st.clock_locked = false;
        Ok(())
    }
    fn read_back(&self, _adapter: &AdapterIdentity) -> io::Result<PowerValuesMw> {
        Ok(self.state.lock().unwrap().clone())
    }
}

#[test]
fn journal_fault_injection_covers_all_recovery_invariants() {
    let dir = TempDir::new("journal");
    let store = dir.store();
    let adapter = AdapterIdentity {
        uuid: "GPU-A".into(),
        pci_bus: Some(PciBusId {
            domain: 0,
            bus: 1,
            device: 0,
            function: 0,
        }),
        adapter_index: 0,
        luid: Some((0, 0x100)),
    };
    let baseline = PowerValuesMw {
        power_limit_mw: Some(600_000),
        min_clock_mhz: None,
        max_clock_mhz: None,
        clock_locked: false,
    };

    // 1. Happy path preserves original baseline across multiple rung changes.
    let writer = MockWriteGate {
        state: Arc::new(Mutex::new(baseline.clone())),
        ..Default::default()
    };
    let mut coord = JournalCoordinator::new(
        writer.clone(),
        store.clone(),
        RecoveryJournal::new("ps-v3".into(), 777, Some("570.0".into()), adapter.clone(), baseline.clone()),
    );
    coord.apply_power_limit(&adapter, 430_000, 1000, 1).unwrap();
    coord.apply_power_limit(&adapter, 500_000, 2000, 2).unwrap();
    assert_eq!(coord.journal.baseline.power_limit_mw, Some(600_000));
    assert_eq!(coord.journal.last_verified.power_limit_mw, Some(500_000));

    // 2. Late manual request with stale generation is rejected without touching writer.
    let before = writer.writes.load(Ordering::SeqCst);
    assert!(coord.apply_power_limit(&adapter, 400_000, 2500, 1).is_err());
    assert_eq!(writer.writes.load(Ordering::SeqCst), before);

    // 3. Write failure records Failed status.
    writer.fail_next_write.store(true, Ordering::SeqCst);
    assert!(coord.apply_power_limit(&adapter, 400_000, 3000, 3).is_err());
    assert!(matches!(coord.journal.rollback_status, RollbackStatus::Failed { .. }));

    // 4. Stale verification mismatch records Ambiguous / Failed.
    writer.stale_readback_after_write.store(true, Ordering::SeqCst);
    assert!(coord.apply_power_limit(&adapter, 400_000, 4000, 4).is_err());
    assert_eq!(
        coord.journal.pending.as_ref().unwrap().status,
        JournalOpStatus::Ambiguous
    );

    // 5. Adapter UUID mismatch blocks recovery (never rolls back by index!).
    let mut wrong_gpu = adapter.clone();
    wrong_gpu.uuid = "GPU-B".into();
    assert!(matches!(
        coord.recover(777, &wrong_gpu),
        RollbackStatus::BlockedIdentityMismatch { .. }
    ));

    // 6. Reboot mismatch blocks blind replay.
    assert!(matches!(
        coord.recover(888, &adapter),
        RollbackStatus::BlockedReboot { .. }
    ));

    // 7. Competing external tuner change blocks recovery.
    writer.state.lock().unwrap().power_limit_mw = Some(555_000);
    assert!(matches!(
        coord.recover(777, &adapter),
        RollbackStatus::BlockedExternalOwner { .. }
    ));

    // 8. Failed restore surfaces Failed status.
    writer.state.lock().unwrap().power_limit_mw = Some(500_000);
    writer.state.lock().unwrap().clock_locked = true;
    writer.fail_next_reset.store(true, Ordering::SeqCst);
    coord.journal.external_change_detected = false;
    coord.journal.pending = Some(PendingOperation {
        op_id: "op".into(),
        kind: JournalOpKind::SetClockLock,
        requested: writer.state.lock().unwrap().clone(),
        started_at_ms: 5000,
        status: JournalOpStatus::Dispatched,
    });
    assert!(matches!(
        coord.recover(777, &adapter),
        RollbackStatus::Failed { .. }
    ));

    // 9. Valid recovery after crash post-dispatch restores baseline even if adapter index changed.
    let mut reindexed = adapter.clone();
    reindexed.adapter_index = 2;
    assert_eq!(coord.recover(777, &reindexed), RollbackStatus::Restored);
    assert_eq!(*writer.state.lock().unwrap(), baseline);

    // 10. Save/load roundtrip and corrupt journal detection.
    save_journal(&store, &coord.journal).unwrap();
    let loaded = load_journal(&v3_journal_path(&store)).unwrap().unwrap();
    assert_eq!(loaded.baseline, baseline);
    fs::write(v3_journal_path(&store), "corrupt").unwrap();
    assert!(load_journal(&v3_journal_path(&store)).is_err());
}

#[test]
fn counterexample_330hz_auto_uses_smart_smooth_and_explicit_competitive_locks_r5() {
    let caps = rtx_5090_caps();
    let rungs = derive_rungs(&caps);
    let mut cfg = V3Config::default();
    cfg.game_fps_caps.insert("cs2.exe".into(), 240.0);
    let mut clf = WorkloadClassifier::new(120);
    let mut gov = AdaptiveGovernor::new(true);
    let mut thermal = V3ThermalGuard::new(ThermalPreset::Balanced76);

    // 1. In Auto mode on 330 Hz, CS2 classifies as Smooth (no auto-Competitive!).
    let _ = clf.step(&game_obs(0, "cs2.exe", 330, 1, 55.0, 238.0, 210.0, 62.0), &cfg.game_tiers);
    let w = clf.step(&game_obs(1_500, "cs2.exe", 330, 1, 55.0, 238.0, 210.0, 62.0), &cfg.game_tiers);
    assert_eq!(w.observed_kind, WorkloadKind::Game);
    assert_eq!(w.suggested_game_tier, Some(ResolvedGameTier::Smooth));
    assert!(!w.tier_tentative);

    // Unknown game enters immediately at R4 (Calibrating), never stuck at R1!
    let d1 = gov.evaluate(
        &game_obs(1_500, "cs2.exe", 330, 1, 55.0, 238.0, 210.0, 62.0),
        &w,
        &cfg,
        &rungs,
        &mut thermal,
        None,
    );
    assert!(d1.is_dry_run);
    assert_eq!(d1.proposed_rung, 4);
    assert_eq!(d1.effective_rung, 4);
    assert_eq!(d1.phase, GovernorPhase::Calibrating);
    assert_eq!(d1.phase_label, "Calibrating");
    assert!((d1.target_fps.unwrap() - 0.95 * 240.0).abs() < 0.01);

    // 2. Explicit user Competitive override still locks R5 hands-off during match.
    cfg.game_tiers.insert("cs2.exe".into(), GameTier::Competitive);
    let w_comp = clf.step(&game_obs(2_500, "cs2.exe", 330, 1, 55.0, 238.0, 210.0, 62.0), &cfg.game_tiers);
    assert_eq!(w_comp.suggested_game_tier, Some(ResolvedGameTier::Competitive));
    let d_comp = gov.evaluate(
        &game_obs(2_500, "cs2.exe", 330, 1, 55.0, 238.0, 210.0, 62.0),
        &w_comp,
        &cfg,
        &rungs,
        &mut thermal,
        None,
    );
    assert_eq!(d_comp.proposed_rung, 5);
    assert_eq!(d_comp.effective_rung, 5);
    assert_eq!(d_comp.phase, GovernorPhase::Locked);
    assert!(d_comp.reason.contains("Competitive locked (R5)"));
}

#[test]
fn competitive_unlocks_from_desktop_r1_and_respects_thermal_clamp() {
    let caps = rtx_5090_caps();
    let rungs = derive_rungs(&caps);
    let mut cfg = V3Config::default();
    cfg.game_tiers.insert("cs2.exe".into(), GameTier::Competitive);
    let mut clf = WorkloadClassifier::new(120);
    let mut gov = AdaptiveGovernor::new(false);
    let mut thermal = V3ThermalGuard::new(ThermalPreset::Balanced76);

    // Start on Desktop -> R1 (50% clock cap).
    let w_desk = clf.step(&quiet_obs(0, 0), &cfg.game_tiers);
    assert_eq!(w_desk.observed_kind, WorkloadKind::Desktop);
    let d_desk = gov.evaluate(&quiet_obs(0, 0), &w_desk, &cfg, &rungs, &mut thermal, Some(1));
    assert_eq!(d_desk.effective_rung, 1);

    // Enter explicitly tagged Competitive CS2 on 330 Hz -> immediately unlocks to R5!
    let _ = clf.step(&game_obs(1_000, "cs2.exe", 330, 1, 65.0, 300.0, 220.0, 62.0), &cfg.game_tiers);
    let w_cs2 = clf.step(&game_obs(2_500, "cs2.exe", 330, 1, 65.0, 300.0, 220.0, 62.0), &cfg.game_tiers);
    assert_eq!(w_cs2.observed_kind, WorkloadKind::Game);
    assert_eq!(w_cs2.suggested_game_tier, Some(ResolvedGameTier::Competitive));

    let d_enter = gov.evaluate(
        &game_obs(2_500, "cs2.exe", 330, 1, 65.0, 300.0, 220.0, 62.0),
        &w_cs2,
        &cfg,
        &rungs,
        &mut thermal,
        Some(1),
    );
    assert_eq!(d_enter.proposed_rung, 5);
    assert_eq!(d_enter.effective_rung, 5);
    assert_eq!(d_enter.phase, GovernorPhase::Locked);
    assert!(!d_enter.is_clamped);

    // Stays at R5 across 60s of varying FPS/GPU load.
    let d_mid = gov.evaluate(
        &game_obs(64_500, "cs2.exe", 330, 1, 92.0, 480.0, 320.0, 68.0),
        &w_cs2,
        &cfg,
        &rungs,
        &mut thermal,
        Some(5),
    );
    assert_eq!(d_mid.effective_rung, 5);

    // Thermal ceiling still wins safely when temperature exceeds the preset limit (Balanced76 -> 80°C).
    let d_hot = gov.evaluate(
        &game_obs(66_000, "cs2.exe", 330, 1, 96.0, 420.0, 290.0, 81.0),
        &w_cs2,
        &cfg,
        &rungs,
        &mut thermal,
        Some(5),
    );
    assert!(d_hot.is_clamped);
    assert_eq!(d_hot.phase, GovernorPhase::ThermalLimit);
    assert!(d_hot.effective_rung < 5, "Thermal clamp must reduce Competitive R5");
    assert_eq!(d_hot.ceiling_rung, Some(d_hot.effective_rung));
}

#[test]
fn counterexample_media_60fps_excluded_and_60_to_99_9_hz_tentative_smooth() {
    assert_eq!(suggest_tier_from_refresh(Some(60.0)), (Some(ResolvedGameTier::Smooth), true));
    assert_eq!(suggest_tier_from_refresh(Some(75.0)), (Some(ResolvedGameTier::Smooth), true));
    assert_eq!(suggest_tier_from_refresh(Some(90.0)), (Some(ResolvedGameTier::Smooth), true));
    assert_eq!(suggest_tier_from_refresh(Some(99.9)), (Some(ResolvedGameTier::Smooth), true));
    assert_eq!(suggest_tier_from_refresh(Some(165.0)), (Some(ResolvedGameTier::Smooth), false));
    assert_eq!(suggest_tier_from_refresh(Some(240.0)), (Some(ResolvedGameTier::Smooth), false));
    assert_eq!(suggest_tier_from_refresh(Some(330.0)), (Some(ResolvedGameTier::Smooth), false));
    assert_eq!(suggest_tier_from_refresh(None), (None, false));

    let mut clf = WorkloadClassifier::new(120);
    let tiers = BTreeMap::new();
    let mut media_obs = game_obs(0, "vlc.exe", 60, 1, 10.0, 60.0, 59.0, 42.0);
    media_obs.video_decode_pct = Some(30.0);
    let _ = clf.step(&media_obs, &tiers);
    media_obs.now_ms = 4_000;
    let w = clf.step(&media_obs, &tiers);
    assert_eq!(w.observed_kind, WorkloadKind::Media);
    assert!(w.is_media_excluded);

    // Non-excluded game on 99.9 Hz display -> tentative Smooth, NOT auto-promoted Heavy.
    let mut g_clf = WorkloadClassifier::new(120);
    let _ = g_clf.step(&game_obs(0, "indie.exe", 999, 10, 65.0, 90.0, 75.0, 58.0), &tiers);
    let gw = g_clf.step(&game_obs(1_500, "indie.exe", 999, 10, 65.0, 90.0, 75.0, 58.0), &tiers);
    assert_eq!(gw.observed_kind, WorkloadKind::Game);
    assert_eq!(gw.suggested_game_tier, Some(ResolvedGameTier::Smooth));
    assert!(gw.tier_tentative);
}

#[test]
fn counterexample_59_94_menu_freeze_and_missing_fps_no_downshift() {
    let caps = rtx_5090_caps();
    let rungs = derive_rungs(&caps);
    let cfg = V3Config::default();
    let mut clf = WorkloadClassifier::new(120);
    let mut gov = AdaptiveGovernor::new(true);
    let mut thermal = V3ThermalGuard::new(ThermalPreset::Balanced76);

    let _ = clf.step(&game_obs(0, "rpg.exe", 165, 1, 45.0, 59.94, 59.5, 55.0), &cfg.game_tiers);
    let w = clf.step(&game_obs(3_500, "rpg.exe", 165, 1, 45.0, 59.94, 59.5, 55.0), &cfg.game_tiers);
    let d_freeze = gov.evaluate(
        &game_obs(3_500, "rpg.exe", 165, 1, 45.0, 59.94, 59.5, 55.0),
        &w,
        &cfg,
        &rungs,
        &mut thermal,
        None,
    );
    assert!(d_freeze.is_frozen);

    // Missing FPS fallback MUST NEVER downshift, and freeze overrides it at 30% GPU.
    let mut missing = game_obs(5_000, "rpg.exe", 165, 1, 30.0, 0.0, 0.0, 55.0);
    missing.fps_quality = FpsQuality::Unavailable;
    missing.fps_p50 = None;
    missing.fps_low_p99 = None;
    let d_miss_freeze = gov.evaluate(&missing, &w, &cfg, &rungs, &mut thermal, None);
    assert!(d_miss_freeze.is_frozen);
    assert_eq!(d_miss_freeze.proposed_rung, d_freeze.proposed_rung);

    // High GPU with missing FPS stays advisory only (no step-down / mutation).
    missing.now_ms = 40_000;
    missing.gpu_util_pct = Some(60.0);
    let d_miss = gov.evaluate(&missing, &w, &cfg, &rungs, &mut thermal, None);
    assert_eq!(d_miss.proposed_rung, d_freeze.proposed_rung);
}

#[test]
fn counterexample_single_continuous_120s_idle_clock_and_safe_desktop_residual() {
    let mut clf = WorkloadClassifier::new(120);
    let tiers = BTreeMap::new();

    let w0 = clf.step(&quiet_obs(0, 0), &tiers);
    assert_eq!(w0.observed_kind, WorkloadKind::Desktop);

    // At exactly 120s continuous quiet (NOT 360s!), enters Idle.
    let w1 = clf.step(&quiet_obs(30_000, 30), &tiers);
    assert_eq!(w1.observed_kind, WorkloadKind::Desktop);
    let w2 = clf.step(&quiet_obs(60_000, 60), &tiers);
    assert_eq!(w2.observed_kind, WorkloadKind::Desktop);
    let w3 = clf.step(&quiet_obs(90_000, 90), &tiers);
    assert_eq!(w3.observed_kind, WorkloadKind::Desktop);
    let w4 = clf.step(&quiet_obs(120_000, 120), &tiers);
    assert_eq!(w4.observed_kind, WorkloadKind::Idle);

    // CPU 12% wakes safely to Desktop (no dead gap!).
    let mut cpu12 = quiet_obs(122_000, 122);
    cpu12.cpu_total_pct = Some(12.0);
    let w_cpu = clf.step(&cpu12, &tiers);
    assert_eq!(w_cpu.observed_kind, WorkloadKind::Desktop);

    // Encode 12% also keeps Desktop and resets quiet clock.
    let mut enc12 = quiet_obs(124_000, 124);
    enc12.video_encode_pct = Some(12.0);
    let w_enc = clf.step(&enc12, &tiers);
    assert_eq!(w_enc.observed_kind, WorkloadKind::Desktop);
    assert!(w_enc.quiet_since_ms.is_none());

    // Duplicate timestamp never advances timers.
    let before = clf.step(&quiet_obs(125_000, 125), &tiers);
    let dup = clf.step(&quiet_obs(125_000, 125), &tiers);
    assert_eq!(before, dup);
}

#[test]
fn counterexample_manual_alt_tab_grace_shared_gpu_and_preemption() {
    let mut clf = WorkloadClassifier::new(120);
    let tiers = BTreeMap::new();

    // Start Media, then drop evidence (entering 10s exit hold), then preempt with Game!
    let mut media = quiet_obs(0, 0);
    media.video_decode_pct = Some(40.0);
    let _ = clf.step(&media, &tiers);
    media.now_ms = 3_500;
    assert_eq!(clf.step(&media, &tiers).observed_kind, WorkloadKind::Media);

    // Media drops -> in exit hold.
    let mut idle_like = quiet_obs(5_000, 0);
    assert_eq!(clf.step(&idle_like, &tiers).observed_kind, WorkloadKind::Media);

    // Game preempts Media exit hold after 3s enter dwell.
    let _ = clf.step(&game_obs(6_000, "wow.exe", 165, 1, 70.0, 130.0, 100.0, 62.0), &tiers);
    let wg = clf.step(&game_obs(9_500, "wow.exe", 165, 1, 70.0, 130.0, 100.0, 62.0), &tiers);
    assert_eq!(wg.observed_kind, WorkloadKind::Game);

    // Alt+Tab keeps session context for 8s grace!
    idle_like.now_ms = 11_000;
    let w_grace = clf.step(&idle_like, &tiers);
    assert_eq!(w_grace.observed_kind, WorkloadKind::Game);
    assert!(w_grace.in_focus_grace);

    // After 8s grace expires, exits Game cleanly.
    idle_like.now_ms = 19_500;
    let w_exit = clf.step(&idle_like, &tiers);
    assert_eq!(w_exit.observed_kind, WorkloadKind::Desktop);
    assert!(!w_exit.in_focus_grace);

    // Manual mode never hides GameActive & shared_gpu_busy holds rung.
    let caps = rtx_5090_caps();
    let rungs = derive_rungs(&caps);
    let cfg = V3Config::default();
    let mut gov = AdaptiveGovernor::new(true);
    let mut thermal = V3ThermalGuard::new(ThermalPreset::Balanced76);
    gov.set_control_mode(ControlMode::Manual);
    gov.select_manual_rung(3);
    let dm = gov.evaluate(&game_obs(20_000, "wow.exe", 165, 1, 70.0, 130.0, 100.0, 62.0), &wg, &cfg, &rungs, &mut thermal, None);
    assert_eq!(dm.observed_workload, WorkloadKind::Game);
    assert_eq!(dm.control_mode, ControlMode::Manual);
    assert_eq!(dm.effective_rung, 3);

    gov.set_control_mode(ControlMode::Auto);
    let mut shared = game_obs(22_000, "wow.exe", 165, 1, 95.0, 90.0, 70.0, 62.0);
    shared.shared_gpu_busy = true;
    let ds = gov.evaluate(&shared, &wg, &cfg, &rungs, &mut thermal, None);
    assert!(ds.reason.contains("Shared GPU"));
}

#[test]
fn counterexample_anti_flap_4th_reversal_latches_higher_adjacent_rung() {
    let mut ratchet = AntiFlapRatchet::default();
    let key = GameSessionKey {
        pid: 100,
        process_start_time_100ns: 12345,
        gpu_uuid: "GPU-5090-UUID".into(),
    };
    ratchet.bind_session(Some(&key));

    // Hold (no-op) does not count.
    ratchet.record_committed_auto_step(1_000, 2, 2);
    assert_eq!(ratchet.reversal_count(1_000), 0);

    // Up (2->3), Down (3->2) [rev 1], Up (2->3) [rev 2], Down (3->2) [rev 3], Up (2->3) [rev 4 -> LATCH at 3!]
    ratchet.record_committed_auto_step(10_000, 2, 3);
    ratchet.record_committed_auto_step(20_000, 3, 2);
    assert_eq!(ratchet.reversal_count(20_000), 1);
    assert_eq!(ratchet.latched_rung(), None);

    ratchet.record_committed_auto_step(30_000, 2, 3);
    assert_eq!(ratchet.reversal_count(30_000), 2);
    ratchet.record_committed_auto_step(40_000, 3, 2);
    assert_eq!(ratchet.reversal_count(40_000), 3);
    assert_eq!(ratchet.latched_rung(), None);

    ratchet.record_committed_auto_step(50_000, 2, 3);
    assert_eq!(ratchet.reversal_count(50_000), 4);
    assert_eq!(ratchet.latched_rung(), Some(3));

    // Session exit clears latch.
    ratchet.bind_session(None);
    assert_eq!(ratchet.latched_rung(), None);
}

#[test]
fn counterexample_thermal_ceiling_wins_over_manual_stale_temp_and_r0_release() {
    let caps = rtx_5090_caps();
    let rungs = derive_rungs(&caps);
    let mut thermal = V3ThermalGuard::new(ThermalPreset::Balanced76);

    // Default fallback target 83 / slowdown 93 -> Balanced76 is 80/83/86/89.
    // Hit 80°C -> ceiling R4 active first (4-step ladder, NOT R3!).
    let mut warm = quiet_obs(1_000, 0);
    warm.gpu_temp_c = Some(80.0);
    thermal.update(&warm);
    assert_eq!(thermal.active_ceiling_rung(), Some(4));

    // Hit 86°C -> ceiling R2 active.
    let mut hot = quiet_obs(1_200, 0);
    hot.gpu_temp_c = Some(86.0);
    thermal.update(&hot);
    assert_eq!(thermal.active_ceiling_rung(), Some(2));

    // Manual R5 is clamped to R2!
    let c_manual = thermal.constrain(5, 1_500, &rungs, 5);
    assert_eq!(c_manual.rung, 2);
    assert!(c_manual.clamped_by_thermal);

    // R0 Release is BLOCKED under active thermal ceiling (holds at R2!).
    let c_release = thermal.constrain(0, 2_000, &rungs, 2);
    assert_eq!(c_release.rung, 2);
    assert!(c_release.thermal_blocked_release);

    // Stale/missing temperature preserves ceiling and blocks raises/releases.
    let mut stale = quiet_obs(20_000, 0);
    stale.gpu_temp_c = None;
    stale.gpu_temp_quality = SignalQuality::Stale;
    thermal.update(&stale);
    assert!(thermal.is_stale_or_missing());
    let c_stale = thermal.constrain(5, 20_000, &rungs, 2);
    assert_eq!(c_stale.rung, 2);
    assert!(c_stale.protection_unavailable);
    assert_eq!(thermal.peak_temp_c(), Some(86.0));
}

#[test]
fn phase4_apply_rung_all_transitions_tolerance_and_restore_baseline() {
    let dir = TempDir::new("phase4_apply_rung");
    let store = dir.store();
    let caps = rtx_5090_caps();
    let rungs = derive_rungs(&caps);
    let adapter = AdapterIdentity {
        uuid: "GPU-5090-UUID".into(),
        pci_bus: Some(PciBusId {
            domain: 0,
            bus: 1,
            device: 0,
            function: 0,
        }),
        adapter_index: 0,
        luid: Some((0, 0x200)),
    };
    let baseline = PowerValuesMw {
        power_limit_mw: Some(600_000),
        min_clock_mhz: None,
        max_clock_mhz: None,
        clock_locked: false,
    };

    let writer = MockWriteGate {
        state: Arc::new(Mutex::new(baseline.clone())),
        ..Default::default()
    };
    let mut coord = JournalCoordinator::new(
        writer.clone(),
        store.clone(),
        RecoveryJournal::new("ps-v3".into(), 900, Some("572.0".into()), adapter.clone(), baseline.clone()),
    );

    // 1. Apply R1..R4 (Cap)
    coord.apply_rung(&adapter, &rungs[1], 1_000, 1).unwrap();
    assert_eq!(coord.journal.last_verified.power_limit_mw, Some(400_000));
    assert!(coord.journal.last_verified.clock_locked);
    assert_eq!(coord.journal.last_verified.max_clock_mhz, Some(1550));

    coord.apply_rung(&adapter, &rungs[2], 2_000, 2).unwrap();
    assert_eq!(coord.journal.last_verified.max_clock_mhz, Some(1850));

    coord.apply_rung(&adapter, &rungs[3], 3_000, 3).unwrap();
    assert_eq!(coord.journal.last_verified.power_limit_mw, Some(430_000));
    assert_eq!(coord.journal.last_verified.max_clock_mhz, Some(2160));

    coord.apply_rung(&adapter, &rungs[4], 4_000, 4).unwrap();
    assert_eq!(coord.journal.last_verified.power_limit_mw, Some(500_000));
    assert_eq!(coord.journal.last_verified.max_clock_mhz, Some(2530));
    assert_eq!(coord.journal.baseline, baseline, "Original baseline preserved across all caps");

    // 2. Apply R0 (Release) -> unlocks clocks, keeps power clamped <= baseline
    coord.apply_rung(&adapter, &rungs[0], 5_000, 5).unwrap();
    assert!(!coord.journal.last_verified.clock_locked);
    assert_eq!(coord.journal.last_verified.max_clock_mhz, None);
    assert_eq!(coord.journal.last_verified.power_limit_mw, Some(400_000));

    // 3. Apply R5 (Unlocked) -> unlocks clocks, restores default baseline power
    coord.apply_rung(&adapter, &rungs[5], 6_000, 6).unwrap();
    assert!(!coord.journal.last_verified.clock_locked);
    assert_eq!(coord.journal.last_verified.power_limit_mw, Some(600_000));

    // 4. Driver 1 W rounding tolerance passes (+950 mW)
    writer.rounding_offset_mw.store(950, Ordering::SeqCst);
    coord.apply_rung(&adapter, &rungs[3], 7_000, 7).unwrap();
    assert_eq!(coord.journal.last_verified.power_limit_mw, Some(430_950));
    assert!(coord.journal.last_verified.clock_locked);

    // 5. > 1 W mismatch fails as Ambiguous
    writer.rounding_offset_mw.store(2_500, Ordering::SeqCst);
    let err = coord.apply_rung(&adapter, &rungs[4], 8_000, 8);
    assert!(err.is_err());
    assert_eq!(
        coord.journal.pending.as_ref().unwrap().status,
        JournalOpStatus::Ambiguous
    );

    // Reset offset and restore baseline cleanly
    writer.rounding_offset_mw.store(0, Ordering::SeqCst);
    let clean_writer = MockWriteGate {
        state: Arc::new(Mutex::new(PowerValuesMw {
            power_limit_mw: Some(500_000),
            min_clock_mhz: Some(0),
            max_clock_mhz: Some(2530),
            clock_locked: true,
        })),
        ..Default::default()
    };
    let mut clean_journal =
        RecoveryJournal::new("ps-v3".into(), 900, Some("572.0".into()), adapter.clone(), baseline.clone());
    clean_journal.last_verified = clean_writer.state.lock().unwrap().clone();
    let mut clean_coord = JournalCoordinator::new(clean_writer.clone(), store.clone(), clean_journal);
    assert_eq!(clean_coord.restore_baseline(&adapter), RollbackStatus::Restored);
    assert_eq!(*clean_writer.state.lock().unwrap(), baseline);
    assert_eq!(clean_coord.journal.last_verified, baseline);
    assert!(clean_coord.journal.pending.is_none());

    // 6. Rung exceeding baseline power limit is clamped <= baseline
    let mut over_rung = rungs[5].clone();
    over_rung.intent = RungIntent::Unlocked {
        power_limit_mw: Some(750_000),
    };
    clean_coord.apply_rung(&adapter, &over_rung, 9_000, 1).unwrap();
    assert_eq!(clean_writer.state.lock().unwrap().power_limit_mw, Some(600_000));
}

#[test]
fn phase4_clock_lock_failure_rolls_back_power_and_preserves_baseline() {
    let dir = TempDir::new("phase4_clk_fail");
    let store = dir.store();
    let rungs = derive_rungs(&rtx_5090_caps());
    let adapter = AdapterIdentity {
        uuid: "GPU-5090-UUID".into(),
        pci_bus: Some(PciBusId {
            domain: 0,
            bus: 1,
            device: 0,
            function: 0,
        }),
        adapter_index: 0,
        luid: None,
    };
    let baseline = PowerValuesMw {
        power_limit_mw: Some(600_000),
        min_clock_mhz: None,
        max_clock_mhz: None,
        clock_locked: false,
    };
    let writer = MockWriteGate {
        state: Arc::new(Mutex::new(baseline.clone())),
        ..Default::default()
    };
    writer.fail_next_clock_lock.store(true, Ordering::SeqCst);

    let mut coord = JournalCoordinator::new(
        writer.clone(),
        store,
        RecoveryJournal::new("ps-v3".into(), 901, Some("572.0".into()), adapter.clone(), baseline.clone()),
    );
    let res = coord.apply_rung(&adapter, &rungs[3], 1_000, 1);
    assert!(res.is_err());
    // Power limit must have been rolled back to 600_000 mW and baseline preserved.
    assert_eq!(writer.state.lock().unwrap().power_limit_mw, Some(600_000));
    assert!(!writer.state.lock().unwrap().clock_locked);
    assert_eq!(coord.journal.baseline, baseline);
    assert_eq!(
        coord.journal.pending.as_ref().unwrap().status,
        JournalOpStatus::Failed
    );
}

#[test]
fn phase4_crash_prepared_and_dispatched_recover_and_external_owner_blocks() {
    let dir = TempDir::new("phase4_crash_rec");
    let store = dir.store();
    let rungs = derive_rungs(&rtx_5090_caps());
    let adapter = AdapterIdentity {
        uuid: "GPU-5090-UUID".into(),
        pci_bus: Some(PciBusId {
            domain: 0,
            bus: 1,
            device: 0,
            function: 0,
        }),
        adapter_index: 0,
        luid: None,
    };
    let baseline = PowerValuesMw {
        power_limit_mw: Some(600_000),
        min_clock_mhz: None,
        max_clock_mhz: None,
        clock_locked: false,
    };

    // Crash after Prepared (hardware untouched yet, still at baseline).
    let w_prep = MockWriteGate {
        state: Arc::new(Mutex::new(baseline.clone())),
        ..Default::default()
    };
    let mut j_prep = RecoveryJournal::new("ps-v3".into(), 500, None, adapter.clone(), baseline.clone());
    j_prep.pending = Some(PendingOperation {
        op_id: "prep-1".into(),
        kind: JournalOpKind::SetClockLock,
        requested: PowerValuesMw {
            power_limit_mw: Some(430_000),
            min_clock_mhz: Some(0),
            max_clock_mhz: Some(2160),
            clock_locked: true,
        },
        started_at_ms: 1000,
        status: JournalOpStatus::Prepared,
    });
    let mut c_prep = JournalCoordinator::new(w_prep.clone(), store.clone(), j_prep);
    assert_eq!(c_prep.recover(500, &adapter), RollbackStatus::Restored);
    assert_eq!(*w_prep.state.lock().unwrap(), baseline);

    // Crash after Dispatched (hardware mutated to 430 W + locked clock, NVML doesn't report lock state).
    let w_disp = MockWriteGate {
        state: Arc::new(Mutex::new(PowerValuesMw {
            power_limit_mw: Some(430_000),
            min_clock_mhz: None,
            max_clock_mhz: None,
            clock_locked: false, // simulates NVML lacking locked-clock readback!
        })),
        ..Default::default()
    };
    let mut j_disp = RecoveryJournal::new("ps-v3".into(), 500, None, adapter.clone(), baseline.clone());
    j_disp.pending = Some(PendingOperation {
        op_id: "disp-1".into(),
        kind: JournalOpKind::SetClockLock,
        requested: PowerValuesMw {
            power_limit_mw: Some(430_000),
            min_clock_mhz: Some(0),
            max_clock_mhz: Some(2160),
            clock_locked: true,
        },
        started_at_ms: 2000,
        status: JournalOpStatus::Dispatched,
    });
    let mut c_disp = JournalCoordinator::new(w_disp.clone(), store.clone(), j_disp);
    assert_eq!(c_disp.recover(500, &adapter), RollbackStatus::Restored);
    assert_eq!(*w_disp.state.lock().unwrap(), baseline);
    assert!(w_disp.writes.load(Ordering::SeqCst) >= 2, "Must reset clocks and restore power");

    // Reboot mismatch -> BlockedReboot
    assert!(matches!(
        c_disp.recover(999, &adapter),
        RollbackStatus::BlockedReboot { .. }
    ));

    // Adapter PCI mismatch -> BlockedIdentityMismatch
    let mut wrong_pci = adapter.clone();
    wrong_pci.pci_bus = Some(PciBusId {
        domain: 0,
        bus: 2,
        device: 0,
        function: 0,
    });
    assert!(matches!(
        c_disp.recover(500, &wrong_pci),
        RollbackStatus::BlockedIdentityMismatch { .. }
    ));

    // External tuner change (> 1 W) before apply_rung -> BlockedExternalOwner
    let w_ext = MockWriteGate {
        state: Arc::new(Mutex::new(PowerValuesMw {
            power_limit_mw: Some(540_000),
            min_clock_mhz: None,
            max_clock_mhz: None,
            clock_locked: false,
        })),
        ..Default::default()
    };
    let mut c_ext = JournalCoordinator::new(
        w_ext.clone(),
        store.clone(),
        RecoveryJournal::new("ps-v3".into(), 500, None, adapter.clone(), baseline.clone()),
    );
    let err = c_ext.apply_rung(&adapter, &rungs[2], 3_000, 1);
    assert!(err.is_err());
    assert!(c_ext.journal.external_change_detected);
    assert!(matches!(
        c_ext.journal.rollback_status,
        RollbackStatus::BlockedExternalOwner { .. }
    ));
    assert_eq!(w_ext.writes.load(Ordering::SeqCst), 0);

    // NoWriter never dispatches under apply_rung
    let mut c_no = JournalCoordinator::new(
        NoWriter,
        store,
        RecoveryJournal::new("ps-v3".into(), 500, None, adapter.clone(), baseline),
    );
    assert!(c_no.apply_rung(&adapter, &rungs[3], 1_000, 1).is_err());
}

#[test]
fn phase4_dry_run_governor_and_no_writer_never_write() {
    let caps = rtx_5090_caps();
    let rungs = derive_rungs(&caps);
    let mut cfg = V3Config::default();
    cfg.dry_run = true;
    let mut clf = WorkloadClassifier::new(120);
    let mut gov = AdaptiveGovernor::new(false);
    let mut thermal = V3ThermalGuard::new(ThermalPreset::Balanced76);

    let obs = quiet_obs(1_000, 0);
    let wl = clf.step(&obs, &cfg.game_tiers);
    let d_dry = gov.evaluate(&obs, &wl, &cfg, &rungs, &mut thermal, None);
    assert!(d_dry.is_dry_run);

    // Toggling dry_run off enables live decisions when unlocked.
    cfg.dry_run = false;
    let d_live = gov.evaluate(&obs, &wl, &cfg, &rungs, &mut thermal, None);
    assert!(!d_live.is_dry_run);
}

#[test]
fn v33_smart_transmission_inverse_redline_bounce_back_and_learned_rungs() {
    let caps = rtx_5090_caps();
    let rungs = derive_rungs(&caps);
    let mut cfg = V3Config::default();
    let mut clf = WorkloadClassifier::new(120);
    let mut gov = AdaptiveGovernor::new(false);
    let mut thermal = V3ThermalGuard::new(ThermalPreset::Balanced76);

    // Start at Desktop R1.
    let wd = clf.step(&quiet_obs(0, 0), &cfg.game_tiers);
    let dd = gov.evaluate(&quiet_obs(0, 0), &wd, &cfg, &rungs, &mut thermal, Some(1));
    assert_eq!(dd.effective_rung, 1);

    // Enter new game on 330 Hz at 220 FPS, 49% GPU, 221 W -> snaps immediately to R4 (Calibrating).
    let mut g_start = game_obs(1_000, "cs2.exe", 330, 1, 49.0, 220.0, 195.0, 58.0);
    g_start.gpu_power_mw = Some(221_000);
    let _ = clf.step(&g_start, &cfg.game_tiers);
    g_start.now_ms = 2_200;
    let wg = clf.step(&g_start, &cfg.game_tiers);
    assert_eq!(wg.observed_kind, WorkloadKind::Game);
    assert_eq!(wg.suggested_game_tier, Some(ResolvedGameTier::Smooth));

    let d_enter = gov.evaluate(&g_start, &wg, &cfg, &rungs, &mut thermal, Some(1));
    assert_eq!(d_enter.effective_rung, 4);
    assert_eq!(d_enter.phase, GovernorPhase::Calibrating);

    // Case B (CPU-bound excess power at R4): stays steady for 10s calibrating confirm -> steps down to R3!
    let mut g_hold = g_start.clone();
    g_hold.now_ms = 5_000;
    let d_wait = gov.evaluate(&g_hold, &wg, &cfg, &rungs, &mut thermal, Some(4));
    assert_eq!(d_wait.effective_rung, 4);
    assert_eq!(d_wait.phase, GovernorPhase::Downshifting);

    g_hold.now_ms = 12_500;
    let d_down = gov.evaluate(&g_hold, &wg, &cfg, &rungs, &mut thermal, Some(4));
    assert_eq!(d_down.effective_rung, 3, "Inverse redline Case B should step R4 -> R3");
    assert!(d_down.reason.contains("221 W"));

    // Bounce-back guard: FPS drops >6% (220 -> 198 = -10%) within 10s -> bounces back to R4 and learns R4!
    let mut g_drop = g_start.clone();
    g_drop.now_ms = 15_000;
    g_drop.fps_p50 = Some(198.0);
    g_drop.fps_low_p99 = Some(170.0);
    let d_bounce = gov.evaluate(&g_drop, &wg, &cfg, &rungs, &mut thermal, Some(3));
    assert_eq!(d_bounce.effective_rung, 4);
    assert_eq!(d_bounce.phase, GovernorPhase::Upshifting);
    assert_eq!(d_bounce.learned_rung_update, Some(("cs2.exe".into(), 4)));

    // Re-entering a game with learned gear R3 snaps directly to R3 in Cruising phase!
    cfg.learned_game_rungs.insert("cs2.exe".into(), 3);
    assert_eq!(cfg.lookup_learned_rung("CS2.EXE"), Some(3));
    let mut gov2 = AdaptiveGovernor::new(false);
    let d_learned = gov2.evaluate(&g_start, &wg, &cfg, &rungs, &mut thermal, Some(1));
    assert_eq!(d_learned.effective_rung, 3);
    assert_eq!(d_learned.phase, GovernorPhase::Cruising);

    // Invalid learned rung values outside 2..=5 are ignored.
    cfg.learned_game_rungs.insert("bad.exe".into(), 1);
    assert_eq!(cfg.lookup_learned_rung("bad.exe"), None);
}

#[test]
fn v33_inverse_redline_case_a_and_calibration_completion() {
    let caps = rtx_5090_caps();
    let rungs = derive_rungs(&caps);
    let cfg = V3Config::default();
    let mut clf = WorkloadClassifier::new(120);
    let mut gov = AdaptiveGovernor::new(false);
    let mut thermal = V3ThermalGuard::new(ThermalPreset::Balanced76);

    // Game hitting 165 Hz ceiling with headroom (165 FPS p50, 150 low, 72% GPU, 240 W).
    let mut g = game_obs(0, "hades2.exe", 165, 1, 72.0, 165.0, 150.0, 56.0);
    g.gpu_power_mw = Some(240_000);
    let _ = clf.step(&g, &cfg.game_tiers);
    g.now_ms = 1_200;
    let wg = clf.step(&g, &cfg.game_tiers);
    let d0 = gov.evaluate(&g, &wg, &cfg, &rungs, &mut thermal, Some(1));
    assert_eq!(d0.effective_rung, 4);
    assert_eq!(d0.phase, GovernorPhase::Calibrating);

    // Step down R4 -> R3 after 10s calibrating confirm.
    g.now_ms = 11_500;
    let d1 = gov.evaluate(&g, &wg, &cfg, &rungs, &mut thermal, Some(4));
    assert_eq!(d1.effective_rung, 3);

    // Step down R3 -> R2 after another 10s confirm (11_500 starts timer at next tick).
    g.now_ms = 12_000;
    let _ = gov.evaluate(&g, &wg, &cfg, &rungs, &mut thermal, Some(3));
    g.now_ms = 22_500;
    let d2 = gov.evaluate(&g, &wg, &cfg, &rungs, &mut thermal, Some(3));
    assert_eq!(d2.effective_rung, 2);

    // After settling >= 10s at gear floor R2 (>= 15s session), exits calibrating -> Cruising & learns R2!
    g.now_ms = 33_000;
    let d3 = gov.evaluate(&g, &wg, &cfg, &rungs, &mut thermal, Some(2));
    assert_eq!(d3.effective_rung, 2);
    assert_eq!(d3.phase, GovernorPhase::Cruising);
    assert_eq!(d3.learned_rung_update, Some(("hades2.exe".into(), 2)));
}

#[test]
fn v33_alt_tab_focus_grace_recovery_and_stretched_windowed_detection() {
    let mut clf = WorkloadClassifier::new(120);
    let tiers = BTreeMap::new();

    // Windowed / stretched game (is_fullscreen_candidate = false) detected via fg_3d >= 35%!
    let mut stretched = game_obs(0, "cs2.exe", 330, 1, 45.0, 0.0, 0.0, 58.0);
    stretched.foreground.is_fullscreen_candidate = false;
    stretched.fps_quality = FpsQuality::Unavailable;
    stretched.fps_p50 = None;
    let _ = clf.step(&stretched, &tiers);
    stretched.now_ms = 1_100;
    let w_in = clf.step(&stretched, &tiers);
    assert_eq!(w_in.observed_kind, WorkloadKind::Game);

    // Alt+Tab out -> enters focus grace.
    let mut alt_tab = quiet_obs(2_000, 0);
    let w_grace = clf.step(&alt_tab, &tiers);
    assert_eq!(w_grace.observed_kind, WorkloadKind::Game);
    assert!(w_grace.in_focus_grace);

    // Return to cs2.exe BEFORE load/FPS refreshes on that exact tick -> immediately clears grace!
    let mut returned_no_load = game_obs(3_000, "cs2.exe", 330, 1, 5.0, 0.0, 0.0, 55.0);
    returned_no_load.fps_quality = FpsQuality::Unavailable;
    returned_no_load.fps_p50 = None;
    returned_no_load.fg_3d_pct = Some(2.0);
    let w_back = clf.step(&returned_no_load, &tiers);
    assert_eq!(w_back.observed_kind, WorkloadKind::Game);
    assert!(!w_back.in_focus_grace);
    assert!(w_back.focus_lost_since_ms.is_none());

    // Let grace expire completely (> 8s away), then return to SAME running game process -> 0 ms re-entry!
    alt_tab.now_ms = 4_000;
    let _ = clf.step(&alt_tab, &tiers);
    alt_tab.now_ms = 12_500;
    assert_eq!(clf.step(&alt_tab, &tiers).observed_kind, WorkloadKind::Desktop);

    stretched.now_ms = 13_000;
    let w_reenter = clf.step(&stretched, &tiers);
    assert_eq!(w_reenter.observed_kind, WorkloadKind::Game, "Same running game process should re-enter in 0 ms");
}

#[test]
fn v33_missing_fps_and_freeze_at_entry_never_trap_at_r1() {
    let caps = rtx_5090_caps();
    let rungs = derive_rungs(&caps);
    let cfg = V3Config::default();
    let mut clf = WorkloadClassifier::new(120);
    let mut gov = AdaptiveGovernor::new(false);
    let mut thermal = V3ThermalGuard::new(ThermalPreset::Balanced76);

    // Desktop R1 first.
    let wd = clf.step(&quiet_obs(0, 0), &cfg.game_tiers);
    let dd = gov.evaluate(&quiet_obs(0, 0), &wd, &cfg, &rungs, &mut thermal, Some(1));
    assert_eq!(dd.effective_rung, 1);

    // Enter game while FPS is Warming and GPU load is low (20% menu screen).
    let mut menu = game_obs(1_000, "eldenring.exe", 165, 1, 20.0, 0.0, 0.0, 50.0);
    menu.fps_quality = FpsQuality::Warming;
    menu.fps_p50 = None;
    let _ = clf.step(&menu, &cfg.game_tiers);
    menu.now_ms = 2_200;
    let wg = clf.step(&menu, &cfg.game_tiers);
    assert_eq!(wg.observed_kind, WorkloadKind::Game);

    let d_menu = gov.evaluate(&menu, &wg, &cfg, &rungs, &mut thermal, Some(1));
    assert_eq!(d_menu.effective_rung, 4, "Must hold initial game rung R4 even when frozen/warming!");
    assert_eq!(d_menu.phase, GovernorPhase::Calibrating);
    assert!(d_menu.is_frozen);
    assert!(d_menu.learned_rung_update.is_none());
}

#[test]
fn v33_upshift_gate_60pct_and_2500ms_confirm() {
    let caps = rtx_5090_caps();
    let rungs = derive_rungs(&caps);
    let mut cfg = V3Config::default();
    cfg.learned_game_rungs.insert("cyberpunk.exe".into(), 2);
    let mut clf = WorkloadClassifier::new(120);
    let mut gov = AdaptiveGovernor::new(false);
    let mut thermal = V3ThermalGuard::new(ThermalPreset::Balanced76);

    // Enter learned R2 game at 65% GPU (above new 60% gate, below old 80% gate!) and low FPS.
    let mut g = game_obs(0, "cyberpunk.exe", 165, 1, 65.0, 110.0, 90.0, 62.0);
    let _ = clf.step(&g, &cfg.game_tiers);
    g.now_ms = 1_100;
    let wg = clf.step(&g, &cfg.game_tiers);
    let d0 = gov.evaluate(&g, &wg, &cfg, &rungs, &mut thermal, Some(2));
    assert_eq!(d0.effective_rung, 2);
    assert_eq!(d0.phase, GovernorPhase::Upshifting);

    // After 2500 ms confirm -> upshifts R2 -> R3!
    g.now_ms = 3_700;
    let d1 = gov.evaluate(&g, &wg, &cfg, &rungs, &mut thermal, Some(2));
    assert_eq!(d1.effective_rung, 3);
}

#[test]
fn v33_config_backward_compat_without_learned_game_rungs() {
    let dir = TempDir::new("v33_compat");
    let p = dir.path.join("v3-config.json");
    fs::write(&p, r#"{"schemaVersion": 3, "dryRun": false}"#).unwrap();
    let (cfg, warn) = load_v3_config(&p);
    assert!(warn.is_none());
    assert!(cfg.learned_game_rungs.is_empty());
}

#[test]
fn v35_config_backward_compat_and_new_fields_roundtrip() {
    let dir = TempDir::new("v35_compat");
    let store = dir.store();
    let p = v3_config_path(&store);
    fs::create_dir_all(store.root()).unwrap();
    fs::write(&p, r#"{"schemaVersion": 3, "dryRun": false}"#).unwrap();
    let (cfg, warn) = load_v3_config(&p);
    assert!(warn.is_none());
    assert!(cfg.gear_shift_toast);
    assert_eq!(cfg.ignored_update_version, None);
    assert_eq!(cfg.update_remind_hours, 4);

    // Invalid remind hours falls back to 4.
    fs::write(
        &p,
        r#"{"schemaVersion": 3, "updateRemindHours": 99}"#,
    )
    .unwrap();
    let (cfg_bad, warn_bad) = load_v3_config(&p);
    assert!(warn_bad.is_none());
    assert_eq!(cfg_bad.update_remind_hours, 4);

    // Roundtrip custom values.
    let mut custom = V3Config::default();
    custom.gear_shift_toast = false;
    custom.ignored_update_version = Some("3.6.0".into());
    custom.update_remind_hours = 12;
    save_v3_config(&store, &custom).unwrap();
    let (loaded, warn2) = load_v3_config(&p);
    assert!(warn2.is_none());
    assert!(!loaded.gear_shift_toast);
    assert_eq!(loaded.ignored_update_version.as_deref(), Some("3.6.0"));
    assert_eq!(loaded.update_remind_hours, 12);
}

#[test]
fn v35_nvml_compute_bg_ai_detection_gears_and_precedence() {
    let caps = rtx_5090_caps();
    let rungs = derive_rungs(&caps);
    let mut cfg = V3Config::default();
    let mut clf = WorkloadClassifier::new(120);
    let mut gov = AdaptiveGovernor::new(false);
    let mut thermal = V3ThermalGuard::new(ThermalPreset::Balanced76);

    // Unfocused browser in foreground, Ollama CUDA running in background via NVML.
    let mut bg = quiet_obs(0, 0);
    bg.foreground.exe = Some("chrome.exe".into());
    bg.nvml_compute_procs = Some(1);
    bg.nvml_compute_vram_mb = Some(8_192);
    bg.gpu_util_pct = Some(28.0);
    bg.gpu_mem_util_pct = Some(42.0);
    let _ = clf.step(&bg, &cfg.game_tiers);

    // After 1_000 ms (new AI_ENTER_MS), enters LocalAi!
    bg.now_ms = 1_000;
    let w_ai = clf.step(&bg, &cfg.game_tiers);
    assert_eq!(w_ai.observed_kind, WorkloadKind::LocalAi);
    assert_eq!(w_ai.label, "Local AI (Background)");

    // Efficiency -> R4, Cruising
    cfg.ai_mode = AiMode::Efficiency;
    let d_eff = gov.evaluate(&bg, &w_ai, &cfg, &rungs, &mut thermal, Some(1));
    assert_eq!(d_eff.effective_rung, 4);
    assert_eq!(d_eff.phase, GovernorPhase::Cruising);

    // Max -> R5, Cruising
    cfg.ai_mode = AiMode::Max;
    let d_max = gov.evaluate(&bg, &w_ai, &cfg, &rungs, &mut thermal, Some(4));
    assert_eq!(d_max.effective_rung, 5);
    assert_eq!(d_max.phase, GovernorPhase::Cruising);

    // Whisper -> R2, Cruising
    cfg.ai_mode = AiMode::Whisper;
    let d_wh = gov.evaluate(&bg, &w_ai, &cfg, &rungs, &mut thermal, Some(5));
    assert_eq!(d_wh.effective_rung, 2);
    assert_eq!(d_wh.phase, GovernorPhase::Cruising);

    // Hard ThermalGuard precedence over AI Max R5!
    cfg.ai_mode = AiMode::Max;
    bg.now_ms = 2_000;
    bg.gpu_temp_c = Some(83.0);
    let d_hot = gov.evaluate(&bg, &w_ai, &cfg, &rungs, &mut thermal, Some(5));
    assert!(d_hot.is_clamped);
    assert_eq!(d_hot.phase, GovernorPhase::ThermalLimit);
    assert!(d_hot.effective_rung < 5);

    // Active foreground Game preempts background Local AI!
    let mut g = game_obs(3_000, "cs2.exe", 240, 1, 80.0, 220.0, 190.0, 62.0);
    g.nvml_compute_procs = Some(1);
    g.nvml_compute_vram_mb = Some(8_192);
    let _ = clf.step(&g, &cfg.game_tiers);
    g.now_ms = 4_200;
    let w_game = clf.step(&g, &cfg.game_tiers);
    assert_eq!(w_game.observed_kind, WorkloadKind::Game);
}

#[test]
fn v35_amd_wddm_bg_ai_detection_via_pid_vram_compute_and_3d() {
    let tiers = BTreeMap::new();

    // Case 1: AMD ROCm/HIP background compute >= 12%
    let mut clf1 = WorkloadClassifier::new(120);
    let mut obs1 = quiet_obs(0, 0);
    obs1.foreground.exe = Some("code.exe".into());
    obs1.bg_ai_process = Some("ollama_llama_server.exe".into());
    obs1.bg_ai_compute_pct = Some(14.0);
    obs1.bg_ai_vram_mb = Some(600);
    let _ = clf1.step(&obs1, &tiers);
    obs1.now_ms = 1_000;
    let w1 = clf1.step(&obs1, &tiers);
    assert_eq!(w1.observed_kind, WorkloadKind::LocalAi);
    assert_eq!(w1.label, "Local AI · ollama_llama_server.exe");

    // Case 2: Vulkan / DirectML background 3D >= 15%
    let mut clf2 = WorkloadClassifier::new(120);
    let mut obs2 = quiet_obs(0, 0);
    obs2.foreground.exe = Some("explorer.exe".into());
    obs2.bg_ai_process = Some("llama-server.exe".into());
    obs2.bg_ai_3d_pct = Some(22.0);
    let _ = clf2.step(&obs2, &tiers);
    obs2.now_ms = 1_000;
    let w2 = clf2.step(&obs2, &tiers);
    assert_eq!(w2.observed_kind, WorkloadKind::LocalAi);
    assert_eq!(w2.label, "Local AI · llama-server.exe");

    // Case 3: Large VRAM >= 1024 MB + gpu_util >= 15%
    let mut clf3 = WorkloadClassifier::new(120);
    let mut obs3 = quiet_obs(0, 0);
    obs3.foreground.exe = Some("msedge.exe".into());
    obs3.bg_ai_process = Some("comfyui.exe".into());
    obs3.bg_ai_vram_mb = Some(4_096);
    obs3.gpu_util_pct = Some(30.0);
    let _ = clf3.step(&obs3, &tiers);
    obs3.now_ms = 1_000;
    let w3 = clf3.step(&obs3, &tiers);
    assert_eq!(w3.observed_kind, WorkloadKind::LocalAi);
    assert_eq!(w3.label, "Local AI · comfyui.exe");
}

#[test]
fn v35_idle_model_sitting_in_vram_stays_on_desktop_r1() {
    let caps = rtx_5090_caps();
    let rungs = derive_rungs(&caps);
    let cfg = V3Config::default();
    let mut clf = WorkloadClassifier::new(120);
    let mut gov = AdaptiveGovernor::new(false);
    let mut thermal = V3ThermalGuard::new(ThermalPreset::Balanced76);

    let mut idle_model = quiet_obs(0, 0);
    idle_model.foreground.exe = Some("ollama.exe".into());
    idle_model.fg_vram_mb = Some(16_384);
    idle_model.nvml_compute_procs = Some(1);
    idle_model.nvml_compute_vram_mb = Some(16_384);
    idle_model.bg_ai_process = Some("ollama.exe".into());
    idle_model.bg_ai_vram_mb = Some(16_384);
    idle_model.gpu_util_pct = Some(2.0);
    idle_model.gpu_mem_util_pct = Some(1.0);
    idle_model.bg_ai_compute_pct = Some(0.0);
    idle_model.bg_ai_3d_pct = Some(0.0);
    idle_model.total_compute_pct = Some(0.0);

    let _ = clf.step(&idle_model, &cfg.game_tiers);
    idle_model.now_ms = 5_000;
    let w = clf.step(&idle_model, &cfg.game_tiers);
    assert_eq!(w.observed_kind, WorkloadKind::Desktop);
    let d = gov.evaluate(&idle_model, &w, &cfg, &rungs, &mut thermal, Some(1));
    assert_eq!(d.effective_rung, 1);
}

#[test]
fn v36_card_derived_thermal_thresholds_and_backward_compat() {
    use ps_core::ThermalThresholds;

    // RTX 3080 Ti (target 83°C / slowdown 93°C)
    assert_eq!(
        ThermalPreset::Cool72.resolve_thresholds(Some(83.0), Some(93.0)),
        Some(ThermalThresholds {
            r4_c: 76.0,
            r3_c: 79.0,
            r2_c: 82.0,
            r1_c: 85.0,
        })
    );
    assert_eq!(
        ThermalPreset::Balanced76.resolve_thresholds(Some(83.0), Some(93.0)),
        Some(ThermalThresholds {
            r4_c: 80.0,
            r3_c: 83.0,
            r2_c: 86.0,
            r1_c: 89.0,
        })
    );
    assert_eq!(
        ThermalPreset::High80.resolve_thresholds(Some(83.0), Some(93.0)),
        Some(ThermalThresholds {
            r4_c: 83.0,
            r3_c: 86.0,
            r2_c: 89.0,
            r1_c: 91.0,
        })
    );

    // Laptop GPU (target 87°C / slowdown 97°C)
    assert_eq!(
        ThermalPreset::Cool72.resolve_thresholds(Some(87.0), Some(97.0)),
        Some(ThermalThresholds {
            r4_c: 80.0,
            r3_c: 83.0,
            r2_c: 86.0,
            r1_c: 89.0,
        })
    );
    assert_eq!(
        ThermalPreset::Balanced76.resolve_thresholds(Some(87.0), Some(97.0)),
        Some(ThermalThresholds {
            r4_c: 84.0,
            r3_c: 87.0,
            r2_c: 90.0,
            r1_c: 93.0,
        })
    );
    assert_eq!(
        ThermalPreset::High80.resolve_thresholds(Some(87.0), Some(97.0)),
        Some(ThermalThresholds {
            r4_c: 87.0,
            r3_c: 90.0,
            r2_c: 93.0,
            r1_c: 95.0,
        })
    );

    // Fallback when hardware thresholds are unavailable (defaults to 83 / 93)
    assert_eq!(
        ThermalPreset::Balanced76.resolve_thresholds(None, None),
        ThermalPreset::Balanced76.resolve_thresholds(Some(83.0), Some(93.0))
    );

    // Open disables software thermal clamping
    assert_eq!(ThermalPreset::Open.resolve_thresholds(Some(83.0), Some(93.0)), None);
    assert_eq!(ThermalPreset::Open.resolve_thresholds(None, None), None);

    // Serde names preserved + Open serialized as "open"
    assert_eq!(serde_json::to_string(&ThermalPreset::Cool72).unwrap(), r#""cool72""#);
    assert_eq!(serde_json::to_string(&ThermalPreset::Balanced76).unwrap(), r#""balanced76""#);
    assert_eq!(serde_json::to_string(&ThermalPreset::High80).unwrap(), r#""high80""#);
    assert_eq!(serde_json::to_string(&ThermalPreset::Open).unwrap(), r#""open""#);

    // Backward-compatible DeviceCapabilities deserialization without thermal fields
    let raw_caps = r#"{
        "vendor": "nvidia",
        "name": "Test GPU",
        "uuid": "GPU-1",
        "index": 0,
        "pciBus": null,
        "adapterLuid": null,
        "driverGeneration": null,
        "isLaptopOrIntegrated": false,
        "minPowerMw": 100000,
        "defaultPowerMw": 300000,
        "maxPowerMw": 350000,
        "currentPowerLimitMw": 300000,
        "minClockMhz": 210,
        "maxClockMhz": 2100,
        "vramTotalMb": 12288,
        "canQueryTemp": true,
        "canQueryPower": true,
        "canQueryClock": true,
        "canQueryUtil": true,
        "canQueryPstate": true,
        "canSetPowerLimit": false,
        "canLockClocks": false
    }"#;
    let parsed: DeviceCapabilities = serde_json::from_str(raw_caps).unwrap();
    assert_eq!(parsed.thermal_target_c, None);
    assert_eq!(parsed.thermal_slowdown_c, None);
}

#[test]
fn v36_four_step_thermal_ladder_tighten_and_hysteresis_relax() {
    let caps = rtx_5090_caps();
    let rungs = derive_rungs(&caps);
    let mut thermal = V3ThermalGuard::new(ThermalPreset::Balanced76);
    thermal.set_gpu_thermal_limits(Some(83.0), Some(93.0)); // 80 / 83 / 86 / 89

    let mut obs = quiet_obs(0, 0);
    obs.gpu_temp_c = Some(79.0);
    thermal.update(&obs);
    assert_eq!(thermal.active_ceiling_rung(), None);

    // 80°C clamps R5 -> R4 first (NOT R3!)
    obs.now_ms = 1_000;
    obs.gpu_temp_c = Some(80.0);
    thermal.update(&obs);
    assert_eq!(thermal.active_ceiling_rung(), Some(4));
    assert_eq!(thermal.constrain(5, 1_000, &rungs, 5).rung, 4);

    // Tighten step by step: R4 -> R3 (83) -> R2 (86) -> R1 (89)
    obs.now_ms = 2_000;
    obs.gpu_temp_c = Some(83.0);
    thermal.update(&obs);
    assert_eq!(thermal.active_ceiling_rung(), Some(3));

    obs.now_ms = 3_000;
    obs.gpu_temp_c = Some(86.0);
    thermal.update(&obs);
    assert_eq!(thermal.active_ceiling_rung(), Some(2));

    obs.now_ms = 4_000;
    obs.gpu_temp_c = Some(89.0);
    thermal.update(&obs);
    assert_eq!(thermal.active_ceiling_rung(), Some(1));

    // Drop well below all thresholds: must relax ONE rung at a time after 15_000 ms each!
    obs.now_ms = 10_000;
    obs.gpu_temp_c = Some(70.0);
    thermal.update(&obs);
    assert_eq!(thermal.active_ceiling_rung(), Some(1));

    // Before 15s cooldown -> still R1
    obs.now_ms = 24_000;
    thermal.update(&obs);
    assert_eq!(thermal.active_ceiling_rung(), Some(1));

    // At 15s -> R2
    obs.now_ms = 25_000;
    thermal.update(&obs);
    assert_eq!(thermal.active_ceiling_rung(), Some(2));

    // Next 15s window -> R3
    obs.now_ms = 26_000;
    thermal.update(&obs);
    obs.now_ms = 41_000;
    thermal.update(&obs);
    assert_eq!(thermal.active_ceiling_rung(), Some(3));

    // Next 15s window -> R4
    obs.now_ms = 42_000;
    thermal.update(&obs);
    obs.now_ms = 57_000;
    thermal.update(&obs);
    assert_eq!(thermal.active_ceiling_rung(), Some(4));

    // Next 15s window -> None
    obs.now_ms = 58_000;
    thermal.update(&obs);
    obs.now_ms = 73_000;
    thermal.update(&obs);
    assert_eq!(thermal.active_ceiling_rung(), None);

    // Preset switch between Cool/Balanced/High preserves heat history; switching to Open clears ceiling
    obs.now_ms = 74_000;
    obs.gpu_temp_c = Some(84.0);
    thermal.update(&obs);
    assert_eq!(thermal.active_ceiling_rung(), Some(3));
    thermal.set_preset(ThermalPreset::Cool72);
    assert_eq!(thermal.active_ceiling_rung(), Some(3));
    assert_eq!(thermal.peak_temp_c(), Some(89.0));

    thermal.set_preset(ThermalPreset::Open);
    assert_eq!(thermal.active_ceiling_rung(), None);
    assert_eq!(thermal.peak_temp_c(), Some(89.0));
}

#[test]
fn v36_open_mode_never_clamps_or_blocks_stale_while_governor_still_downshifts() {
    let caps = rtx_5090_caps();
    let rungs = derive_rungs(&caps);
    let mut cfg = V3Config::default();
    cfg.thermal_preset = ThermalPreset::Open;

    let mut clf = WorkloadClassifier::new(120);
    let mut gov = AdaptiveGovernor::new(false);
    let mut thermal = V3ThermalGuard::new(ThermalPreset::Open);
    thermal.set_gpu_thermal_limits(Some(83.0), Some(93.0));

    // Hot 88°C in Open mode: R5 is NOT clamped!
    let mut hot_game = game_obs(0, "hades2.exe", 165, 1, 72.0, 165.0, 150.0, 88.0);
    hot_game.gpu_power_mw = Some(240_000);
    let _ = clf.step(&hot_game, &cfg.game_tiers);
    hot_game.now_ms = 1_200;
    let wg = clf.step(&hot_game, &cfg.game_tiers);

    let d_manual = {
        gov.select_manual_rung(5);
        gov.evaluate(&hot_game, &wg, &cfg, &rungs, &mut thermal, Some(5))
    };
    assert_eq!(d_manual.effective_rung, 5);
    assert!(!d_manual.is_clamped);
    assert_eq!(d_manual.ceiling_rung, None);

    // Stale temp in Open mode does NOT block R5 or R0 release!
    let mut stale = hot_game.clone();
    stale.now_ms = 25_000;
    stale.gpu_temp_c = None;
    stale.gpu_temp_quality = SignalQuality::Stale;
    thermal.update(&stale);
    let c_stale_r5 = thermal.constrain(5, 25_000, &rungs, 2);
    assert_eq!(c_stale_r5.rung, 5);
    assert!(!c_stale_r5.protection_unavailable);
    assert!(!c_stale_r5.clamped_by_thermal);
    let c_stale_r0 = thermal.constrain(0, 25_000, &rungs, 2);
    assert_eq!(c_stale_r0.rung, 0);
    assert!(!c_stale_r0.thermal_blocked_release);

    // Switch back to Auto in Open mode: AdaptiveGovernor STILL downshifts when FPS cap has headroom!
    let mut gov2 = AdaptiveGovernor::new(false);
    let mut g = game_obs(0, "hades2.exe", 165, 1, 72.0, 165.0, 150.0, 88.0);
    g.gpu_power_mw = Some(240_000);
    let mut clf2 = WorkloadClassifier::new(120);
    let _ = clf2.step(&g, &cfg.game_tiers);
    g.now_ms = 1_200;
    let wg2 = clf2.step(&g, &cfg.game_tiers);
    let d0 = gov2.evaluate(&g, &wg2, &cfg, &rungs, &mut thermal, Some(1));
    assert_eq!(d0.effective_rung, 4);
    assert!(!d0.is_clamped);
    g.now_ms = 11_500;
    let d1 = gov2.evaluate(&g, &wg2, &cfg, &rungs, &mut thermal, Some(4));
    assert_eq!(d1.effective_rung, 3, "Open mode must still allow automatic downshifting");
}

#[test]
fn v36_force_shutdown_restore_unconditionally_unlocks_and_protects_external_oc() {
    let dir = TempDir::new("v36_force_shutdown");
    let store = dir.store();
    let adapter = AdapterIdentity {
        uuid: "GPU-5090-UUID".into(),
        pci_bus: Some(PciBusId {
            domain: 0,
            bus: 1,
            device: 0,
            function: 0,
        }),
        adapter_index: 0,
        luid: None,
    };
    let baseline = PowerValuesMw {
        power_limit_mw: Some(350_000),
        min_clock_mhz: None,
        max_clock_mhz: None,
        clock_locked: false,
    };

    // Case 1: last_verified == baseline, external_change_detected == true, live power lowered & clocks locked
    let writer1 = MockWriteGate {
        state: Arc::new(Mutex::new(PowerValuesMw {
            power_limit_mw: Some(250_000),
            min_clock_mhz: Some(0),
            max_clock_mhz: Some(1500),
            clock_locked: true,
        })),
        ..Default::default()
    };
    let mut j1 = RecoveryJournal::new("ps-v3".into(), 100, None, adapter.clone(), baseline.clone());
    j1.external_change_detected = true;
    let mut c1 = JournalCoordinator::new(writer1.clone(), store.clone(), j1);
    assert_eq!(c1.force_shutdown_restore(&adapter), RollbackStatus::Restored);
    assert!(!writer1.state.lock().unwrap().clock_locked);
    assert_eq!(writer1.state.lock().unwrap().power_limit_mw, Some(350_000));
    assert!(writer1.writes.load(Ordering::SeqCst) >= 2);

    // Case 2: External OC > baseline that we never wrote -> clocks unlocked, OC NOT clobbered
    let writer2 = MockWriteGate {
        state: Arc::new(Mutex::new(PowerValuesMw {
            power_limit_mw: Some(400_000),
            min_clock_mhz: Some(0),
            max_clock_mhz: Some(1800),
            clock_locked: true,
        })),
        ..Default::default()
    };
    let j2 = RecoveryJournal::new("ps-v3".into(), 100, None, adapter.clone(), baseline.clone());
    let mut c2 = JournalCoordinator::new(writer2.clone(), store.clone(), j2);
    assert_eq!(c2.force_shutdown_restore(&adapter), RollbackStatus::Clean);
    assert!(!writer2.state.lock().unwrap().clock_locked);
    assert_eq!(writer2.state.lock().unwrap().power_limit_mw, Some(400_000));
}

#[test]
fn v361_classifier_stays_in_game_when_pdh_skipped_and_exits_on_alt_tab() {
    let cfg = V3Config::default();

    // Case 1: Elevated (with qualified ETW FPS) + PDH skipped in quiet mode
    let mut clf_elev = WorkloadClassifier::new(120);
    let mut g0 = game_obs(0, "cs2.exe", 240, 1, 70.0, 260.0, 210.0, 62.0);
    let _ = clf_elev.step(&g0, &cfg.game_tiers);
    g0.now_ms = 1_200;
    let w_enter = clf_elev.step(&g0, &cfg.game_tiers);
    assert_eq!(w_enter.observed_kind, WorkloadKind::Game);

    let mut quiet_elev = g0.clone();
    quiet_elev.now_ms = 5_200;
    quiet_elev.pdh_quality = SignalQuality::Unavailable;
    quiet_elev.fg_3d_pct = None;
    quiet_elev.total_3d_pct = None;
    quiet_elev.fg_compute_pct = None;
    quiet_elev.total_compute_pct = None;
    let w_quiet_elev = clf_elev.step(&quiet_elev, &cfg.game_tiers);
    assert_eq!(w_quiet_elev.observed_kind, WorkloadKind::Game);
    assert!(!w_quiet_elev.in_focus_grace);

    // Alt+Tab to desktop app -> enters focus grace and exits to Desktop after 8s
    let mut alt_tab = quiet_obs(6_000, 0);
    alt_tab.foreground = ForegroundContext {
        pid: Some(9999),
        process_start_time_100ns: Some(99999),
        exe: Some("explorer.exe".into()),
        is_fullscreen_candidate: false,
        ..Default::default()
    };
    let w_grace = clf_elev.step(&alt_tab, &cfg.game_tiers);
    assert!(w_grace.in_focus_grace);
    alt_tab.now_ms = 14_500;
    let w_exit = clf_elev.step(&alt_tab, &cfg.game_tiers);
    assert_eq!(w_exit.observed_kind, WorkloadKind::Desktop);

    // Case 2: Unelevated (no ETW FPS, GPU util / fullscreen only) + PDH skipped
    let mut clf_unelev = WorkloadClassifier::new(120);
    let mut u0 = game_obs(0, "cs2.exe", 240, 1, 70.0, 260.0, 210.0, 62.0);
    u0.fps_quality = FpsQuality::Unavailable;
    u0.fps_p50 = None;
    u0.fps_low_p99 = None;
    let _ = clf_unelev.step(&u0, &cfg.game_tiers);
    u0.now_ms = 1_200;
    assert_eq!(clf_unelev.step(&u0, &cfg.game_tiers).observed_kind, WorkloadKind::Game);

    let mut quiet_unelev = u0.clone();
    quiet_unelev.now_ms = 5_200;
    quiet_unelev.pdh_quality = SignalQuality::Unavailable;
    quiet_unelev.fg_3d_pct = None;
    quiet_unelev.total_3d_pct = None;
    quiet_unelev.fg_compute_pct = None;
    quiet_unelev.total_compute_pct = None;
    quiet_unelev.gpu_util_pct = Some(45.0);
    let w_quiet_unelev = clf_unelev.step(&quiet_unelev, &cfg.game_tiers);
    assert_eq!(w_quiet_unelev.observed_kind, WorkloadKind::Game);
    assert!(!w_quiet_unelev.in_focus_grace);

    // Case 3: Missing session_key fallback — still stays in Game via has_game_load when
    // PDH is Unavailable and the same PID remains focused with GPU util >= 15%.
    let mut quiet_no_fps_no_fs = quiet_unelev.clone();
    quiet_no_fps_no_fs.now_ms = 9_200;
    quiet_no_fps_no_fs.foreground.is_fullscreen_candidate = false;
    let w_still = clf_unelev.step(&quiet_no_fps_no_fs, &cfg.game_tiers);
    assert_eq!(w_still.observed_kind, WorkloadKind::Game);
    assert!(!w_still.in_focus_grace);

    // Alt+Tab out of unelevated session exits cleanly to Desktop after grace.
    let mut alt_tab2 = quiet_obs(10_000, 0);
    alt_tab2.foreground = ForegroundContext {
        pid: Some(7777),
        process_start_time_100ns: Some(77777),
        exe: Some("code.exe".into()),
        is_fullscreen_candidate: false,
        ..Default::default()
    };
    assert!(clf_unelev.step(&alt_tab2, &cfg.game_tiers).in_focus_grace);
    alt_tab2.now_ms = 18_500;
    assert_eq!(clf_unelev.step(&alt_tab2, &cfg.game_tiers).observed_kind, WorkloadKind::Desktop);
}

#[test]
fn v361_governor_adapts_under_4s_cruising_cadence_with_zero_pdh() {
    let caps = rtx_5090_caps();
    let rungs = derive_rungs(&caps);
    let cfg = V3Config::default();
    let mut clf = WorkloadClassifier::new(120);
    let mut gov = AdaptiveGovernor::new(false);
    let mut thermal = V3ThermalGuard::new(ThermalPreset::Balanced76);

    // Enter game (165 Hz, target ~156.75 FPS, headroom >= 161.7 FPS / low >= 145.2 FPS).
    let mut g = game_obs(0, "testgame.exe", 165, 1, 70.0, 158.0, 148.0, 58.0);
    let _ = clf.step(&g, &cfg.game_tiers);
    g.now_ms = 2_000;
    let wg = clf.step(&g, &cfg.game_tiers);
    assert_eq!(wg.observed_kind, WorkloadKind::Game);

    let d_enter = gov.evaluate(&g, &wg, &cfg, &rungs, &mut thermal, Some(1));
    assert_eq!(d_enter.effective_rung, 4);
    assert_eq!(d_enter.phase, GovernorPhase::Calibrating);

    // Strip PDH completely for the rest of the session (quiet game mode).
    g.pdh_quality = SignalQuality::Unavailable;
    g.fg_3d_pct = None;
    g.total_3d_pct = None;
    g.fg_compute_pct = None;
    g.total_compute_pct = None;

    // 2s calibrating ticks settle and pin gear R4 -> Cruising.
    let mut t = 4_000u64;
    let mut d_pin = d_enter;
    while t <= 18_000 {
        g.now_ms = t;
        let wl = clf.step(&g, &cfg.game_tiers);
        assert_eq!(wl.observed_kind, WorkloadKind::Game);
        d_pin = gov.evaluate(&g, &wl, &cfg, &rungs, &mut thermal, Some(4));
        t += 2_000;
    }
    assert_eq!(d_pin.effective_rung, 4);
    assert_eq!(d_pin.phase, GovernorPhase::Cruising);

    // Sustained headroom under 4s Cruising cadence -> downshifts R4 -> R3 after >=18s.
    g.fps_p50 = Some(165.0);
    g.fps_low_p99 = Some(152.0);
    let mut t_cruise = 22_000u64;
    let mut d_down = d_pin;
    while t_cruise <= 46_000 {
        g.now_ms = t_cruise;
        let wl = clf.step(&g, &cfg.game_tiers);
        assert_eq!(wl.observed_kind, WorkloadKind::Game);
        d_down = gov.evaluate(&g, &wl, &cfg, &rungs, &mut thermal, Some(d_down.effective_rung));
        if d_down.effective_rung == 3 {
            break;
        }
        t_cruise += 4_000;
    }
    assert_eq!(d_down.effective_rung, 3, "Should downshift R4 -> R3 under 4s Cruising cadence");

    // Hold steady at R3 past the 10s bounce-back window (4s cruising ticks).
    let mut t_settle = t_cruise + 4_000;
    while t_settle <= t_cruise + 12_000 {
        g.now_ms = t_settle;
        let wl = clf.step(&g, &cfg.game_tiers);
        let d_hold = gov.evaluate(&g, &wl, &cfg, &rungs, &mut thermal, Some(3));
        assert_eq!(d_hold.effective_rung, 3);
        t_settle += 4_000;
    }

    // FPS dip under 4s Cruising cadence -> enters Upshifting on tick 1, upshifts R3 -> R4 on tick 2 (>=2.5s).
    g.fps_p50 = Some(130.0);
    g.fps_low_p99 = Some(110.0);
    g.gpu_util_pct = Some(88.0);
    g.now_ms = t_settle;
    let wl1 = clf.step(&g, &cfg.game_tiers);
    let d_dip1 = gov.evaluate(&g, &wl1, &cfg, &rungs, &mut thermal, Some(3));
    assert_eq!(d_dip1.phase, GovernorPhase::Upshifting);
    assert_eq!(d_dip1.effective_rung, 3);

    g.now_ms = t_settle + 4_000;
    let wl2 = clf.step(&g, &cfg.game_tiers);
    let d_dip2 = gov.evaluate(&g, &wl2, &cfg, &rungs, &mut thermal, Some(3));
    assert_eq!(d_dip2.effective_rung, 4, "Should upshift R3 -> R4 on FPS dip under 4s cadence");
}
