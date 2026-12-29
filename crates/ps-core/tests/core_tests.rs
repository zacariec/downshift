use ps_core::{
    AppConfig, AutoRule, BottleneckKind, DraftStatus, FileStore, GameProfiler,
    IoPackConfig, MockHardware, PowerGuids, PowerPlan, ProcessSnapshot, ProfileEngine, ProfileId,
    ProfilerConfig, RuleEvaluator, SavedState, TelemetryReading, ThermalConfig, ThermalGuard,
    CS2_PLAN_NAME, HOT_PLAN_NAME,
};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use uuid::Uuid;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!(
            "Downshift.v2.Tests.{tag}.{}",
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&p).unwrap();
        Self { path: p }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn setup(tag: &str) -> (TempDir, Arc<MockHardware>, FileStore, ProfileEngine<MockHardware>) {
    let dir = TempDir::new(tag);
    let wow_dir = dir.path.join("WTF");
    let legacy_dir = dir.path.join("legacy");
    fs::create_dir_all(&wow_dir).unwrap();
    fs::create_dir_all(&legacy_dir).unwrap();
    let wow_cfg = wow_dir.join("Config.wtf");
    fs::write(&wow_cfg, "\u{FEFF}SET foo \"Café\"\r\nSET maxfps \"144\"\r\n").unwrap();
    let hw = Arc::new(MockHardware::default());
    let store = FileStore::new(dir.path.join("data"), wow_cfg, vec![legacy_dir]);
    let engine = ProfileEngine::new(hw.clone(), store.clone(), true);
    (dir, hw, store, engine)
}

#[test]
fn five_profiles_io_protection_pack_and_plan_reuse() {
    let (_dir, hw, store, engine) = setup("profiles");
    let io_pack = IoPackConfig::default();

    assert_eq!(engine.status().active_profile, Some(ProfileId::Normal));
    assert!(hw.state.lock().unwrap().calls.is_empty());

    for profile in [
        ProfileId::General,
        ProfileId::CS2Cool,
        ProfileId::Cool,
        ProfileId::UltraCool,
    ] {
        let out = engine.apply(profile, None, None, &io_pack).unwrap();
        assert!(!out.warning, "Unexpected warning: {}", out.message);
        let status = engine.status();
        assert_eq!(status.active_profile, Some(profile));
        let st = hw.state.lock().unwrap();
        assert_eq!(st.gpu_limit_w, 400);
        assert_eq!(st.gpu_lock_mhz, profile.spec().max_clock_mhz.unwrap());
        let plan_id = st.active_plan.id;
        let is_cs2 = profile == ProfileId::CS2Cool;
        assert_eq!(
            st.active_plan.name,
            if is_cs2 { CS2_PLAN_NAME } else { HOT_PLAN_NAME }
        );
        // CPU settings
        assert_eq!(
            st.ac_settings[&(plan_id, PowerGuids::SUB_PROCESSOR, PowerGuids::PROC_BOOST)],
            if is_cs2 { 1 } else { 0 }
        );
        assert_eq!(
            st.ac_settings[&(plan_id, PowerGuids::SUB_PROCESSOR, PowerGuids::PROC_THROTTLE_MIN)],
            5
        );
        assert_eq!(
            st.ac_settings[&(plan_id, PowerGuids::SUB_PROCESSOR, PowerGuids::PROC_THROTTLE_MAX)],
            if is_cs2 { 100 } else { 99 }
        );
        if is_cs2 {
            assert_eq!(
                st.ac_settings[&(plan_id, PowerGuids::SUB_PROCESSOR, PowerGuids::PROC_FREQ_MAX)],
                4900
            );
        }
        // Full I/O Protection Pack verified 0 on AC!
        assert_eq!(
            st.ac_settings[&(plan_id, PowerGuids::SUB_USB, PowerGuids::USB_SELECTIVE_SUSPEND)],
            0
        );
        assert_eq!(
            st.ac_settings[&(plan_id, PowerGuids::SUB_PCIEXPRESS, PowerGuids::PCIE_ASPM)],
            0
        );
        assert_eq!(
            st.ac_settings[&(plan_id, PowerGuids::SUB_USB, PowerGuids::USB3_LPM)],
            0
        );
        assert!(status.io_audit.all_power_safe());
    }

    // Return to Normal: verify restore order (-rgc, -pl 600, /setactive Balanced) and plan reuse.
    let out = engine.apply(ProfileId::Normal, None, None, &io_pack).unwrap();
    assert!(!out.warning);
    let st = hw.state.lock().unwrap();
    assert_eq!(st.active_plan.id, PowerGuids::BALANCED);
    assert_eq!(st.gpu_limit_w, 600);
    assert_eq!(st.gpu_lock_mhz, 0);
    assert_eq!(st.plans.len(), 4, "Only two managed plans created");
    assert_eq!(
        st.calls
            .iter()
            .filter(|c| c.contains("/duplicatescheme"))
            .count(),
        2
    );
    let tail: Vec<&str> = st.calls.iter().rev().take(3).map(String::as_str).collect();
    assert_eq!(tail[2], "GPU -i 0 -rgc");
    assert_eq!(tail[1], "GPU -i 0 -pl 600");
    assert_eq!(
        tail[0],
        format!("Plan /setactive {}", PowerGuids::BALANCED)
    );
    assert!(store.load_saved_state().unwrap().is_some());
}

#[test]
fn stale_reads_rollback_and_safety_guards() {
    let (_dir, hw, store, engine) = setup("safety");
    let io_pack = IoPackConfig::default();

    // 1 stale read settles cleanly without duplicate GPU writes (Normal -> General).
    hw.state.lock().unwrap().stale_read_count = 1;
    engine.apply(ProfileId::General, None, None, &io_pack).unwrap();
    assert_eq!(
        hw.state
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|c| c.contains("-pl "))
            .count(),
        1
    );

    // Mid-switch failure on -lgc rolls back both plan and GPU clock to General (1,800 MHz).
    hw.state.lock().unwrap().fail_on_substring = Some("-lgc".into());
    let err = engine
        .apply(ProfileId::CS2Cool, None, None, &io_pack)
        .unwrap_err();
    assert!(err.to_string().contains("Simulated"));
    assert_eq!(hw.state.lock().unwrap().active_plan.name, HOT_PLAN_NAME);
    assert_eq!(hw.state.lock().unwrap().gpu_lock_mhz, 1800);

    // 4 stale verification reads (Normal -> General) fail and roll back cleanly to Normal.
    engine.apply(ProfileId::Normal, None, None, &io_pack).unwrap();
    hw.state.lock().unwrap().stale_read_count = 4;
    let err = engine
        .apply(ProfileId::General, None, None, &io_pack)
        .unwrap_err();
    assert!(err.to_string().contains("limit did not match"));
    assert_eq!(hw.state.lock().unwrap().active_plan.id, PowerGuids::BALANCED);
    assert_eq!(hw.state.lock().unwrap().gpu_limit_w, 600);
    assert_eq!(hw.state.lock().unwrap().gpu_lock_mhz, 0);

    // Duplicate managed plans abort before mutating anything.
    {
        let mut st = hw.state.lock().unwrap();
        st.plans.push(PowerPlan {
            id: Uuid::new_v4(),
            name: CS2_PLAN_NAME.into(),
        });
        st.plans.push(PowerPlan {
            id: Uuid::new_v4(),
            name: CS2_PLAN_NAME.into(),
        });
    }
    let err = engine
        .apply(ProfileId::CS2Cool, None, None, &io_pack)
        .unwrap_err();
    assert!(err.to_string().contains("Duplicate"));

    // Read-only engine refuses mutations completely.
    let ro_engine = ProfileEngine::new(hw.clone(), store, false);
    assert!(ro_engine
        .apply(ProfileId::Normal, None, None, &io_pack)
        .is_err());
}

#[test]
fn v1_saved_state_compat_and_wow_backup_restore() {
    let (_dir, hw, store, engine) = setup("v1compat");
    let io_pack = IoPackConfig::default();

    // Seed v1 PascalCase saved-state.json + v1 Config.wtf.normal-backup
    let original_wow = "\u{FEFF}SET foo \"Original\"\r\nSET RenderScale \"1.00\"\r\n".as_bytes();
    let tuned_wow = b"SET foo \"TunedByV1\"\r\nSET RenderScale \"0.70\"\r\n";
    fs::create_dir_all(store.root()).unwrap();
    fs::write(store.wow_backup_path(), original_wow).unwrap();
    fs::write(store.wow_config_path(), tuned_wow).unwrap();
    let v1_json = format!(
        r#"{{"ActiveMode":"Cool","Boot":63933476530,"OriginalGpuPowerLimitW":600,"OriginalPowerPlan":"{}","SavedAt":"2026-12-28T15:10:09+11:00","WowPending":false}}"#,
        PowerGuids::HIGH_PERF
    );
    fs::write(store.state_path(), v1_json).unwrap();

    let loaded: SavedState = store.load_saved_state().unwrap().unwrap();
    assert_eq!(loaded.active_mode, "Cool");
    assert_eq!(loaded.original_guid(), Some(PowerGuids::HIGH_PERF));

    // Cooling profiles in v2 never touch Config.wtf.
    engine.apply(ProfileId::UltraCool, None, None, &io_pack).unwrap();
    assert_eq!(fs::read(store.wow_config_path()).unwrap(), tuned_wow);

    // If WoW is running on Normal, hardware restores and Config.wtf restore is cleanly deferred.
    hw.state.lock().unwrap().wow_process = Some("WowClassic".into());
    let deferred = engine.apply(ProfileId::Normal, None, None, &io_pack).unwrap();
    assert!(deferred.warning);
    assert!(deferred.message.contains("WoW is running"));
    assert!(store.load_saved_state().unwrap().unwrap().wow_pending);
    assert_eq!(fs::read(store.wow_config_path()).unwrap(), tuned_wow);

    // Close WoW and select Normal -> backup cleanly restored.
    hw.state.lock().unwrap().wow_process = None;
    let restored = engine.apply(ProfileId::Normal, None, None, &io_pack).unwrap();
    assert!(!restored.warning);
    assert_eq!(fs::read(store.wow_config_path()).unwrap(), original_wow);
    assert_eq!(fs::read(store.wow_backup_path()).unwrap(), original_wow);
}

#[test]
fn remediate_io_pack_updates_plans_and_corsair() {
    let (_dir, hw, _store, engine) = setup("iopack");
    let io_pack = IoPackConfig::default();
    let outcome = engine.remediate_io_pack(&io_pack).unwrap();
    assert!(!outcome.warning);
    let st = hw.state.lock().unwrap();
    assert!(st.corsair_guard_ok);
    assert_eq!(
        st.ac_settings[&(PowerGuids::BALANCED, PowerGuids::SUB_PCIEXPRESS, PowerGuids::PCIE_ASPM)],
        0
    );
    assert_eq!(
        st.ac_settings[&(PowerGuids::BALANCED, PowerGuids::SUB_USB, PowerGuids::USB3_LPM)],
        0
    );
}

#[test]
fn auto_switch_rules_priority_and_debounce() {
    let rules = AutoRule::defaults();
    let mut eval = RuleEvaluator::new();
    let mut tel = TelemetryReading::default();

    // Start on desktop idle -> locks Normal immediately on first tick.
    let idle_procs = ProcessSnapshot::default();
    let d0 = eval.evaluate(&rules, &idle_procs, &tel, 2);
    assert_eq!(d0.target_profile, ProfileId::Normal);

    // CS2 appears in foreground alongside WoW -> Priority 1 (CS2Cool) wins after 3s debounce.
    let cs2_procs = ProcessSnapshot {
        foreground_exe: Some("cs2.exe".into()),
        foreground_pid: Some(100),
        running_exes: vec!["cs2.exe".into(), "Wow.exe".into()],
    };
    let d1 = eval.evaluate(&rules, &cs2_procs, &tel, 2);
    assert_eq!(d1.target_profile, ProfileId::Normal); // still debouncing
    let d2 = eval.evaluate(&rules, &cs2_procs, &tel, 2);
    assert_eq!(d2.target_profile, ProfileId::CS2Cool);

    // Local AI running (without CS2/WoW) -> General
    let ai_procs = ProcessSnapshot {
        foreground_exe: Some("WindowsTerminal.exe".into()),
        foreground_pid: Some(200),
        running_exes: vec!["ollama.exe".into()],
    };
    eval.evaluate(&rules, &ai_procs, &tel, 2);
    let d3 = eval.evaluate(&rules, &ai_procs, &tel, 2);
    assert_eq!(d3.target_profile, ProfileId::General);

    // Heavy 3D GPU load (>85% for 30s) -> Cool fallback
    tel.gpu_util_pct = 92.0;
    let game_procs = ProcessSnapshot {
        foreground_exe: Some("KingdomCome2.exe".into()),
        foreground_pid: Some(300),
        running_exes: vec!["KingdomCome2.exe".into()],
    };
    for _ in 0..16 {
        eval.evaluate(&rules, &game_procs, &tel, 2);
    }
    let d4 = eval.evaluate(&rules, &game_procs, &tel, 2);
    assert_eq!(d4.target_profile, ProfileId::Cool);
}

#[test]
fn thermal_guard_step_down_and_hysteresis_cooldown() {
    let cfg = ThermalConfig::default();
    let mut guard = ThermalGuard::new();

    // Nominal <= 65 C
    let s0 = guard.evaluate(&cfg, 62.0, Some(2100), 2);
    assert_eq!(s0.active_tier, 0);
    assert_eq!(s0.clock_cap_mhz, Some(2100));

    // Spike > 68 C -> immediate Tier 1 (1,800 MHz)
    let s1 = guard.evaluate(&cfg, 70.0, Some(2100), 2);
    assert_eq!(s1.active_tier, 1);
    assert_eq!(s1.clock_cap_mhz, Some(1800));
    assert!(s1.changed);

    // Spike > 74 C -> immediate Tier 2 (1,500 MHz)
    let s2 = guard.evaluate(&cfg, 76.0, Some(2100), 2);
    assert_eq!(s2.active_tier, 2);
    assert_eq!(s2.clock_cap_mhz, Some(1500));

    // Drops to 66 C (above step_up_temp_c 65 C) -> stays in Tier 2
    let s3 = guard.evaluate(&cfg, 66.0, Some(2100), 30);
    assert_eq!(s3.active_tier, 2);

    // Drops to 64 C for 40s (< 45s hysteresis) -> stays in Tier 2
    let s4 = guard.evaluate(&cfg, 64.0, Some(2100), 40);
    assert_eq!(s4.active_tier, 2);
    assert_eq!(s4.cooldown_remaining_sec, 5);

    // 5 more seconds at 64 C -> steps up to Tier 1 (1,800 MHz)
    let s5 = guard.evaluate(&cfg, 64.0, Some(2100), 5);
    assert_eq!(s5.active_tier, 1);
    assert_eq!(s5.clock_cap_mhz, Some(1800));
    assert!(s5.changed);

    // 45s more at 62 C -> returns to Tier 0 (2,100 MHz)
    let s6 = guard.evaluate(&cfg, 62.0, Some(2100), 45);
    assert_eq!(s6.active_tier, 0);
    assert_eq!(s6.clock_cap_mhz, Some(2100));
}

#[test]
fn game_profiler_classifies_unknown_3d_game_and_skips_known_rules() {
    let rules = AutoRule::defaults();
    let mut profiler = GameProfiler::new(ProfilerConfig {
        min_samples: 5,
        max_samples: 20,
        min_gpu_util_pct: 20.0,
        min_gpu_power_w: 110.0,
    });

    // Known rule (cs2.exe) must never produce a draft.
    let cs2_procs = ProcessSnapshot {
        foreground_exe: Some("cs2.exe".into()),
        foreground_pid: Some(11),
        running_exes: vec!["cs2.exe".into()],
    };
    let mut tel = TelemetryReading {
        gpu_util_pct: 95.0,
        power_w: 390.0,
        temp_c: 69.0,
        top_cpu_pct: 62.0,
        etw_fps: Some(118.0),
        ..Default::default()
    };
    for _ in 0..8 {
        assert!(profiler.observe(&cs2_procs, &tel, &rules, &[], 2).is_none());
    }

    // Unknown GPU-bound game -> produces GPU-bound draft at 400 W / 1,800 MHz.
    let kcd_procs = ProcessSnapshot {
        foreground_exe: Some("KingdomCome2.exe".into()),
        foreground_pid: Some(22),
        running_exes: vec!["KingdomCome2.exe".into()],
    };
    let mut produced = None;
    for _ in 0..5 {
        produced = profiler.observe(&kcd_procs, &tel, &rules, &[], 2);
    }
    let draft = produced.expect("Expected draft after 5 samples");
    assert_eq!(draft.exe_name, "KingdomCome2.exe");
    assert_eq!(draft.bottleneck, BottleneckKind::GpuBound);
    assert_eq!(draft.suggested_watts, 400);
    assert_eq!(draft.suggested_clock_mhz, 1800);
    assert_eq!(draft.status, DraftStatus::Ready);

    // Unknown CPU-bound / light game -> classifies appropriately.
    tel.gpu_util_pct = 28.0;
    tel.power_w = 144.0;
    tel.temp_c = 48.0;
    tel.top_cpu_pct = 55.0;
    let fac_procs = ProcessSnapshot {
        foreground_exe: Some("factorio.exe".into()),
        foreground_pid: Some(33),
        running_exes: vec!["factorio.exe".into()],
    };
    let mut fac_draft = None;
    for _ in 0..5 {
        fac_draft = profiler.observe(&fac_procs, &tel, &rules, &[draft.clone()], 2);
    }
    let d2 = fac_draft.expect("Expected factorio draft");
    assert_eq!(d2.bottleneck, BottleneckKind::LightCpu);
    assert_eq!(d2.suggested_clock_mhz, 1500);
}

#[test]
fn config_rules_and_drafts_round_trip_atomically() {
    let (_dir, _hw, store, _engine) = setup("roundtrip");
    let cfg = AppConfig::default();
    assert!(cfg.notify_on_profile_change);
    store.save_config(&cfg).unwrap();
    assert_eq!(store.load_config().unwrap(), cfg);

    let rules = AutoRule::defaults();
    store.save_rules(&rules).unwrap();
    assert_eq!(store.load_rules().unwrap(), rules);
}

#[test]
fn app_config_notify_on_profile_change_defaults_true_for_legacy_json() {
    let (_dir, _hw, store, _engine) = setup("legacy_cfg");
    let legacy_json = r#"{
        "mode": "AUTO",
        "pinnedProfile": null,
        "theme": "dark"
    }"#;
    let parsed: AppConfig = serde_json::from_str(legacy_json).unwrap();
    assert!(parsed.notify_on_profile_change);

    let mut disabled = parsed;
    disabled.notify_on_profile_change = false;
    store.save_config(&disabled).unwrap();
    let reloaded = store.load_config().unwrap();
    assert!(!reloaded.notify_on_profile_change);
}
