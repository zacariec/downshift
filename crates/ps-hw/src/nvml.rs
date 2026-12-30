use crate::power::run_system32;
use crate::security::{self, system32_dir};
use libloading::Library;
use ps_core::hardware::{parse_nvidia_smi_csv, TelemetryReading};
use ps_core::{
    AdapterIdentity, DeviceCapabilities, GpuVendor, PciBusId, PowerValuesMw, SignalQuality,
};
use std::ffi::{c_char, c_int, c_uint, c_void, CStr};
use std::io;

#[repr(C)]
#[derive(Default)]
struct NvmlMemory {
    total: u64,
    free: u64,
    used: u64,
}

#[repr(C)]
#[derive(Default)]
struct NvmlUtilization {
    gpu: c_uint,
    memory: c_uint,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NvmlProcessInfoV2 {
    pid: c_uint,
    used_gpu_memory: u64,
    gpu_instance_id: c_uint,
    compute_instance_id: c_uint,
}

const NVML_ERROR_INSUFFICIENT_SIZE: c_int = 7;
const NVML_VALUE_NOT_AVAILABLE: u64 = u64::MAX;
const NVML_TEMPERATURE_THRESHOLD_SLOWDOWN: c_uint = 1;
const NVML_TEMPERATURE_THRESHOLD_GPU_MAX: c_uint = 3;

#[repr(C)]
#[derive(Clone, Copy)]
struct NvmlPciInfo {
    bus_id_legacy: [c_char; 16],
    domain: c_uint,
    bus: c_uint,
    device: c_uint,
    pci_device_id: c_uint,
    pci_sub_system_id: c_uint,
    bus_id: [c_char; 32],
}

impl Default for NvmlPciInfo {
    fn default() -> Self {
        Self {
            bus_id_legacy: [0; 16],
            domain: 0,
            bus: 0,
            device: 0,
            pci_device_id: 0,
            pci_sub_system_id: 0,
            bus_id: [0; 32],
        }
    }
}

type FnInit = unsafe extern "C" fn() -> c_int;
type FnShutdown = unsafe extern "C" fn() -> c_int;
type FnGetCount = unsafe extern "C" fn(*mut c_uint) -> c_int;
type FnGetHandle = unsafe extern "C" fn(c_uint, *mut *mut c_void) -> c_int;
type FnGetStr = unsafe extern "C" fn(*mut c_void, *mut c_char, c_uint) -> c_int;
type FnGetSysStr = unsafe extern "C" fn(*mut c_char, c_uint) -> c_int;
type FnGetTemp = unsafe extern "C" fn(*mut c_void, c_uint, *mut c_uint) -> c_int;
type FnGetU32 = unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_int;
type FnGetU32Pair = unsafe extern "C" fn(*mut c_void, *mut c_uint, *mut c_uint) -> c_int;
type FnGetClock = unsafe extern "C" fn(*mut c_void, c_uint, *mut c_uint) -> c_int;
type FnGetMem = unsafe extern "C" fn(*mut c_void, *mut NvmlMemory) -> c_int;
type FnGetUtil = unsafe extern "C" fn(*mut c_void, *mut NvmlUtilization) -> c_int;
type FnGetPci = unsafe extern "C" fn(*mut c_void, *mut NvmlPciInfo) -> c_int;
type FnGetComputeProcs = unsafe extern "C" fn(*mut c_void, *mut c_uint, *mut NvmlProcessInfoV2) -> c_int;
type FnSetU32 = unsafe extern "C" fn(*mut c_void, c_uint) -> c_int;
type FnSetLockedClocks = unsafe extern "C" fn(*mut c_void, c_uint, c_uint) -> c_int;
type FnResetLockedClocks = unsafe extern "C" fn(*mut c_void) -> c_int;

/// Cached NVML function pointers (read + optional write exports for Phase 4 elevated control).
struct NvmlFns {
    get_count: FnGetCount,
    get_handle: FnGetHandle,
    get_name: Option<FnGetStr>,
    get_uuid: Option<FnGetStr>,
    get_driver_version: Option<FnGetSysStr>,
    get_temp: Option<FnGetTemp>,
    get_temp_threshold: Option<FnGetTemp>,
    get_power: Option<FnGetU32>,
    get_limit: Option<FnGetU32>,
    get_default_limit: Option<FnGetU32>,
    get_limit_constraints: Option<FnGetU32Pair>,
    get_clock: Option<FnGetClock>,
    get_max_clock: Option<FnGetClock>,
    get_mem: Option<FnGetMem>,
    get_util: Option<FnGetUtil>,
    get_pstate: Option<FnGetU32>,
    get_pci_info: Option<FnGetPci>,
    get_compute_procs: Option<FnGetComputeProcs>,
    set_limit: Option<FnSetU32>,
    set_locked_clocks: Option<FnSetLockedClocks>,
    reset_locked_clocks: Option<FnResetLockedClocks>,
    shutdown: Option<FnShutdown>,
}

/// Partial, quality-tagged NVML sample distinguishing unknown (`None`) from `0`.
#[derive(Debug, Clone, Default)]
pub struct NvmlV3Sample {
    pub index: u32,
    pub name: String,
    pub uuid: Option<String>,
    pub pci_bus: Option<PciBusId>,
    pub temp_c: Option<f64>,
    pub temp_quality: SignalQuality,
    pub power_mw: Option<u32>,
    pub power_limit_mw: Option<u32>,
    pub clock_mhz: Option<u32>,
    pub pstate: Option<u8>,
    pub gpu_util_pct: Option<f64>,
    pub mem_util_pct: Option<f64>,
    pub compute_procs: Option<u32>,
    pub compute_vram_mb: Option<u64>,
    pub compute_pids: Vec<u32>,
    pub vram_used_mb: Option<u64>,
    pub vram_total_mb: Option<u64>,
    pub nvml_quality: SignalQuality,
}

fn cstr_to_string(buf: &[c_char]) -> String {
    unsafe { CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned() }
}

fn looks_integrated_or_laptop(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("laptop") || lower.contains("max-q") || lower.contains("mobile")
}

/// Universal in-process NVML reader & identity-verified writer.
/// - Zero RTX 5090 / model hardcodes.
/// - Caches DLL handle & exports per driver generation.
/// - Zero subprocess (`nvidia-smi.exe`) calls in the hot loop.
/// - Allows partial capability discovery and partial per-field sampling.
/// - Keeps exact milliwatts (`min_mw <= default_mw <= max_mw`).
/// - Write methods strictly require matching `AdapterIdentity` (UUID + PCI bus) and hardware bounds.
pub struct NvmlReader {
    lib: Option<Library>,
    fns: Option<NvmlFns>,
    cached_handles: Vec<(u32, String, Option<String>, *mut c_void)>,
    cached_bounds: Vec<(String, (u32, u32, u32))>,
    initialized: bool,
    unavailable: bool,
}

unsafe impl Send for NvmlReader {}

impl NvmlReader {
    pub fn new() -> Self {
        Self {
            lib: None,
            fns: None,
            cached_handles: Vec::new(),
            cached_bounds: Vec::new(),
            initialized: false,
            unavailable: false,
        }
    }

    fn ensure_loaded(&mut self) -> bool {
        if self.unavailable {
            return false;
        }
        if self.initialized && self.fns.is_some() {
            return true;
        }

        if self.lib.is_none() {
            let dll_path = system32_dir().join("nvml.dll");
            match unsafe { Library::new(&dll_path) } {
                Ok(lib) => self.lib = Some(lib),
                Err(_) => {
                    self.unavailable = true;
                    return false;
                }
            }
        }

        let Some(ref lib) = self.lib else {
            return false;
        };

        unsafe {
            if !self.initialized {
                let Ok(init) = lib.get::<FnInit>(b"nvmlInit_v2\0") else {
                    self.unavailable = true;
                    return false;
                };
                if init() != 0 {
                    return false;
                }
                self.initialized = true;
            }

            if self.fns.is_none() {
                let Ok(get_count) = lib.get::<FnGetCount>(b"nvmlDeviceGetCount_v2\0").map(|s| *s)
                else {
                    self.unavailable = true;
                    return false;
                };
                let Ok(get_handle) = lib
                    .get::<FnGetHandle>(b"nvmlDeviceGetHandleByIndex_v2\0")
                    .map(|s| *s)
                else {
                    self.unavailable = true;
                    return false;
                };
                self.fns = Some(NvmlFns {
                    get_count,
                    get_handle,
                    get_name: lib.get::<FnGetStr>(b"nvmlDeviceGetName\0").ok().map(|s| *s),
                    get_uuid: lib.get::<FnGetStr>(b"nvmlDeviceGetUUID\0").ok().map(|s| *s),
                    get_driver_version: lib
                        .get::<FnGetSysStr>(b"nvmlSystemGetDriverVersion\0")
                        .ok()
                        .map(|s| *s),
                    get_temp: lib
                        .get::<FnGetTemp>(b"nvmlDeviceGetTemperature\0")
                        .ok()
                        .map(|s| *s),
                    get_temp_threshold: lib
                        .get::<FnGetTemp>(b"nvmlDeviceGetTemperatureThreshold\0")
                        .ok()
                        .map(|s| *s),
                    get_power: lib
                        .get::<FnGetU32>(b"nvmlDeviceGetPowerUsage\0")
                        .ok()
                        .map(|s| *s),
                    get_limit: lib
                        .get::<FnGetU32>(b"nvmlDeviceGetPowerManagementLimit\0")
                        .ok()
                        .map(|s| *s),
                    get_default_limit: lib
                        .get::<FnGetU32>(b"nvmlDeviceGetPowerManagementDefaultLimit\0")
                        .ok()
                        .map(|s| *s),
                    get_limit_constraints: lib
                        .get::<FnGetU32Pair>(b"nvmlDeviceGetPowerManagementLimitConstraints\0")
                        .ok()
                        .map(|s| *s),
                    get_clock: lib
                        .get::<FnGetClock>(b"nvmlDeviceGetClockInfo\0")
                        .ok()
                        .map(|s| *s),
                    get_max_clock: lib
                        .get::<FnGetClock>(b"nvmlDeviceGetMaxClockInfo\0")
                        .ok()
                        .map(|s| *s),
                    get_mem: lib
                        .get::<FnGetMem>(b"nvmlDeviceGetMemoryInfo\0")
                        .ok()
                        .map(|s| *s),
                    get_util: lib
                        .get::<FnGetUtil>(b"nvmlDeviceGetUtilizationRates\0")
                        .ok()
                        .map(|s| *s),
                    get_pstate: lib
                        .get::<FnGetU32>(b"nvmlDeviceGetPerformanceState\0")
                        .ok()
                        .map(|s| *s),
                    get_pci_info: lib
                        .get::<FnGetPci>(b"nvmlDeviceGetPciInfo_v3\0")
                        .or_else(|_| lib.get::<FnGetPci>(b"nvmlDeviceGetPciInfo_v2\0"))
                        .ok()
                        .map(|s| *s),
                    get_compute_procs: lib
                        .get::<FnGetComputeProcs>(b"nvmlDeviceGetComputeRunningProcesses_v3\0")
                        .or_else(|_| {
                            lib.get::<FnGetComputeProcs>(b"nvmlDeviceGetComputeRunningProcesses_v2\0")
                        })
                        .ok()
                        .map(|s| *s),
                    set_limit: lib
                        .get::<FnSetU32>(b"nvmlDeviceSetPowerManagementLimit\0")
                        .ok()
                        .map(|s| *s),
                    set_locked_clocks: lib
                        .get::<FnSetLockedClocks>(b"nvmlDeviceSetGpuLockedClocks\0")
                        .ok()
                        .map(|s| *s),
                    reset_locked_clocks: lib
                        .get::<FnResetLockedClocks>(b"nvmlDeviceResetGpuLockedClocks\0")
                        .ok()
                        .map(|s| *s),
                    shutdown: lib.get::<FnShutdown>(b"nvmlShutdown\0").ok().map(|s| *s),
                });
            }
        }

        true
    }

    fn refresh_handles_if_empty(&mut self) {
        if !self.cached_handles.is_empty() {
            return;
        }
        let Some(ref fns) = self.fns else {
            return;
        };
        let mut count = 0u32;
        if unsafe { (fns.get_count)(&mut count) } != 0 {
            return;
        }
        for i in 0..count {
            let mut dev: *mut c_void = std::ptr::null_mut();
            if unsafe { (fns.get_handle)(i, &mut dev) } != 0 || dev.is_null() {
                continue;
            }
            let name = if let Some(get_name) = fns.get_name {
                let mut buf = [0 as c_char; 160];
                if unsafe { get_name(dev, buf.as_mut_ptr(), buf.len() as c_uint) } == 0 {
                    cstr_to_string(&buf)
                } else {
                    format!("NVIDIA GPU {i}")
                }
            } else {
                format!("NVIDIA GPU {i}")
            };
            let uuid = if let Some(get_uuid) = fns.get_uuid {
                let mut buf = [0 as c_char; 128];
                if unsafe { get_uuid(dev, buf.as_mut_ptr(), buf.len() as c_uint) } == 0 {
                    let s = cstr_to_string(&buf);
                    if s.is_empty() {
                        None
                    } else {
                        Some(s)
                    }
                } else {
                    None
                }
            } else {
                None
            };
            self.cached_handles.push((i, name, uuid, dev));
        }
    }

    /// Discover all NVIDIA GPUs and their independent read-only capabilities.
    /// Zero test writes, zero model hardcodes, partial results preserved.
    pub fn discover_capabilities(&mut self) -> Vec<DeviceCapabilities> {
        if !self.ensure_loaded() {
            return Vec::new();
        }
        self.cached_handles.clear();
        self.cached_bounds.clear();
        self.refresh_handles_if_empty();

        let Some(ref fns) = self.fns else {
            return Vec::new();
        };

        let elevated = security::is_process_elevated();

        let driver_generation = fns.get_driver_version.and_then(|f| {
            let mut buf = [0 as c_char; 96];
            if unsafe { f(buf.as_mut_ptr(), buf.len() as c_uint) } == 0 {
                let s = cstr_to_string(&buf);
                if s.is_empty() { None } else { Some(s) }
            } else {
                None
            }
        });

        let mut out = Vec::with_capacity(self.cached_handles.len());
        for (idx, name, uuid, dev) in &self.cached_handles {
            let mut caps = DeviceCapabilities {
                vendor: GpuVendor::Nvidia,
                name: name.clone(),
                uuid: uuid.clone().unwrap_or_default(),
                index: *idx,
                driver_generation: driver_generation.clone(),
                is_laptop_or_integrated: looks_integrated_or_laptop(name),
                can_set_power_limit: false,
                can_lock_clocks: false,
                ..Default::default()
            };

            if let Some(get_pci) = fns.get_pci_info {
                let mut pci = NvmlPciInfo::default();
                if unsafe { get_pci(*dev, &mut pci) } == 0 {
                    caps.pci_bus = Some(PciBusId {
                        domain: pci.domain,
                        bus: pci.bus,
                        device: pci.device,
                        function: 0,
                    });
                }
            }

            if let (Some(get_constraints), Some(get_def)) =
                (fns.get_limit_constraints, fns.get_default_limit)
            {
                let mut min_mw = 0u32;
                let mut max_mw = 0u32;
                let mut def_mw = 0u32;
                if unsafe { get_constraints(*dev, &mut min_mw, &mut max_mw) } == 0
                    && unsafe { get_def(*dev, &mut def_mw) } == 0
                    && min_mw > 0
                    && min_mw <= def_mw
                    && def_mw <= max_mw
                {
                    caps.min_power_mw = Some(min_mw);
                    caps.default_power_mw = Some(def_mw);
                    caps.max_power_mw = Some(max_mw);
                    if !caps.uuid.is_empty() {
                        self.cached_bounds
                            .push((caps.uuid.clone(), (min_mw, def_mw, max_mw)));
                    }
                }
            }

            if let Some(get_limit) = fns.get_limit {
                let mut cur_mw = 0u32;
                if unsafe { get_limit(*dev, &mut cur_mw) } == 0 && cur_mw > 0 {
                    caps.current_power_limit_mw = Some(cur_mw);
                }
            }

            if let Some(get_max_clk) = fns.get_max_clock {
                let mut max_mhz = 0u32;
                if unsafe { get_max_clk(*dev, 0, &mut max_mhz) } == 0 && max_mhz > 0 {
                    caps.max_clock_mhz = Some(max_mhz);
                }
            }

            if let Some(get_mem) = fns.get_mem {
                let mut mem = NvmlMemory::default();
                if unsafe { get_mem(*dev, &mut mem) } == 0 && mem.total > 0 {
                    caps.vram_total_mb = Some(mem.total / (1024 * 1024));
                }
            }

            if let Some(get_temp) = fns.get_temp {
                let mut t = 0u32;
                caps.can_query_temp = unsafe { get_temp(*dev, 0, &mut t) } == 0;
            }
            if let Some(get_thresh) = fns.get_temp_threshold {
                let mut t_max = 0u32;
                if unsafe { get_thresh(*dev, NVML_TEMPERATURE_THRESHOLD_GPU_MAX, &mut t_max) } == 0 {
                    let v = f64::from(t_max);
                    if (65.0..=100.0).contains(&v) {
                        caps.thermal_target_c = Some(v);
                    }
                }
                let mut t_slow = 0u32;
                if unsafe { get_thresh(*dev, NVML_TEMPERATURE_THRESHOLD_SLOWDOWN, &mut t_slow) } == 0
                {
                    let v = f64::from(t_slow);
                    if (75.0..=110.0).contains(&v) {
                        caps.thermal_slowdown_c = Some(v);
                    }
                }
                if caps.thermal_target_c.is_none() {
                    if let Some(slow_c) = caps.thermal_slowdown_c {
                        caps.thermal_target_c = Some((slow_c - 10.0).clamp(70.0, 95.0));
                    }
                }
            }
            if let Some(get_power) = fns.get_power {
                let mut p = 0u32;
                caps.can_query_power = unsafe { get_power(*dev, &mut p) } == 0;
            }
            if let Some(get_clock) = fns.get_clock {
                let mut c = 0u32;
                caps.can_query_clock = unsafe { get_clock(*dev, 0, &mut c) } == 0;
            }
            if let Some(get_util) = fns.get_util {
                let mut u = NvmlUtilization::default();
                caps.can_query_util = unsafe { get_util(*dev, &mut u) } == 0;
            }
            if let Some(get_pstate) = fns.get_pstate {
                let mut ps = 0u32;
                caps.can_query_pstate = unsafe { get_pstate(*dev, &mut ps) } == 0;
            }

            caps.can_set_power_limit = elevated
                && !caps.is_laptop_or_integrated
                && caps.has_valid_power_envelope()
                && fns.set_limit.is_some();
            caps.can_lock_clocks = elevated
                && !caps.is_laptop_or_integrated
                && caps.max_clock_mhz.is_some()
                && fns.set_locked_clocks.is_some()
                && fns.reset_locked_clocks.is_some();

            out.push(caps);
        }

        out
    }

    /// Partial, non-throwing v3 read-only sample using cached NVML handles and exports.
    /// Zero subprocesses, zero model hardcodes, unknown fields remain `None`.
    pub fn sample_v3(&mut self, target_uuid: Option<&str>) -> Option<NvmlV3Sample> {
        self.sample_v3_with_options(target_uuid, true)
    }

    /// Partial, non-throwing v3 read-only sample with optional compute-process enumeration.
    /// When `include_compute_procs` is `false`, skips `nvmlDeviceGetComputeRunningProcesses_*`
    /// completely to avoid driver/kernel stalls during active gameplay.
    pub fn sample_v3_with_options(
        &mut self,
        target_uuid: Option<&str>,
        include_compute_procs: bool,
    ) -> Option<NvmlV3Sample> {
        if !self.ensure_loaded() {
            return None;
        }
        self.refresh_handles_if_empty();
        if self.cached_handles.is_empty() {
            return None;
        }
        let Some(ref fns) = self.fns else {
            return None;
        };

        let chosen = if let Some(uuid) = target_uuid {
            self.cached_handles
                .iter()
                .find(|(_, _, u, _)| u.as_deref() == Some(uuid))?
        } else {
            self.cached_handles
                .iter()
                .find(|(_, name, _, _)| !looks_integrated_or_laptop(name))
                .unwrap_or(&self.cached_handles[0])
        };

        let (idx, name, uuid, dev) = chosen;
        let mut s = NvmlV3Sample {
            index: *idx,
            name: name.clone(),
            uuid: uuid.clone(),
            temp_quality: SignalQuality::Unavailable,
            nvml_quality: SignalQuality::Unavailable,
            ..Default::default()
        };

        let mut any_ok = false;

        if let Some(get_pci) = fns.get_pci_info {
            let mut pci = NvmlPciInfo::default();
            if unsafe { get_pci(*dev, &mut pci) } == 0 {
                s.pci_bus = Some(PciBusId {
                    domain: pci.domain,
                    bus: pci.bus,
                    device: pci.device,
                    function: 0,
                });
            }
        }

        if let Some(get_temp) = fns.get_temp {
            let mut temp = 0u32;
            if unsafe { get_temp(*dev, 0, &mut temp) } == 0 {
                s.temp_c = Some(f64::from(temp));
                s.temp_quality = SignalQuality::Fresh;
                any_ok = true;
            }
        }

        if let Some(get_power) = fns.get_power {
            let mut power_mw = 0u32;
            if unsafe { get_power(*dev, &mut power_mw) } == 0 {
                s.power_mw = Some(power_mw);
                any_ok = true;
            }
        }

        if let Some(get_limit) = fns.get_limit {
            let mut limit_mw = 0u32;
            if unsafe { get_limit(*dev, &mut limit_mw) } == 0 {
                s.power_limit_mw = Some(limit_mw);
                any_ok = true;
            }
        }

        if let Some(get_clock) = fns.get_clock {
            let mut clock_mhz = 0u32;
            if unsafe { get_clock(*dev, 0, &mut clock_mhz) } == 0 {
                s.clock_mhz = Some(clock_mhz);
                any_ok = true;
            }
        }

        if let Some(get_pstate) = fns.get_pstate {
            let mut ps = 0u32;
            if unsafe { get_pstate(*dev, &mut ps) } == 0 && ps <= 15 {
                s.pstate = Some(ps as u8);
                any_ok = true;
            }
        }

        if let Some(get_util) = fns.get_util {
            let mut util = NvmlUtilization::default();
            if unsafe { get_util(*dev, &mut util) } == 0 {
                s.gpu_util_pct = Some(f64::from(util.gpu.min(100)));
                s.mem_util_pct = Some(f64::from(util.memory.min(100)));
                any_ok = true;
            }
        }

        if include_compute_procs {
            if let Some(get_procs) = fns.get_compute_procs {
                let mut buf = vec![NvmlProcessInfoV2::default(); 32];
                let mut count = buf.len() as c_uint;
                let mut rc = unsafe { get_procs(*dev, &mut count, buf.as_mut_ptr()) };
                if rc == NVML_ERROR_INSUFFICIENT_SIZE && count > 0 {
                    let needed = (count as usize).min(256);
                    buf.resize(needed, NvmlProcessInfoV2::default());
                    count = needed as c_uint;
                    rc = unsafe { get_procs(*dev, &mut count, buf.as_mut_ptr()) };
                }
                if rc == 0 {
                    let n = (count as usize).min(buf.len());
                    let mut total_bytes = 0u64;
                    let mut pids = Vec::with_capacity(n);
                    for info in &buf[..n] {
                        if info.pid != 0 {
                            pids.push(info.pid);
                        }
                        if info.used_gpu_memory != NVML_VALUE_NOT_AVAILABLE {
                            total_bytes = total_bytes.saturating_add(info.used_gpu_memory);
                        }
                    }
                    s.compute_procs = Some(n as u32);
                    s.compute_vram_mb = Some(total_bytes / (1024 * 1024));
                    s.compute_pids = pids;
                    any_ok = true;
                }
            }
        }

        if let Some(get_mem) = fns.get_mem {
            let mut mem = NvmlMemory::default();
            if unsafe { get_mem(*dev, &mut mem) } == 0 {
                s.vram_used_mb = Some(mem.used / (1024 * 1024));
                s.vram_total_mb = Some(mem.total / (1024 * 1024));
                any_ok = true;
            }
        }

        if any_ok {
            s.nvml_quality = SignalQuality::Fresh;
            Some(s)
        } else {
            None
        }
    }

    /// Resolve an NVML handle strictly by `adapter.uuid` (and `adapter.pci_bus` when both known).
    /// Never resolves by raw GPU index!
    fn resolve_handle_strict(&mut self, adapter: &AdapterIdentity) -> io::Result<*mut c_void> {
        if adapter.uuid.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Adapter UUID is required for NVML identity-verified operations.",
            ));
        }
        if !self.ensure_loaded() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "NVML library is unavailable.",
            ));
        }
        self.refresh_handles_if_empty();
        let Some(ref fns) = self.fns else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "NVML functions are unavailable.",
            ));
        };

        let found = self
            .cached_handles
            .iter()
            .find(|(_, _, u, _)| u.as_deref() == Some(adapter.uuid.as_str()))
            .map(|(_, _, _, dev)| *dev)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("GPU UUID {} not found in NVML.", adapter.uuid),
                )
            })?;

        if let (Some(expected_pci), Some(get_pci)) = (adapter.pci_bus, fns.get_pci_info) {
            let mut pci = NvmlPciInfo::default();
            if unsafe { get_pci(found, &mut pci) } == 0 {
                let live_pci = PciBusId {
                    domain: pci.domain,
                    bus: pci.bus,
                    device: pci.device,
                    function: 0,
                };
                if live_pci != expected_pci {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "PCI bus mismatch for GPU {}: expected {}, live {}.",
                            adapter.uuid,
                            expected_pci.format_bdf(),
                            live_pci.format_bdf()
                        ),
                    ));
                }
            }
        }

        Ok(found)
    }

    fn power_bounds_for(&mut self, adapter: &AdapterIdentity, dev: *mut c_void) -> io::Result<(u32, u32, u32)> {
        if let Some((_, b)) = self.cached_bounds.iter().find(|(u, _)| u == &adapter.uuid) {
            return Ok(*b);
        }
        let Some(ref fns) = self.fns else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "NVML functions unavailable."));
        };
        let (Some(get_constraints), Some(get_def)) =
            (fns.get_limit_constraints, fns.get_default_limit)
        else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "NVML power limit constraint exports unavailable.",
            ));
        };
        let mut min_mw = 0u32;
        let mut max_mw = 0u32;
        let mut def_mw = 0u32;
        let rc_c = unsafe { get_constraints(dev, &mut min_mw, &mut max_mw) };
        let rc_d = unsafe { get_def(dev, &mut def_mw) };
        if rc_c != 0 || rc_d != 0 || min_mw == 0 || min_mw > def_mw || def_mw > max_mw {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Invalid NVML power bounds (rc={rc_c}/{rc_d})."),
            ));
        }
        let bounds = (min_mw, def_mw, max_mw);
        self.cached_bounds.push((adapter.uuid.clone(), bounds));
        Ok(bounds)
    }

    /// Set power management limit (milliwatts) strictly within `[min_mw, default_mw]`.
    pub fn set_power_limit_mw(&mut self, adapter: &AdapterIdentity, mw: u32) -> io::Result<()> {
        let dev = self.resolve_handle_strict(adapter)?;
        let (min_mw, def_mw, _max_mw) = self.power_bounds_for(adapter, dev)?;
        if mw < min_mw || mw > def_mw {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Requested power limit {mw} mW is outside safe bounds [{min_mw}, {def_mw}] mW."
                ),
            ));
        }
        let set_limit = self
            .fns
            .as_ref()
            .and_then(|f| f.set_limit)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "nvmlDeviceSetPowerManagementLimit export unavailable.",
                )
            })?;
        let rc = unsafe { set_limit(dev, mw) };
        if rc != 0 {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("nvmlDeviceSetPowerManagementLimit({mw} mW) failed (NVML error {rc})."),
            ));
        }
        Ok(())
    }

    /// Set locked GPU graphics clock range in MHz.
    /// If `min_mhz == 0` returns NVML invalid-argument (`2`), retries once with `(180.min(max_mhz), max_mhz)`.
    pub fn set_gpu_locked_clocks(
        &mut self,
        adapter: &AdapterIdentity,
        min_mhz: u32,
        max_mhz: u32,
    ) -> io::Result<()> {
        let dev = self.resolve_handle_strict(adapter)?;
        let set_locked = self
            .fns
            .as_ref()
            .and_then(|f| f.set_locked_clocks)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "nvmlDeviceSetGpuLockedClocks export unavailable.",
                )
            })?;
        let clamped_min = min_mhz.min(max_mhz);
        let mut rc = unsafe { set_locked(dev, clamped_min, max_mhz) };
        if rc == 2 && clamped_min == 0 {
            let fallback_min = 180u32.min(max_mhz);
            rc = unsafe { set_locked(dev, fallback_min, max_mhz) };
        }
        if rc != 0 {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!(
                    "nvmlDeviceSetGpuLockedClocks({clamped_min}, {max_mhz}) failed (NVML error {rc})."
                ),
            ));
        }
        Ok(())
    }

    /// Reset any locked GPU graphics clocks back to driver automatic control.
    pub fn reset_gpu_locked_clocks(&mut self, adapter: &AdapterIdentity) -> io::Result<()> {
        let dev = self.resolve_handle_strict(adapter)?;
        let reset_locked = self
            .fns
            .as_ref()
            .and_then(|f| f.reset_locked_clocks)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "nvmlDeviceResetGpuLockedClocks export unavailable.",
                )
            })?;
        let rc = unsafe { reset_locked(dev) };
        if rc != 0 {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("nvmlDeviceResetGpuLockedClocks failed (NVML error {rc})."),
            ));
        }
        Ok(())
    }

    /// Read back live hardware `power_limit_mw` paired with caller-tracked clock-lock state
    /// (NVML has no universal readback for locked clocks).
    pub fn read_back(
        &mut self,
        adapter: &AdapterIdentity,
        tracked_clock_locked: bool,
        tracked_min: Option<u32>,
        tracked_max: Option<u32>,
    ) -> io::Result<PowerValuesMw> {
        let dev = self.resolve_handle_strict(adapter)?;
        let get_limit = self.fns.as_ref().and_then(|f| f.get_limit);
        let mut power_limit_mw = None;
        if let Some(f) = get_limit {
            let mut cur_mw = 0u32;
            let rc = unsafe { f(dev, &mut cur_mw) };
            if rc != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    format!("nvmlDeviceGetPowerManagementLimit readback failed (NVML error {rc})."),
                ));
            }
            if cur_mw > 0 {
                power_limit_mw = Some(cur_mw);
            }
        }
        Ok(PowerValuesMw {
            power_limit_mw,
            min_clock_mhz: tracked_min,
            max_clock_mhz: tracked_max,
            clock_locked: tracked_clock_locked,
        })
    }

    /// Backwards-compatible v2 read helper backed by universal `sample_v3` (zero RTX 5090 hardcode).
    pub fn try_read(&mut self, r: &mut TelemetryReading) -> bool {
        let Some(s) = self.sample_v3(None) else {
            return false;
        };
        r.gpu_index = Some(s.index);
        r.gpu_name = s.name;
        r.gpu_uuid = s.uuid.unwrap_or_default();
        if let Some(t) = s.temp_c {
            r.temp_c = t;
        }
        if let Some(p) = s.power_mw {
            r.power_w = f64::from(p) / 1000.0;
        }
        if let Some(l) = s.power_limit_mw {
            r.power_limit_w = f64::from(l) / 1000.0;
        }
        if let Some(c) = s.clock_mhz {
            r.clock_mhz = c;
        }
        if let Some(u) = s.gpu_util_pct {
            r.gpu_util_pct = u;
        }
        if let Some(used_mb) = s.vram_used_mb {
            r.vram_used_gb = used_mb as f64 / 1024.0;
        }
        if let Some(total_mb) = s.vram_total_mb {
            r.vram_total_gb = total_mb as f64 / 1024.0;
        }
        true
    }
}

impl Drop for NvmlReader {
    fn drop(&mut self) {
        if self.initialized {
            if let Some(ref fns) = self.fns {
                if let Some(shutdown) = fns.shutdown {
                    unsafe {
                        let _ = shutdown();
                    }
                }
            }
            self.initialized = false;
        }
        self.cached_handles.clear();
        self.cached_bounds.clear();
        self.fns = None;
    }
}

/// Explicit standalone diagnostic helper — NEVER called from the live v3 hot loop!
pub fn read_via_smi(r: &mut TelemetryReading) -> io::Result<()> {
    let out = run_system32(
        "nvidia-smi.exe",
        &[
            "--query-gpu=index,uuid,name,temperature.gpu,power.draw,power.limit,clocks.gr,utilization.gpu,memory.used,memory.total".into(),
            "--format=csv,noheader,nounits".into(),
        ],
    )?;
    parse_nvidia_smi_csv(r, &out)
}
