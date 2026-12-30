use ps_core::{DisplayInfo, ForegroundContext, ProcessSnapshot};
use std::collections::HashSet;
use std::ffi::c_void;
use std::path::Path;
use windows::core::PWSTR;
use windows::Win32::Foundation::{
    CloseHandle, FILETIME, HWND, INVALID_HANDLE_VALUE, LPARAM, POINT, RECT,
};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW, MonitorFromWindow,
    DEVMODEW, ENUM_CURRENT_SETTINGS, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
    MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::{
    GetActiveProcessorCount, GetCurrentThread, GetProcessTimes, OpenProcess,
    QueryFullProcessImageNameW, SetThreadInformation, SetThreadPriority, ThreadPowerThrottling,
    ALL_PROCESSOR_GROUPS, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    THREAD_POWER_THROTTLING_CURRENT_VERSION, THREAD_POWER_THROTTLING_EXECUTION_SPEED,
    THREAD_POWER_THROTTLING_STATE, THREAD_PRIORITY_BELOW_NORMAL,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_RUNNING_D3D_FULL_SCREEN};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetClientRect, GetForegroundWindow, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible, MONITORINFOF_PRIMARY,
};

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SystemProcessorPerformanceInformation {
    idle_time: i64,
    kernel_time: i64, // includes idle_time
    user_time: i64,
    dpc_time: i64,
    interrupt_time: i64,
    interrupt_count: u32,
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQuerySystemInformation(
        system_information_class: u32,
        system_information: *mut core::ffi::c_void,
        system_information_length: u32,
        return_length: *mut u32,
    ) -> i32;
}

const SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION: u32 = 8;
const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004u32 as i32;
const FULLSCREEN_TOLERANCE_PX: i32 = 2;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CpuSample {
    pub total_pct: Option<f64>,
    pub top_core_pct: Option<f64>,
    pub logical_count: usize,
}

/// External, read-only CPU utilization sampler (zero kernel drivers).
/// Handles multi-group processor counts, bounded topology retries, and reports both
/// total busy % (summed deltas across all logical processors) and busiest logical core %.
pub struct PerCoreCpuSampler {
    prev: Vec<SystemProcessorPerformanceInformation>,
}

impl PerCoreCpuSampler {
    pub fn new() -> Self {
        let mut s = Self { prev: Vec::new() };
        let _ = s.sample_v3();
        s
    }

    fn query_all() -> Option<Vec<SystemProcessorPerformanceInformation>> {
        let active = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) } as usize;
        let mut count = active
            .max(
                std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(32),
            )
            .max(1);
        let entry_size = std::mem::size_of::<SystemProcessorPerformanceInformation>();

        for _attempt in 0..3 {
            let mut buf = vec![SystemProcessorPerformanceInformation::default(); count];
            let mut ret_len = 0u32;
            let status = unsafe {
                NtQuerySystemInformation(
                    SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION,
                    buf.as_mut_ptr() as *mut c_void,
                    (buf.len() * entry_size) as u32,
                    &mut ret_len,
                )
            };
            if status == STATUS_INFO_LENGTH_MISMATCH {
                let needed = (ret_len as usize + entry_size - 1) / entry_size;
                count = needed.max(count * 2).min(1024);
                continue;
            }
            if status < 0 || ret_len == 0 {
                return None;
            }
            let actual = (ret_len as usize) / entry_size;
            if actual == 0 || actual > buf.len() {
                return None;
            }
            buf.truncate(actual);
            return Some(buf);
        }
        None
    }

    pub fn sample_v3(&mut self) -> CpuSample {
        let Some(curr) = Self::query_all() else {
            return CpuSample::default();
        };
        if self.prev.len() != curr.len() {
            let count = curr.len();
            self.prev = curr;
            return CpuSample {
                total_pct: None,
                top_core_pct: None,
                logical_count: count,
            };
        }

        let mut max_pct = 0.0f64;
        let mut sum_busy = 0.0f64;
        let mut sum_total = 0.0f64;
        for (p, c) in self.prev.iter().zip(curr.iter()) {
            let d_idle = c.idle_time.saturating_sub(p.idle_time).max(0) as f64;
            let d_kernel = c.kernel_time.saturating_sub(p.kernel_time).max(0) as f64;
            let d_user = c.user_time.saturating_sub(p.user_time).max(0) as f64;
            let total = d_kernel + d_user;
            if total > 0.0 {
                let busy = (total - d_idle).max(0.0);
                sum_busy += busy;
                sum_total += total;
                let pct = (busy / total * 100.0).clamp(0.0, 100.0);
                if pct > max_pct {
                    max_pct = pct;
                }
            }
        }
        let count = curr.len();
        self.prev = curr;

        if sum_total <= 0.0 {
            return CpuSample {
                total_pct: None,
                top_core_pct: None,
                logical_count: count,
            };
        }

        let total_pct = (sum_busy / sum_total * 100.0).clamp(0.0, 100.0);
        CpuSample {
            total_pct: Some(total_pct.round()),
            top_core_pct: Some(max_pct.round()),
            logical_count: count,
        }
    }

    pub fn sample_top_core_pct(&mut self) -> f64 {
        self.sample_v3().top_core_pct.unwrap_or(0.0)
    }
}

/// Safe 32-bit tick-wrap-aware computation of user idle seconds.
/// Returns `None` if the timestamp appears non-monotonic (e.g. session switch/RDP/reset).
pub fn compute_idle_secs_from_ticks(now_tick: u32, last_input_tick: u32) -> Option<u64> {
    let delta = now_tick.wrapping_sub(last_input_tick);
    if delta > (u32::MAX / 2) {
        return None;
    }
    Some(u64::from(delta / 1000))
}

pub fn user_idle_secs() -> Option<u64> {
    let mut lii = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    let ok = unsafe { GetLastInputInfo(&mut lii) };
    if !ok.as_bool() {
        return None;
    }
    let now_tick = unsafe { GetTickCount() };
    compute_idle_secs_from_ticks(now_tick, lii.dwTime)
}

fn process_identity_for_pid(pid: u32) -> (Option<String>, Option<u64>) {
    if pid == 0 {
        return (None, None);
    }
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return (None, None);
        };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();

        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let start_100ns =
            if GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user).is_ok() {
                let v =
                    (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime);
                if v > 0 { Some(v) } else { None }
            } else {
                None
            };

        let _ = CloseHandle(handle);
        let exe = if ok && len > 0 {
            let full = String::from_utf16_lossy(&buf[..len as usize]);
            Path::new(&full)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        } else {
            None
        };
        (exe, start_100ns)
    }
}

fn exe_name_for_pid(pid: u32) -> Option<String> {
    process_identity_for_pid(pid).0
}

fn is_window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    let res = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut _ as *mut c_void,
            std::mem::size_of::<u32>() as u32,
        )
    };
    res.is_ok() && cloaked != 0
}

fn is_shell_class(hwnd: HWND) -> bool {
    let mut buf = [0u16; 64];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return false;
    }
    let class = String::from_utf16_lossy(&buf[..len as usize]);
    matches!(
        class.as_str(),
        "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "Progman" | "WorkerW"
    )
}

/// Pure geometric fullscreen-candidate check comparing visible client bounds to monitor bounds.
pub fn is_rect_fullscreen_candidate(
    client_screen: (i32, i32, i32, i32),
    monitor_bounds: (i32, i32, i32, i32),
) -> bool {
    let (cl, ct, cr, cb) = client_screen;
    let (ml, mt, mr, mb) = monitor_bounds;
    if cr <= cl || cb <= ct || mr <= ml || mb <= mt {
        return false;
    }
    (cl - ml).abs() <= FULLSCREEN_TOLERANCE_PX
        && (ct - mt).abs() <= FULLSCREEN_TOLERANCE_PX
        && (cr - mr).abs() <= FULLSCREEN_TOLERANCE_PX
        && (cb - mb).abs() <= FULLSCREEN_TOLERANCE_PX
}

fn wide_to_string(buf: &[u16]) -> String {
    let nul = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..nul])
}

fn query_monitor_display_info(hmon: HMONITOR, fallback_index: usize) -> Option<DisplayInfo> {
    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    let ok = unsafe {
        GetMonitorInfoW(hmon, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO)
    };
    if !ok.as_bool() {
        return None;
    }
    let dev_name = wide_to_string(&mi.szDevice);
    let rc_m = mi.monitorInfo.rcMonitor;
    let rc_w = mi.monitorInfo.rcWork;
    let width = (rc_m.right - rc_m.left).max(0) as u32;
    let height = (rc_m.bottom - rc_m.top).max(0) as u32;
    let primary = (mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;

    let mut dm = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let (refresh_num, refresh_den) = unsafe {
        if EnumDisplaySettingsW(
            windows::core::PCWSTR(mi.szDevice.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut dm,
        )
        .as_bool()
            && dm.dmDisplayFrequency > 1
        {
            (dm.dmDisplayFrequency, 1)
        } else {
            (0, 1)
        }
    };

    let mut dpi_x = 96u32;
    let mut dpi_y = 96u32;
    let _ = unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };

    let clean_id = dev_name.trim_start_matches(r"\\.\").to_string();
    let display_id = if clean_id.is_empty() {
        format!("DISPLAY{}", fallback_index + 1)
    } else {
        clean_id
    };
    let label = if primary {
        format!("Display {} · Primary", fallback_index + 1)
    } else {
        format!("Display {}", fallback_index + 1)
    };

    Some(DisplayInfo {
        id: display_id,
        name: label,
        primary,
        width,
        height,
        refresh_num,
        refresh_den,
        dpi: dpi_x,
        rc_work: (rc_w.left, rc_w.top, rc_w.right, rc_w.bottom),
        rc_monitor: (rc_m.left, rc_m.top, rc_m.right, rc_m.bottom),
    })
}

unsafe extern "system" fn enum_monitor_proc(
    hmon: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> windows::core::BOOL {
    let list = unsafe { &mut *(lparam.0 as *mut Vec<DisplayInfo>) };
    let idx = list.len();
    if let Some(info) = query_monitor_display_info(hmon, idx) {
        list.push(info);
    }
    true.into()
}

/// Enumerate all connected monitors with work area, full bounds, DPI, and refresh rate.
pub fn enumerate_displays() -> Vec<DisplayInfo> {
    let mut list: Vec<DisplayInfo> = Vec::new();
    let ptr = &mut list as *mut Vec<DisplayInfo> as isize;
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(enum_monitor_proc), LPARAM(ptr));
    }
    list
}

/// Strictly read-only foreground window inspection with fullscreen-candidate detection.
/// Excludes minimized, cloaked, own-process, and shell windows.
pub fn inspect_foreground() -> ForegroundContext {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_invalid() {
        return ForegroundContext::default();
    }

    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    let own_pid = std::process::id();
    let is_minimized = unsafe { IsIconic(hwnd) }.as_bool();
    let is_visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
    let is_cloaked = is_window_cloaked(hwnd);
    let is_own_or_shell = pid == own_pid || is_shell_class(hwnd);

    let (exe, process_start_time_100ns) = process_identity_for_pid(pid);

    let mut display_id = None;
    let mut refresh_num = None;
    let mut refresh_den = None;
    let mut is_fullscreen_candidate = false;

    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    if !hmon.is_invalid() {
        if let Some(disp) = query_monitor_display_info(hmon, 0) {
            if disp.refresh_num > 0 {
                refresh_num = Some(disp.refresh_num);
                refresh_den = Some(disp.refresh_den);
            }
            if is_visible && !is_minimized && !is_cloaked && !is_own_or_shell {
                let mut client = RECT::default();
                if unsafe { GetClientRect(hwnd, &mut client) }.is_ok() {
                    let mut tl = POINT {
                        x: client.left,
                        y: client.top,
                    };
                    let mut br = POINT {
                        x: client.right,
                        y: client.bottom,
                    };
                    let ok1 = unsafe { ClientToScreen(hwnd, &mut tl) }.as_bool();
                    let ok2 = unsafe { ClientToScreen(hwnd, &mut br) }.as_bool();
                    if ok1 && ok2 {
                        is_fullscreen_candidate = is_rect_fullscreen_candidate(
                            (tl.x, tl.y, br.x, br.y),
                            disp.rc_monitor,
                        );
                    }
                }
            }
            display_id = Some(disp.id);
        }
    }

    let is_exclusive_fullscreen = unsafe {
        SHQueryUserNotificationState()
            .map(|state| state == QUNS_RUNNING_D3D_FULL_SCREEN)
            .unwrap_or(false)
    };

    ForegroundContext {
        pid: if pid != 0 { Some(pid) } else { None },
        process_start_time_100ns,
        exe,
        is_fullscreen_candidate,
        is_exclusive_fullscreen,
        is_cloaked,
        is_minimized,
        is_own_or_shell,
        display_id,
        refresh_num,
        refresh_den,
    }
}

/// Strictly external read-only foreground + process enumeration (anti-cheat safe).
pub fn snapshot_processes() -> ProcessSnapshot {
    let mut fg_pid = None;
    let mut fg_exe = None;
    unsafe {
        let hwnd = GetForegroundWindow();
        if !hwnd.is_invalid() {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid != 0 {
                fg_pid = Some(pid);
                fg_exe = exe_name_for_pid(pid);
            }
        }
    }

    let mut seen = HashSet::new();
    let mut running_exes = Vec::new();
    unsafe {
        if let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            if snap != INVALID_HANDLE_VALUE {
                let mut entry = PROCESSENTRY32W {
                    dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                    ..Default::default()
                };
                if Process32FirstW(snap, &mut entry).is_ok() {
                    loop {
                        let name = wide_to_string(&entry.szExeFile);
                        if !name.is_empty() && seen.insert(name.to_ascii_lowercase()) {
                            running_exes.push(name);
                        }
                        if Process32NextW(snap, &mut entry).is_err() {
                            break;
                        }
                    }
                }
                let _ = CloseHandle(snap);
            }
        }
    }

    ProcessSnapshot {
        foreground_exe: fg_exe,
        foreground_pid: fg_pid,
        running_exes,
    }
}

pub const AI_PROCESS_NAMES: &[&str] = &[
    "ollama.exe",
    "ollama_llama_server.exe",
    "llama-server.exe",
    "llama-cli.exe",
    "lm studio.exe",
    "comfyui.exe",
    "koboldcpp.exe",
    "text-generation-webui.exe",
    "vmmemwsl.exe",
    "vmmem.exe",
    "python.exe",
    "python3.exe",
    "amuse.exe",
    "lemonade-server.exe",
    "whisper.exe",
    "mlc_llm.exe",
    "vllm.exe",
];

pub fn is_background_ai_process_name(exe: &str) -> bool {
    let lower = exe.to_ascii_lowercase();
    AI_PROCESS_NAMES.iter().any(|&name| name == lower)
}

/// Scan running processes via Toolhelp32 for known local AI / inference engines.
/// Returns `(pid, exe_name)` pairs without touching process memory (anti-cheat safe).
pub fn scan_background_ai_processes() -> Vec<(u32, String)> {
    let mut found = Vec::new();
    unsafe {
        if let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            if snap != INVALID_HANDLE_VALUE {
                let mut entry = PROCESSENTRY32W {
                    dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                    ..Default::default()
                };
                if Process32FirstW(snap, &mut entry).is_ok() {
                    loop {
                        let name = wide_to_string(&entry.szExeFile);
                        if entry.th32ProcessID != 0 && is_background_ai_process_name(&name) {
                            found.push((entry.th32ProcessID, name));
                        }
                        if Process32NextW(snap, &mut entry).is_err() {
                            break;
                        }
                    }
                }
                let _ = CloseHandle(snap);
            }
        }
    }
    found
}

/// Hint Windows 11 Thread Director to run the calling background thread at below-normal
/// priority with EcoQoS (`THREAD_POWER_THROTTLING_EXECUTION_SPEED`) so it naturally parks
/// on efficiency cores (E-cores) without touching any third-party process affinity.
/// Best-effort: ignores errors on older Windows builds and never panics.
pub fn enable_background_thread_eco_qos() {
    unsafe {
        let thread = GetCurrentThread();
        let _ = SetThreadPriority(thread, THREAD_PRIORITY_BELOW_NORMAL);
        let state = THREAD_POWER_THROTTLING_STATE {
            Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
        };
        let _ = SetThreadInformation(
            thread,
            ThreadPowerThrottling,
            &state as *const _ as *const c_void,
            std::mem::size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
        );
    }
}

#[cfg(test)]
mod eco_qos_tests {
    use super::*;

    #[test]
    fn enable_background_thread_eco_qos_is_callable_without_panic() {
        let handle = std::thread::spawn(|| {
            enable_background_thread_eco_qos();
        });
        assert!(handle.join().is_ok());
    }
}
