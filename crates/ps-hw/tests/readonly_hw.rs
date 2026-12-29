use ps_core::{HardwareBackend, PowerGuids, TelemetryReading};
use ps_hw::{nvml, WindowsHardware};

#[test]
fn live_readonly_sensors_and_fallback_agree() {
    // Strictly read-only: writable=false, enable_etw=false. Zero system mutations!
    let hw = WindowsHardware::new(false, false);

    // Must refuse any mutation even if invoked.
    assert!(hw.run_powercfg(&["/list".into()]).is_err());
    assert!(hw.run_nvidia_smi(&["-L".into()]).is_err());
    assert!(hw.apply_corsair_hid_guard(true).is_err());

    let tel = hw.read_telemetry();
    if tel.gpu_index.is_none() || !tel.nvml_live {
        println!(
            "Skipping live NVIDIA hardware parity assertions on host without NVML GPU ({:?}).",
            tel.error
        );
        return;
    }
    assert!(
        tel.error.is_none(),
        "Read-only telemetry returned error: {:?}",
        tel.error
    );
    assert!(tel.power_limit_w > 0.0);
    assert!(tel.vram_total_gb > 0.0);
    assert!(tel.nvml_live, "Expected native nvml.dll telemetry on NVIDIA host");

    // Verify hidden nvidia-smi fallback agrees with NVML.
    let mut fallback = TelemetryReading::default();
    nvml::read_via_smi(&mut fallback).expect("nvidia-smi fallback failed");
    assert_eq!(fallback.gpu_uuid, tel.gpu_uuid);
    assert!((fallback.power_limit_w - tel.power_limit_w).abs() < 0.6);

    // Verify power plans & active plan match.
    let plans = hw.list_plans().expect("powercfg /list failed");
    let active = tel.plan.as_ref().expect("active plan missing");
    assert!(plans.iter().any(|p| p.id == active.id));

    // Readback AC values for active plan without mutating anything.
    let usb = hw
        .read_ac_value(
            active.id,
            PowerGuids::SUB_USB,
            PowerGuids::USB_SELECTIVE_SUSPEND,
        )
        .expect("USB selective suspend readback failed");
    let aspm = hw
        .read_ac_value(active.id, PowerGuids::SUB_PCIEXPRESS, PowerGuids::PCIE_ASPM)
        .expect("PCIe ASPM readback failed");
    let usb3 = hw
        .read_ac_value(active.id, PowerGuids::SUB_USB, PowerGuids::USB3_LPM)
        .expect("USB 3 LPM readback failed");

    println!(
        "Read-only audit: plan='{}' USB={} ASPM={} USB3_LPM={} CorsairFound={} CorsairSafe={} GPU={}°C {:.1}/{:.0}W {}MHz",
        active.name,
        usb,
        aspm,
        usb3,
        tel.io_audit.corsair_device_found,
        tel.io_audit.corsair_guard_ok,
        tel.temp_c,
        tel.power_w,
        tel.power_limit_w,
        tel.clock_mhz
    );
}
