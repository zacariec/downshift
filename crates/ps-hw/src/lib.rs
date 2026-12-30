pub mod cpu_proc;
pub mod etw_fps;
pub mod io_guard;
pub mod nvml;
pub mod pdh_gpu;
pub mod power;
pub mod security;

pub use cpu_proc::enable_background_thread_eco_qos;
use cpu_proc::{CpuSample, PerCoreCpuSampler};
use etw_fps::{EtwFpsMonitor, FpsMetrics};
use nvml::{NvmlReader, NvmlV3Sample};
use pdh_gpu::{AdapterEngineMap, PdhGpuSensor};
use ps_core::{
    AdapterIdentity, DeviceCapabilities, DisplayInfo, ForegroundContext, FpsQuality,
    HardwareBackend, IoAuditStatus, PowerGuids, PowerPlan, PowerValuesMw, ProcessSnapshot,
    TelemetryReading, WriteGate,
};
use std::io;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

pub struct WindowsHardware {
    writable: bool,
    nvml: Mutex<NvmlReader>,
    cpu: Mutex<PerCoreCpuSampler>,
    pdh: Option<Mutex<PdhGpuSensor>>,
    etw: Option<EtwFpsMonitor>,
}

impl WindowsHardware {
    pub fn new(enable_writes: bool, enable_etw: bool) -> Self {
        let elevated = security::is_process_elevated();
        let writable = enable_writes && elevated;
        let etw = if enable_etw && elevated {
            EtwFpsMonitor::start().ok()
        } else {
            None
        };
        Self {
            writable,
            nvml: Mutex::new(NvmlReader::new()),
            cpu: Mutex::new(PerCoreCpuSampler::new()),
            pdh: None,
            etw,
        }
    }

    /// Construct a strictly observe-only v3 hardware observer (zero writes ever!).
    pub fn new_observe_only(enable_pdh: bool, enable_etw: bool) -> Self {
        Self::new_v3(false, enable_pdh, enable_etw)
    }

    /// Construct a v3 hardware backend. Hardware writes are strictly gated by
    /// `enable_writes && security::is_process_elevated()`.
    pub fn new_v3(enable_writes: bool, enable_pdh: bool, enable_etw: bool) -> Self {
        let elevated = security::is_process_elevated();
        let writable = enable_writes && elevated;
        let etw = if enable_etw && elevated {
            EtwFpsMonitor::start().ok()
        } else {
            None
        };
        let pdh = if enable_pdh {
            Some(Mutex::new(PdhGpuSensor::new()))
        } else {
            None
        };
        Self {
            writable,
            nvml: Mutex::new(NvmlReader::new()),
            cpu: Mutex::new(PerCoreCpuSampler::new()),
            pdh,
            etw,
        }
    }

    pub fn is_writable(&self) -> bool {
        self.writable && self.is_elevated()
    }

    pub fn etw_active(&self) -> bool {
        self.etw.is_some()
    }

    pub fn discover_gpu_capabilities(&self) -> Vec<DeviceCapabilities> {
        self.nvml
            .lock()
            .map(|mut r| r.discover_capabilities())
            .unwrap_or_default()
    }

    pub fn sample_nvml_v3(&self, target_uuid: Option<&str>) -> Option<NvmlV3Sample> {
        self.sample_nvml_v3_with_options(target_uuid, true)
    }

    pub fn sample_nvml_v3_with_options(
        &self,
        target_uuid: Option<&str>,
        include_compute_procs: bool,
    ) -> Option<NvmlV3Sample> {
        self.nvml
            .lock()
            .ok()
            .and_then(|mut r| r.sample_v3_with_options(target_uuid, include_compute_procs))
    }

    pub fn sample_cpu_v3(&self) -> CpuSample {
        self.cpu
            .lock()
            .map(|mut s| s.sample_v3())
            .unwrap_or_default()
    }

    pub fn sample_pdh(&self) -> Option<AdapterEngineMap> {
        self.pdh
            .as_ref()
            .and_then(|m| m.lock().ok().map(|mut s| s.sample()))
    }

    pub fn sample_fps_metrics(&self, pid: u32, start_time_100ns: Option<u64>) -> FpsMetrics {
        match &self.etw {
            Some(etw) => etw.metrics_for_pid(pid, start_time_100ns),
            None => FpsMetrics::unavailable(FpsQuality::Unavailable, 0, 0),
        }
    }

    pub fn inspect_foreground(&self) -> ForegroundContext {
        cpu_proc::inspect_foreground()
    }

    pub fn enumerate_displays(&self) -> Vec<DisplayInfo> {
        cpu_proc::enumerate_displays()
    }

    pub fn user_idle_secs(&self) -> Option<u64> {
        cpu_proc::user_idle_secs()
    }

    pub fn scan_background_ai_processes(&self) -> Vec<(u32, String)> {
        cpu_proc::scan_background_ai_processes()
    }
}

impl HardwareBackend for WindowsHardware {
    fn is_elevated(&self) -> bool {
        security::is_process_elevated()
    }

    fn boot_stamp(&self) -> i64 {
        security::boot_stamp()
    }

    fn read_telemetry(&self) -> TelemetryReading {
        let mut r = TelemetryReading::default();

        match power::active_plan() {
            Ok(plan) => {
                r.io_audit = self.audit_io_pack(Some(&plan));
                r.plan = Some(plan);
            }
            Err(e) => r.error = Some(e.to_string()),
        }

        let procs = cpu_proc::snapshot_processes();
        r.wow_running = procs
            .running_exes
            .iter()
            .any(|e| ps_core::profile::is_wow_process_name(e));

        if let Ok(mut sampler) = self.cpu.lock() {
            r.top_cpu_pct = sampler.sample_top_core_pct();
        }

        if let (Some(etw), Some(pid)) = (&self.etw, procs.foreground_pid) {
            r.etw_fps = etw.fps_for_pid(pid);
        }

        // Hot loop uses in-process NVML only — zero `nvidia-smi.exe` subprocesses!
        let gpu_ok = self
            .nvml
            .lock()
            .map(|mut reader| {
                if reader.try_read(&mut r) {
                    r.nvml_live = true;
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false);

        if !gpu_ok {
            r.nvml_live = false;
            r.gpu_index = None;
            r.error = Some("NVML telemetry is unavailable.".into());
            return r;
        }

        if r.power_limit_w <= 0.0 || r.gpu_index.is_none() {
            r.error = Some("The driver did not report a usable GPU limit.".into());
            r.gpu_index = None;
        }
        r
    }

    fn list_plans(&self) -> io::Result<Vec<PowerPlan>> {
        let out = power::run_system32("powercfg.exe", &["/list".into()])?;
        PowerPlan::parse_list(&out)
    }

    fn read_ac_value(&self, plan: Uuid, group: Uuid, setting: Uuid) -> io::Result<u32> {
        power::read_ac_value(plan, group, setting)
    }

    fn run_powercfg(&self, args: &[String]) -> io::Result<String> {
        if !self.writable || !self.is_elevated() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Administrator access is required.",
            ));
        }
        power::run_system32("powercfg.exe", args)
    }

    fn run_nvidia_smi(&self, args: &[String]) -> io::Result<String> {
        if !self.writable || !self.is_elevated() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Administrator access is required.",
            ));
        }
        power::run_system32("nvidia-smi.exe", args)
    }

    fn is_wow_running(&self) -> bool {
        let procs = cpu_proc::snapshot_processes();
        procs
            .running_exes
            .iter()
            .any(|e| ps_core::profile::is_wow_process_name(e))
    }

    fn snapshot_processes(&self) -> ProcessSnapshot {
        cpu_proc::snapshot_processes()
    }

    fn audit_io_pack(&self, active_plan: Option<&PowerPlan>) -> IoAuditStatus {
        let owned_plan;
        let plan = match active_plan {
            Some(p) => Some(p),
            None => {
                owned_plan = power::active_plan().ok();
                owned_plan.as_ref()
            }
        };

        let (usb_off, aspm_off, usb3_off, balanced_ok) = if let Some(p) = plan {
            let usb = power::read_ac_value(
                p.id,
                PowerGuids::SUB_USB,
                PowerGuids::USB_SELECTIVE_SUSPEND,
            )
            .map(|v| v == 0)
            .unwrap_or(false);
            let aspm =
                power::read_ac_value(p.id, PowerGuids::SUB_PCIEXPRESS, PowerGuids::PCIE_ASPM)
                    .map(|v| v == 0)
                    .unwrap_or(false);
            let usb3 = power::read_ac_value(p.id, PowerGuids::SUB_USB, PowerGuids::USB3_LPM)
                .map(|v| v == 0)
                .unwrap_or(false);
            let bal = p.id != PowerGuids::HIGH_PERF;
            (usb, aspm, usb3, bal)
        } else {
            (false, false, false, false)
        };

        let (corsair_found, corsair_ok) = io_guard::audit_corsair_slipstream();
        IoAuditStatus {
            usb_selective_suspend_off: usb_off,
            pcie_aspm_off: aspm_off,
            usb3_lpm_off: usb3_off,
            corsair_device_found: corsair_found,
            corsair_guard_ok: corsair_ok,
            balanced_core_parking_ok: balanced_ok,
        }
    }

    fn apply_corsair_hid_guard(&self, disable_power_mgmt: bool) -> io::Result<bool> {
        if !self.writable || !self.is_elevated() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Administrator access is required.",
            ));
        }
        io_guard::apply_corsair_slipstream_guard(disable_power_mgmt)
    }
}

/// Identity-verified, elevation-gated NVML `WriteGate` implementation for Phase 4 live control.
/// Tracks app-owned locked-clock state because NVML exposes no universal locked-clock readback.
pub struct NvmlWriteGate {
    hw: Arc<WindowsHardware>,
    tracked_clock: Mutex<(bool, Option<u32>, Option<u32>)>,
}

impl NvmlWriteGate {
    pub fn new(hw: Arc<WindowsHardware>) -> Self {
        Self {
            hw,
            tracked_clock: Mutex::new((false, None, None)),
        }
    }
}

impl WriteGate for NvmlWriteGate {
    fn can_write(&self) -> bool {
        self.hw.is_writable()
    }

    fn writer_name(&self) -> &'static str {
        "NvmlWriteGate"
    }

    fn set_power_limit_mw(&self, adapter: &AdapterIdentity, mw: u32) -> io::Result<()> {
        if !self.can_write() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "NVML write gate is closed (requires elevation and live mode).",
            ));
        }
        let mut nvml = self
            .hw
            .nvml
            .lock()
            .map_err(|_| io::Error::new(io::ErrorKind::Other, "NVML mutex poisoned."))?;
        nvml.set_power_limit_mw(adapter, mw)
    }

    fn set_gpu_locked_clocks(
        &self,
        adapter: &AdapterIdentity,
        min_mhz: u32,
        max_mhz: u32,
    ) -> io::Result<()> {
        if !self.can_write() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "NVML write gate is closed (requires elevation and live mode).",
            ));
        }
        let mut nvml = self
            .hw
            .nvml
            .lock()
            .map_err(|_| io::Error::new(io::ErrorKind::Other, "NVML mutex poisoned."))?;
        nvml.set_gpu_locked_clocks(adapter, min_mhz, max_mhz)?;
        if let Ok(mut tc) = self.tracked_clock.lock() {
            *tc = (true, Some(min_mhz.min(max_mhz)), Some(max_mhz));
        }
        Ok(())
    }

    fn reset_gpu_locked_clocks(&self, adapter: &AdapterIdentity) -> io::Result<()> {
        if !self.can_write() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "NVML write gate is closed (requires elevation and live mode).",
            ));
        }
        let mut nvml = self
            .hw
            .nvml
            .lock()
            .map_err(|_| io::Error::new(io::ErrorKind::Other, "NVML mutex poisoned."))?;
        nvml.reset_gpu_locked_clocks(adapter)?;
        if let Ok(mut tc) = self.tracked_clock.lock() {
            *tc = (false, None, None);
        }
        Ok(())
    }

    fn read_back(&self, adapter: &AdapterIdentity) -> io::Result<PowerValuesMw> {
        let (locked, min_clk, max_clk) = self
            .tracked_clock
            .lock()
            .map(|g| *g)
            .unwrap_or((false, None, None));
        let mut nvml = self
            .hw
            .nvml
            .lock()
            .map_err(|_| io::Error::new(io::ErrorKind::Other, "NVML mutex poisoned."))?;
        nvml.read_back(adapter, locked, min_clk, max_clk)
    }
}
