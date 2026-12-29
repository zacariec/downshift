use crate::profile::{
    is_managed_plan_name, is_wow_process_name, PowerGuids, ProfileId, CS2_PLAN_NAME, HOT_PLAN_NAME,
};
use crate::state::{compute_boot_stamp, SavedState};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io;
use std::sync::Mutex;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PowerPlan {
    pub id: Uuid,
    pub name: String,
}

impl PowerPlan {
    pub fn parse_list(output: &str) -> io::Result<Vec<PowerPlan>> {
        let mut plans = Vec::new();
        for line in output.lines() {
            let trimmed = line.trim();
            // Match `Power Scheme GUID: <uuid>  (<name>) [*]`
            if let Some(idx) = trimmed.find(':') {
                let rest = trimmed[idx + 1..].trim();
                let mut parts = rest.splitn(2, char::is_whitespace);
                let Some(guid_str) = parts.next() else {
                    continue;
                };
                let Ok(guid) = Uuid::parse_str(guid_str) else {
                    continue;
                };
                let rest_name = parts.next().unwrap_or("").trim();
                if let (Some(open), Some(close)) = (rest_name.find('('), rest_name.rfind(')')) {
                    if close > open {
                        let name = rest_name[open + 1..close].to_string();
                        plans.push(PowerPlan { id: guid, name });
                    }
                }
            }
        }
        if plans.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Windows returned no readable power plans.",
            ));
        }
        Ok(plans)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IoAuditStatus {
    pub usb_selective_suspend_off: bool,
    pub pcie_aspm_off: bool,
    pub usb3_lpm_off: bool,
    pub corsair_device_found: bool,
    pub corsair_guard_ok: bool,
    pub balanced_core_parking_ok: bool,
}

impl IoAuditStatus {
    pub fn all_power_safe(&self) -> bool {
        self.usb_selective_suspend_off && self.pcie_aspm_off && self.usb3_lpm_off
    }

    pub fn all_safe(&self) -> bool {
        self.all_power_safe()
            && (!self.corsair_device_found || self.corsair_guard_ok)
            && self.balanced_core_parking_ok
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessSnapshot {
    pub foreground_exe: Option<String>,
    pub foreground_pid: Option<u32>,
    pub running_exes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetryReading {
    pub plan: Option<PowerPlan>,
    pub error: Option<String>,
    pub gpu_name: String,
    pub gpu_uuid: String,
    pub gpu_index: Option<u32>,
    pub temp_c: f64,
    pub power_w: f64,
    pub power_limit_w: f64,
    pub clock_mhz: u32,
    pub gpu_util_pct: f64,
    pub top_cpu_pct: f64,
    pub vram_used_gb: f64,
    pub vram_total_gb: f64,
    pub etw_fps: Option<f64>,
    pub nvml_live: bool,
    pub wow_running: bool,
    pub active_profile: Option<ProfileId>,
    pub inferred: bool,
    pub unknown_clock: bool,
    pub wow_deferred: bool,
    pub io_audit: IoAuditStatus,
}

impl Default for TelemetryReading {
    fn default() -> Self {
        Self {
            plan: None,
            error: None,
            gpu_name: String::new(),
            gpu_uuid: String::new(),
            gpu_index: None,
            temp_c: -1.0,
            power_w: -1.0,
            power_limit_w: -1.0,
            clock_mhz: 0,
            gpu_util_pct: 0.0,
            top_cpu_pct: 0.0,
            vram_used_gb: 0.0,
            vram_total_gb: 32.0,
            etw_fps: None,
            nvml_live: false,
            wow_running: false,
            active_profile: None,
            inferred: false,
            unknown_clock: false,
            wow_deferred: false,
            io_audit: IoAuditStatus::default(),
        }
    }
}

impl TelemetryReading {
    pub fn matches_watts(&self, watts: u32) -> bool {
        (self.power_limit_w - f64::from(watts)).abs() < 0.6
    }

    pub fn title(&self) -> String {
        if let Some(p) = self.active_profile {
            return p.spec().short_name.to_string();
        }
        if self.plan.is_none() || self.power_limit_w < 0.0 {
            return "Unavailable".to_string();
        }
        if self.unknown_clock {
            return "Cool · Unverified".to_string();
        }
        "Custom".to_string()
    }

    pub fn identify(&mut self, saved: Option<&SavedState>, current_boot_stamp: i64) {
        self.active_profile = None;
        self.inferred = false;
        self.unknown_clock = false;
        self.wow_deferred = false;

        let Some(ref plan) = self.plan else { return };
        if self.power_limit_w < 0.0 || self.error.is_some() {
            return;
        }
        if let Some(s) = saved {
            if s.active_mode == "Applying" {
                return;
            }
        }
        let prev = saved.and_then(|s| s.active_profile());

        if self.matches_watts(600) && !is_managed_plan_name(&plan.name) {
            if plan.id == PowerGuids::BALANCED
                || plan.id == PowerGuids::HIGH_PERF
                || saved.and_then(|s| s.original_guid()) == Some(plan.id)
            {
                self.active_profile = Some(ProfileId::Normal);
            }
        } else if self.matches_watts(400) && plan.name.eq_ignore_ascii_case(CS2_PLAN_NAME) {
            if self.clock_mhz <= 2130 {
                self.active_profile = Some(ProfileId::CS2Cool);
            }
        } else if self.matches_watts(400) && plan.name.eq_ignore_ascii_case(HOT_PLAN_NAME) {
            if let Some(p) = prev {
                let spec = p.spec();
                if spec.managed_plan == Some(HOT_PLAN_NAME)
                    && self.clock_mhz <= spec.max_clock_mhz.unwrap_or(1800) + 30
                {
                    self.active_profile = Some(p);
                } else {
                    self.unknown_clock = true;
                }
            } else {
                self.unknown_clock = true;
            }
        }

        self.inferred = self.active_profile.is_some()
            && match saved {
                None => true,
                Some(s) => {
                    s.imported
                        || self.active_profile != prev
                        || s.boot == 0
                        || (s.boot - current_boot_stamp).abs() > 120
                }
            };
        self.wow_deferred = self.active_profile.is_some()
            && self.active_profile == prev
            && saved.map(|s| s.wow_pending).unwrap_or(false);
    }
}

/// Validates desktop RTX 5090 model string (rejects Laptop variants).
pub fn is_target_rtx_5090(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    if upper.contains("LAPTOP") {
        return false;
    }
    let tokens: Vec<&str> = upper.split_whitespace().collect();
    tokens.windows(2).any(|w| w[0] == "RTX" && w[1] == "5090")
}

/// Parse `nvidia-smi --query-gpu=index,uuid,name,temperature.gpu,power.draw,power.limit,clocks.gr,utilization.gpu,memory.used,memory.total --format=csv,noheader,nounits`.
pub fn parse_nvidia_smi_csv(r: &mut TelemetryReading, csv: &str) -> io::Result<()> {
    let mut matches: Vec<Vec<&str>> = Vec::new();
    for line in csv.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split(',').map(|s| s.trim()).collect();
        if (cols.len() == 9 || cols.len() == 10) && is_target_rtx_5090(cols[2]) {
            matches.push(cols);
        }
    }
    if matches.len() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Expected exactly one desktop RTX 5090.",
        ));
    }
    let c = &matches[0];
    let num = |s: &str| s.parse::<f64>().unwrap_or(-1.0);
    r.gpu_index = c[0].parse::<u32>().ok();
    r.gpu_uuid = c[1].to_string();
    r.gpu_name = c[2].to_string();
    r.temp_c = num(c[3]);
    r.power_w = num(c[4]);
    r.power_limit_w = num(c[5]);
    r.clock_mhz = num(c[6]).max(0.0).round() as u32;
    if c.len() == 10 {
        r.gpu_util_pct = num(c[7]).clamp(0.0, 100.0);
        r.vram_used_gb = num(c[8]) / 1024.0;
        r.vram_total_gb = num(c[9]) / 1024.0;
    } else {
        r.vram_used_gb = num(c[7]) / 1024.0;
        r.vram_total_gb = num(c[8]) / 1024.0;
    }
    Ok(())
}

pub trait HardwareBackend: Send + Sync {
    fn is_elevated(&self) -> bool;
    fn boot_stamp(&self) -> i64;
    fn read_telemetry(&self) -> TelemetryReading;
    fn list_plans(&self) -> io::Result<Vec<PowerPlan>>;
    fn read_ac_value(&self, plan: Uuid, group: Uuid, setting: Uuid) -> io::Result<u32>;
    fn run_powercfg(&self, args: &[String]) -> io::Result<String>;
    fn run_nvidia_smi(&self, args: &[String]) -> io::Result<String>;
    fn is_wow_running(&self) -> bool;
    fn snapshot_processes(&self) -> ProcessSnapshot;
    fn audit_io_pack(&self, active_plan: Option<&PowerPlan>) -> IoAuditStatus;
    fn apply_corsair_hid_guard(&self, disable_power_mgmt: bool) -> io::Result<bool>;
}

/// Deterministic in-memory mock backend for zero-live-write unit tests.
pub struct MockHardware {
    pub state: Mutex<MockHardwareState>,
}

pub struct MockHardwareState {
    pub elevated: bool,
    pub boot_stamp: i64,
    pub plans: Vec<PowerPlan>,
    pub active_plan: PowerPlan,
    pub ac_settings: HashMap<(Uuid, Uuid, Uuid), u32>,
    pub gpu_limit_w: u32,
    pub gpu_lock_mhz: u32,
    pub gpu_temp_c: f64,
    pub gpu_power_w: f64,
    pub gpu_util_pct: f64,
    pub top_cpu_pct: f64,
    pub stale_read_count: u32,
    pub fail_on_substring: Option<String>,
    pub calls: Vec<String>,
    pub wow_process: Option<String>,
    pub foreground_exe: Option<String>,
    pub running_exes: Vec<String>,
    pub corsair_device_found: bool,
    pub corsair_guard_ok: bool,
}

impl Default for MockHardware {
    fn default() -> Self {
        let balanced = PowerPlan {
            id: PowerGuids::BALANCED,
            name: "Balanced".into(),
        };
        let high = PowerPlan {
            id: PowerGuids::HIGH_PERF,
            name: "High performance".into(),
        };
        let mut ac = HashMap::new();
        // Balanced defaults: USB suspend 1, ASPM 1, USB3 LPM 2
        ac.insert(
            (PowerGuids::BALANCED, PowerGuids::SUB_USB, PowerGuids::USB_SELECTIVE_SUSPEND),
            0,
        );
        ac.insert(
            (PowerGuids::BALANCED, PowerGuids::SUB_PCIEXPRESS, PowerGuids::PCIE_ASPM),
            0,
        );
        ac.insert(
            (PowerGuids::BALANCED, PowerGuids::SUB_USB, PowerGuids::USB3_LPM),
            0,
        );
        Self {
            state: Mutex::new(MockHardwareState {
                elevated: true,
                boot_stamp: compute_boot_stamp(1_798_438_641, 3600),
                plans: vec![balanced.clone(), high],
                active_plan: balanced,
                ac_settings: ac,
                gpu_limit_w: 600,
                gpu_lock_mhz: 0,
                gpu_temp_c: 58.0,
                gpu_power_w: 185.0,
                gpu_util_pct: 42.0,
                top_cpu_pct: 35.0,
                stale_read_count: 0,
                fail_on_substring: None,
                calls: Vec::new(),
                wow_process: None,
                foreground_exe: None,
                running_exes: Vec::new(),
                corsair_device_found: true,
                corsair_guard_ok: false,
            }),
        }
    }
}

impl MockHardware {
    pub fn with_active_plan(self, plan: PowerPlan) -> Self {
        {
            let mut s = self.state.lock().unwrap();
            if !s.plans.iter().any(|p| p.id == plan.id) {
                s.plans.push(plan.clone());
            }
            s.active_plan = plan;
        }
        self
    }

    fn parse_setting_token(token: &str) -> io::Result<Uuid> {
        match token {
            "PROCTHROTTLEMIN" => Ok(PowerGuids::PROC_THROTTLE_MIN),
            "PROCTHROTTLEMAX" => Ok(PowerGuids::PROC_THROTTLE_MAX),
            other => Uuid::parse_str(other)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e)),
        }
    }
}

impl HardwareBackend for MockHardware {
    fn is_elevated(&self) -> bool {
        self.state.lock().unwrap().elevated
    }

    fn boot_stamp(&self) -> i64 {
        self.state.lock().unwrap().boot_stamp
    }

    fn read_telemetry(&self) -> TelemetryReading {
        let mut s = self.state.lock().unwrap();
        let stale = s.gpu_limit_w == 400 && s.stale_read_count > 0;
        if stale {
            s.stale_read_count -= 1;
        }
        let wow_running = s
            .wow_process
            .as_deref()
            .map(is_wow_process_name)
            .unwrap_or(false)
            || s.running_exes.iter().any(|e| is_wow_process_name(e));
        let active_plan = s.active_plan.clone();
        let audit = IoAuditStatus {
            usb_selective_suspend_off: s
                .ac_settings
                .get(&(active_plan.id, PowerGuids::SUB_USB, PowerGuids::USB_SELECTIVE_SUSPEND))
                .copied()
                == Some(0),
            pcie_aspm_off: s
                .ac_settings
                .get(&(active_plan.id, PowerGuids::SUB_PCIEXPRESS, PowerGuids::PCIE_ASPM))
                .copied()
                == Some(0),
            usb3_lpm_off: s
                .ac_settings
                .get(&(active_plan.id, PowerGuids::SUB_USB, PowerGuids::USB3_LPM))
                .copied()
                == Some(0),
            corsair_device_found: s.corsair_device_found,
            corsair_guard_ok: s.corsair_guard_ok,
            balanced_core_parking_ok: active_plan.id != PowerGuids::HIGH_PERF,
        };
        TelemetryReading {
            plan: Some(active_plan),
            error: None,
            gpu_name: "NVIDIA GeForce RTX 5090".into(),
            gpu_uuid: "GPU-SIMULATED-5090".into(),
            gpu_index: Some(0),
            temp_c: s.gpu_temp_c,
            power_w: s.gpu_power_w,
            power_limit_w: f64::from(if stale { 600 } else { s.gpu_limit_w }),
            clock_mhz: if s.gpu_lock_mhz == 0 { 2300 } else { s.gpu_lock_mhz },
            gpu_util_pct: s.gpu_util_pct,
            top_cpu_pct: s.top_cpu_pct,
            vram_used_gb: 11.4,
            vram_total_gb: 32.0,
            etw_fps: Some(120.0),
            nvml_live: true,
            wow_running,
            active_profile: None,
            inferred: false,
            unknown_clock: false,
            wow_deferred: false,
            io_audit: audit,
        }
    }

    fn list_plans(&self) -> io::Result<Vec<PowerPlan>> {
        Ok(self.state.lock().unwrap().plans.clone())
    }

    fn read_ac_value(&self, plan: Uuid, group: Uuid, setting: Uuid) -> io::Result<u32> {
        self.state
            .lock()
            .unwrap()
            .ac_settings
            .get(&(plan, group, setting))
            .copied()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Setting not found"))
    }

    fn run_powercfg(&self, args: &[String]) -> io::Result<String> {
        let mut s = self.state.lock().unwrap();
        let joined = args.join(" ");
        s.calls.push(format!("Plan {joined}"));
        if let Some(ref fail) = s.fail_on_substring {
            if joined.contains(fail) {
                s.fail_on_substring = None;
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    "Simulated command failure.",
                ));
            }
        }
        if !s.elevated {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Administrator access is required.",
            ));
        }
        match args.first().map(String::as_str) {
            Some("/duplicatescheme") if args.len() == 3 => {
                let src = Uuid::parse_str(&args[1])
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
                let dst = Uuid::parse_str(&args[2])
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
                if src != PowerGuids::BALANCED {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Expected Balanced source plan.",
                    ));
                }
                s.plans.push(PowerPlan {
                    id: dst,
                    name: "copy".into(),
                });
                Ok(String::new())
            }
            Some("/changename") if args.len() >= 3 => {
                let id = Uuid::parse_str(&args[1])
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
                let plan = s
                    .plans
                    .iter_mut()
                    .find(|p| p.id == id)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Plan missing"))?;
                plan.name = args[2].clone();
                Ok(String::new())
            }
            Some("/setacvalueindex") if args.len() == 5 => {
                let id = Uuid::parse_str(&args[1])
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
                let group = Uuid::parse_str(&args[2])
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
                let setting = Self::parse_setting_token(&args[3])?;
                let val: u32 = args[4]
                    .parse()
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
                s.ac_settings.insert((id, group, setting), val);
                Ok(String::new())
            }
            Some("/setactive") if args.len() == 2 => {
                let id = Uuid::parse_str(&args[1])
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
                let found = s
                    .plans
                    .iter()
                    .find(|p| p.id == id)
                    .cloned()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Plan missing"))?;
                s.active_plan = found;
                Ok(String::new())
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Unexpected powercfg command: {joined}"),
            )),
        }
    }

    fn run_nvidia_smi(&self, args: &[String]) -> io::Result<String> {
        let mut s = self.state.lock().unwrap();
        let joined = args.join(" ");
        s.calls.push(format!("GPU {joined}"));
        if let Some(ref fail) = s.fail_on_substring {
            if joined.contains(fail) {
                s.fail_on_substring = None;
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    "Simulated command failure.",
                ));
            }
        }
        if !s.elevated {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Administrator access is required.",
            ));
        }
        if args.len() < 3 || args[0] != "-i" || args[1] != "0" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "GPU index selection missing.",
            ));
        }
        match args[2].as_str() {
            "-pl" if args.len() == 4 => {
                s.gpu_limit_w = args[3]
                    .parse()
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
                Ok(String::new())
            }
            "-lgc" if args.len() == 4 => {
                let rest = args[3]
                    .strip_prefix("180,")
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Bad -lgc range"))?;
                s.gpu_lock_mhz = rest
                    .parse()
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
                Ok(String::new())
            }
            "-rgc" => {
                s.gpu_lock_mhz = 0;
                Ok(String::new())
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Unexpected nvidia-smi command: {joined}"),
            )),
        }
    }

    fn is_wow_running(&self) -> bool {
        let s = self.state.lock().unwrap();
        s.wow_process
            .as_deref()
            .map(is_wow_process_name)
            .unwrap_or(false)
            || s.running_exes.iter().any(|e| is_wow_process_name(e))
    }

    fn snapshot_processes(&self) -> ProcessSnapshot {
        let s = self.state.lock().unwrap();
        let mut running = s.running_exes.clone();
        if let Some(ref w) = s.wow_process {
            running.push(format!("{w}.exe"));
        }
        ProcessSnapshot {
            foreground_exe: s.foreground_exe.clone(),
            foreground_pid: s.foreground_exe.as_ref().map(|_| 4242),
            running_exes: running,
        }
    }

    fn audit_io_pack(&self, active_plan: Option<&PowerPlan>) -> IoAuditStatus {
        let s = self.state.lock().unwrap();
        let plan = active_plan.unwrap_or(&s.active_plan);
        IoAuditStatus {
            usb_selective_suspend_off: s
                .ac_settings
                .get(&(plan.id, PowerGuids::SUB_USB, PowerGuids::USB_SELECTIVE_SUSPEND))
                .copied()
                == Some(0),
            pcie_aspm_off: s
                .ac_settings
                .get(&(plan.id, PowerGuids::SUB_PCIEXPRESS, PowerGuids::PCIE_ASPM))
                .copied()
                == Some(0),
            usb3_lpm_off: s
                .ac_settings
                .get(&(plan.id, PowerGuids::SUB_USB, PowerGuids::USB3_LPM))
                .copied()
                == Some(0),
            corsair_device_found: s.corsair_device_found,
            corsair_guard_ok: s.corsair_guard_ok,
            balanced_core_parking_ok: plan.id != PowerGuids::HIGH_PERF,
        }
    }

    fn apply_corsair_hid_guard(&self, disable_power_mgmt: bool) -> io::Result<bool> {
        let mut s = self.state.lock().unwrap();
        if !s.elevated {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Administrator access is required.",
            ));
        }
        s.calls.push(format!("CorsairGuard disable={disable_power_mgmt}"));
        if s.corsair_device_found {
            s.corsair_guard_ok = disable_power_mgmt;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}
