use ps_core::{FpsQuality, HardwareBackend, SignalQuality};
use ps_hw::cpu_proc::{
    compute_idle_secs_from_ticks, is_background_ai_process_name, is_rect_fullscreen_candidate,
};
use ps_hw::etw_fps::{
    compute_fps_metrics_from_events, AlignedTraceProperties, EtwLossTracker, RawDxgiEvent,
    DXGI_EVENT_PRESENT_MPO_START, DXGI_EVENT_PRESENT_START, DXGI_EVENT_RESIZE_BUFFERS_START,
};
use ps_hw::pdh_gpu::{
    aggregate_engine_samples, aggregate_vram_samples, parse_gpu_engine_instance,
    parse_gpu_proc_mem_instance, GpuEngineType,
};
use ps_hw::WindowsHardware;

#[test]
fn etw_replay_counts_42_and_55_rejects_45_and_matches_ordered_vs_batched() {
    let qpc_freq = 10_000_000i64; // 10 MHz
    let frame_dt = qpc_freq / 60; // ~60 FPS
    let mut ordered = Vec::new();
    let mut t = 100_000_000i64;

    // 360 valid presents (alternating 42 and 55) over ~6 seconds.
    for i in 0..360u32 {
        let eid = if i % 2 == 0 {
            DXGI_EVENT_PRESENT_START
        } else {
            DXGI_EVENT_PRESENT_MPO_START
        };
        let dt = if i % 100 == 50 {
            frame_dt * 2 // occasional 33.3ms spike for measurable p99 low
        } else {
            frame_dt
        };
        t += dt;
        ordered.push(RawDxgiEvent {
            event_id: eid,
            pid: 1234,
            swap_chain: 0xABCD,
            qpc_timestamp: t,
            process_start_time_100ns: Some(555),
        });
        // Inject ResizeBuffers (ID 45) noise — MUST be ignored!
        if i % 20 == 0 {
            ordered.push(RawDxgiEvent {
                event_id: DXGI_EVENT_RESIZE_BUFFERS_START,
                pid: 1234,
                swap_chain: 0xABCD,
                qpc_timestamp: t + 100,
                process_start_time_100ns: Some(555),
            });
        }
    }

    // Batched / reversed / interleaved delivery order.
    let mut batched = ordered.clone();
    batched.reverse();

    let m_ord = compute_fps_metrics_from_events(
        &ordered,
        1234,
        Some(555),
        qpc_freq,
        Some(t + qpc_freq / 10),
        0,
        0,
    );
    let m_bat = compute_fps_metrics_from_events(
        &batched,
        1234,
        Some(555),
        qpc_freq,
        Some(t + qpc_freq / 10),
        0,
        0,
    );

    assert_eq!(m_ord.quality, FpsQuality::Qualified);
    assert_eq!(m_ord.interval_count, 359); // N-1 intervals, zero ID 45 counted!
    assert_eq!(m_ord, m_bat, "Ordered vs batched delivery must yield identical metrics!");
    assert!((m_ord.median_fps.unwrap() - 60.0).abs() < 0.5);
    assert!(m_ord.low_p99_fps.unwrap() < m_ord.median_fps.unwrap());
    assert!((m_ord.low_p99_fps.unwrap() - 30.0).abs() < 0.5);
}

#[test]
fn etw_replay_pid_reuse_lost_buffers_warming_stale_and_multichain() {
    let qpc_freq = 10_000_000i64;
    let dt = qpc_freq / 60;
    let mut events = Vec::new();
    for i in 0..100i64 {
        events.push(RawDxgiEvent {
            event_id: DXGI_EVENT_PRESENT_START,
            pid: 99,
            swap_chain: 0x1111,
            qpc_timestamp: 1_000_000 + i * dt,
            process_start_time_100ns: Some(111),
        });
    }
    // Same PID, different process start time (PID reuse!)
    for i in 0..10i64 {
        events.push(RawDxgiEvent {
            event_id: DXGI_EVENT_PRESENT_START,
            pid: 99,
            swap_chain: 0x2222,
            qpc_timestamp: 5_000_000 + i * dt,
            process_start_time_100ns: Some(222),
        });
    }

    // Warming (< 300 intervals)
    let warm = compute_fps_metrics_from_events(&events, 99, Some(111), qpc_freq, None, 0, 0);
    assert_eq!(warm.quality, FpsQuality::Warming);
    assert_eq!(warm.interval_count, 99);

    // Lost buffers
    let lost = compute_fps_metrics_from_events(&events, 99, Some(111), qpc_freq, None, 0, 2);
    assert_eq!(lost.quality, FpsQuality::Lost);

    // Stale events
    let last_ts = 1_000_000 + 99 * dt;
    let stale = compute_fps_metrics_from_events(
        &events,
        99,
        Some(111),
        qpc_freq,
        Some(last_ts + 5 * qpc_freq),
        0,
        0,
    );
    assert_eq!(stale.quality, FpsQuality::Stale);

    // Empty -> Unavailable (never labeled EA Javelin blocked)
    let empty = compute_fps_metrics_from_events(&[], 99, None, qpc_freq, None, 0, 0);
    assert_eq!(empty.quality, FpsQuality::Unavailable);

    // AlignedTraceProperties must be 8-byte aligned.
    let name_w: Vec<u16> = "TestSession\0".encode_utf16().collect();
    let props = AlignedTraceProperties::new(&name_w);
    assert_eq!((props.byte_ptr() as usize) % 8, 0);
}

#[test]
fn pdh_instance_parser_and_no_cross_engine_summing() {
    let s3d = parse_gpu_engine_instance(
        "pid_1234_luid_0x00000000_0x00012ABC_phys_0_eng_0_engtype_3D",
    )
    .unwrap();
    assert_eq!(s3d.pid, 1234);
    assert_eq!(s3d.luid, (0, 0x00012ABC));
    assert_eq!(s3d.eng_type, GpuEngineType::Engine3D);

    let scuda = parse_gpu_engine_instance(
        "pid_5678_luid_0x00000000_0x00012ABC_phys_0_eng_1_engtype_Cuda",
    )
    .unwrap();
    assert_eq!(scuda.eng_type, GpuEngineType::Compute);

    let sdec = parse_gpu_engine_instance(
        "pid_9999_luid_0x00000000_0x00012ABC_phys_0_eng_2_engtype_VideoDecode",
    )
    .unwrap();
    assert_eq!(sdec.eng_type, GpuEngineType::VideoDecode);

    let senc = parse_gpu_engine_instance(
        "pid_9999_luid_0x00000000_0x00099999_phys_0_eng_3_engtype_VideoEncode",
    )
    .unwrap();
    assert_eq!(senc.eng_type, GpuEngineType::VideoEncode);

    assert!(parse_gpu_engine_instance("invalid_string").is_none());

    let map = aggregate_engine_samples(&[
        (s3d, 65.0),
        (scuda, 80.0),
        (sdec, 40.0),
        (senc, 25.0),
    ]);
    assert_eq!(map.quality, SignalQuality::Fresh);
    // Unrelated engines are NOT summed (65 + 80 + 40 = 185 would be wrong!).
    let a1 = &map.by_adapter[&(0, 0x00012ABC)];
    assert_eq!(a1.util_3d_pct, 65.0);
    assert_eq!(a1.util_compute_pct, 80.0);
    assert_eq!(a1.util_video_decode_pct, 40.0);
    assert_eq!(a1.util_video_encode_pct, 0.0);

    let a2 = &map.by_adapter[&(0, 0x00099999)];
    assert_eq!(a2.util_video_encode_pct, 25.0);
}

#[test]
fn tick_wrap_idle_and_fullscreen_geometry() {
    // 32-bit wraparound: last input 5s before u32::MAX, now 10s after wrap -> 15s idle!
    let last = u32::MAX - 4_999;
    let now = 10_000;
    assert_eq!(compute_idle_secs_from_ticks(now, last), Some(15));

    // Non-monotonic timestamp (last ahead of now by small amount) -> None.
    assert_eq!(compute_idle_secs_from_ticks(1_000, 5_000), None);

    // Fullscreen geometry within +/- 2px rounding.
    assert!(is_rect_fullscreen_candidate((0, 0, 3840, 2160), (0, 0, 3840, 2160)));
    assert!(is_rect_fullscreen_candidate((1, 1, 3839, 2159), (0, 0, 3840, 2160)));
    // Maximized window with taskbar excluded -> NOT fullscreen candidate!
    assert!(!is_rect_fullscreen_candidate((0, 0, 3840, 2112), (0, 0, 3840, 2160)));
    assert!(!is_rect_fullscreen_candidate((0, 0, 0, 0), (0, 0, 3840, 2160)));
}

#[test]
fn observe_only_hardware_refuses_writes_and_discovers_displays() {
    let hw = WindowsHardware::new_observe_only(false, false);
    assert!(hw.run_powercfg(&["/list".into()]).is_err());
    assert!(hw.run_nvidia_smi(&["-L".into()]).is_err());
    assert!(hw.apply_corsair_hid_guard(true).is_err());

    let displays = hw.enumerate_displays();
    assert!(!displays.is_empty(), "Expected at least one connected display");
    let _fg = hw.inspect_foreground();
    let _caps = hw.discover_gpu_capabilities();
    let _idle = hw.user_idle_secs();
}

#[test]
fn etw_transient_drop_recovers_while_sustained_drops_stay_lost() {
    let qpc_freq = 10_000_000i64;
    let frame_dt = qpc_freq / 120; // 120 FPS
    let mut tracker = EtwLossTracker::new();
    let mut events = Vec::new();
    let t0 = 1_000_000_000i64;

    // Pre-loss frames (400 frames).
    for i in 0..400i64 {
        events.push(RawDxgiEvent {
            event_id: DXGI_EVENT_PRESENT_START,
            pid: 777,
            swap_chain: 0xAA,
            qpc_timestamp: t0 + i * frame_dt,
            process_start_time_100ns: Some(42),
        });
    }

    // Transient Alt+Tab drop (cumulative events_lost = 5).
    let loss_qpc = t0 + 400 * frame_dt;
    let m_lost = tracker.compute_metrics(&events, 777, Some(42), qpc_freq, Some(loss_qpc), 5, 0);
    assert_eq!(m_lost.quality, FpsQuality::Lost);
    assert_eq!(m_lost.events_lost, 5);

    // No new drops, < 2 fresh post-loss frames, within 2s grace -> still Lost.
    events.push(RawDxgiEvent {
        event_id: DXGI_EVENT_PRESENT_START,
        pid: 777,
        swap_chain: 0xAA,
        qpc_timestamp: loss_qpc + frame_dt,
        process_start_time_100ns: Some(42),
    });
    let m_grace = tracker.compute_metrics(
        &events,
        777,
        Some(42),
        qpc_freq,
        Some(loss_qpc + qpc_freq / 2),
        5,
        0,
    );
    assert_eq!(m_grace.quality, FpsQuality::Lost);

    // Fresh post-loss frames arrive (20 frames, cumulative STILL 5) -> Warming!
    for i in 2..=20i64 {
        events.push(RawDxgiEvent {
            event_id: DXGI_EVENT_PRESENT_START,
            pid: 777,
            swap_chain: 0xAA,
            qpc_timestamp: loss_qpc + i * frame_dt,
            process_start_time_100ns: Some(42),
        });
    }
    let m_warm = tracker.compute_metrics(
        &events,
        777,
        Some(42),
        qpc_freq,
        Some(loss_qpc + 21 * frame_dt),
        5,
        0,
    );
    assert_eq!(m_warm.quality, FpsQuality::Warming);

    // Over 6 seconds of clean frames after loss (cumulative STILL 5) -> Qualified!
    for i in 21..=750i64 {
        events.push(RawDxgiEvent {
            event_id: DXGI_EVENT_PRESENT_START,
            pid: 777,
            swap_chain: 0xAA,
            qpc_timestamp: loss_qpc + i * frame_dt,
            process_start_time_100ns: Some(42),
        });
    }
    let now_ok = loss_qpc + 751 * frame_dt;
    let m_qual = tracker.compute_metrics(&events, 777, Some(42), qpc_freq, Some(now_ok), 5, 0);
    assert_eq!(m_qual.quality, FpsQuality::Qualified);
    assert!((m_qual.median_fps.unwrap() - 120.0).abs() < 1.0);

    // Sustained drops (cumulative counter keeps increasing) -> stays Lost honestly!
    let m_lost_again =
        tracker.compute_metrics(&events, 777, Some(42), qpc_freq, Some(now_ok + frame_dt), 6, 0);
    assert_eq!(m_lost_again.quality, FpsQuality::Lost);
    assert_eq!(m_lost_again.events_lost, 1);
    let m_lost_buf = tracker.compute_metrics(
        &events,
        777,
        Some(42),
        qpc_freq,
        Some(now_ok + 2 * frame_dt),
        6,
        1,
    );
    assert_eq!(m_lost_buf.quality, FpsQuality::Lost);
    assert_eq!(m_lost_buf.buffers_lost, 1);
}

#[test]
fn etw_high_fps_500_over_10s_stays_qualified_with_full_window() {
    let qpc_freq = 10_000_000i64;
    let frame_dt = qpc_freq / 500; // 500 FPS (CS2-class)
    let t0 = 2_000_000_000i64;
    let mut events = Vec::with_capacity(5_001);
    for i in 0..=5_000i64 {
        events.push(RawDxgiEvent {
            event_id: DXGI_EVENT_PRESENT_START,
            pid: 500,
            swap_chain: 0xC52,
            qpc_timestamp: t0 + i * frame_dt,
            process_start_time_100ns: Some(900),
        });
    }
    let newest = t0 + 5_000 * frame_dt;
    let metrics = compute_fps_metrics_from_events(
        &events,
        500,
        Some(900),
        qpc_freq,
        Some(newest + frame_dt),
        0,
        0,
    );
    assert_eq!(metrics.quality, FpsQuality::Qualified);
    assert!(metrics.window_ms >= 9_900, "Expected full ~10s window, got {} ms", metrics.window_ms);
    assert!(metrics.interval_count >= 4_900);
    assert!((metrics.median_fps.unwrap() - 500.0).abs() < 2.0);
}

#[test]
fn etw_alt_tab_swap_chain_switch_prefers_fresh_active_chain() {
    let qpc_freq = 10_000_000i64;
    let frame_dt = qpc_freq / 240;
    let t_base = 3_000_000_000i64;
    let mut events = Vec::new();

    // 500 stale frames on old pre-Alt+Tab swap chain (ending 4.5s ago, still inside 10s window).
    for i in 0..500i64 {
        events.push(RawDxgiEvent {
            event_id: DXGI_EVENT_PRESENT_START,
            pid: 2025,
            swap_chain: 0xDEAD,
            qpc_timestamp: t_base + i * frame_dt,
            process_start_time_100ns: Some(77),
        });
    }
    let old_end = t_base + 499 * frame_dt;
    let now_qpc = old_end + (45 * qpc_freq) / 10; // 4.5s after old chain stopped

    // 120 fresh frames on newly recreated swap chain (ending right before now_qpc).
    let new_start = now_qpc - 120 * frame_dt;
    for i in 0..120i64 {
        events.push(RawDxgiEvent {
            event_id: DXGI_EVENT_PRESENT_START,
            pid: 2025,
            swap_chain: 0xBEEF,
            qpc_timestamp: new_start + i * frame_dt,
            process_start_time_100ns: Some(77),
        });
    }

    let metrics = compute_fps_metrics_from_events(
        &events,
        2025,
        Some(77),
        qpc_freq,
        Some(now_qpc),
        0,
        0,
    );
    assert_ne!(metrics.quality, FpsQuality::Stale, "Must select fresh chain instead of stale 0xDEAD");
    assert_eq!(metrics.quality, FpsQuality::Warming);
    assert_eq!(metrics.interval_count, 119);
    assert!((metrics.median_fps.unwrap() - 240.0).abs() < 2.0);
}

#[test]
fn v35_pdh_amd_compute_engines_proc_vram_and_ai_process_names() {
    for raw in [
        "High Priority Compute",
        "HighPriorityCompute",
        "HIP",
        "ROCm",
        "DirectML",
        "NPU",
        "Compute_0",
        "Cuda",
    ] {
        assert_eq!(
            GpuEngineType::from_raw(raw),
            GpuEngineType::Compute,
            "Expected Compute classification for {raw}"
        );
    }

    assert_eq!(
        parse_gpu_proc_mem_instance("pid_4242_luid_0x00000000_0x00012ABC_phys_0"),
        Some(4242)
    );
    assert_eq!(parse_gpu_proc_mem_instance("bad_instance"), None);

    let mib = 1024.0 * 1024.0;
    let vram = aggregate_vram_samples(&[
        (100, 1024.0 * mib),
        (100, 512.0 * mib),
        (200, 2048.0 * mib),
        (0, 999.0 * mib),
        (300, -5.0),
    ]);
    assert_eq!(vram.get(&100), Some(&1536));
    assert_eq!(vram.get(&200), Some(&2048));
    assert!(!vram.contains_key(&0));
    assert!(!vram.contains_key(&300));

    for name in [
        "ollama.exe",
        "OLLAMA_LLAMA_SERVER.EXE",
        "llama-server.exe",
        "LM Studio.exe",
        "comfyui.exe",
        "amuse.exe",
        "lemonade-server.exe",
        "vmmemwsl.exe",
        "vllm.exe",
    ] {
        assert!(is_background_ai_process_name(name), "Expected AI match for {name}");
    }
    assert!(!is_background_ai_process_name("cs2.exe"));
    assert!(!is_background_ai_process_name("notepad.exe"));
}
