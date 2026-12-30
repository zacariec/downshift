//! Native Slint main-thread UI host for Downshift v3.4.
//!
//! - Runs Slint's event loop on the main thread (zero WebView2, zero HTML/JS/JSON IPC).
//! - Spawns `win32_host` on a dedicated Win32 shell thread for tray icon, desktop dot,
//!   preview pill, and non-blocking `WM_HOTKEY`.
//! - Applies Win11 DWM rounded corners, dark mode, and Acrylic/Mica/Solid backdrops via
//!   `WinitWindowAccessor` + `raw_window_handle::HasWindowHandle`.
//! - Supports headless `--smoke` via Slint's software renderer.

use crate::ipc::V3UiCommand;
use crate::island;
use crate::runtime::AppRuntime;
use crate::slint_bridge::{
    self, compact_tray_width_dip, parse_chord_label, sync_dashboard, sync_hotkey_ui, sync_tray,
    apply_theme, DashboardWindow, HotkeyAction, HotkeyRecorderState, RecorderOutcome, SlintModels,
    TrayWindow,
};
use crate::win32_host::{
    self, read_reduced_motion, read_reduced_transparency, read_windows_dark_mode, ShellEvent,
    Win32HostHandle,
};
use ps_core::{GlassMaterial, IslandBehavior};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::winit_030::winit::event::WindowEvent;
use slint::winit_030::winit::window::ResizeDirection;
use slint::winit_030::{EventResult as WinitEventResult, WinitWindowAccessor};
use slint::{
    CloseRequestResponse, ComponentHandle, LogicalPosition, LogicalSize, Model, PhysicalPosition,
    SharedString,
};
use std::cell::{Cell, RefCell};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use windows::core::{BOOL, PCWSTR};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::System::Console::{
    SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_C_EVENT, CTRL_LOGOFF_EVENT,
    CTRL_SHUTDOWN_EVENT,
};
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMWA_SYSTEMBACKDROP_TYPE,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetWindowLongPtrW, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, GWL_STYLE,
    SWP_FRAMECHANGED, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_SHOWNORMAL, WS_CAPTION,
    WS_EX_TOOLWINDOW, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_SYSMENU, WS_THICKFRAME,
};

const DWMSBT_NONE: u32 = 1; // Solid
const DWMSBT_MAINWINDOW: u32 = 2; // Mica
const DWMSBT_TRANSIENTWINDOW: u32 = 3; // Acrylic

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn copy_text_to_clipboard(hwnd: HWND, text: &str) -> bool {
    use windows::Win32::Foundation::{GlobalFree, HANDLE};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    const CF_UNICODETEXT: u32 = 13;

    let wide = to_wide(text);
    let byte_len = wide.len() * std::mem::size_of::<u16>();
    unsafe {
        if OpenClipboard(Some(hwnd)).is_err() {
            return false;
        }
        let _ = EmptyClipboard();
        let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, byte_len) else {
            let _ = CloseClipboard();
            return false;
        };
        let ptr = GlobalLock(hmem) as *mut u16;
        if ptr.is_null() {
            let _ = GlobalFree(Some(hmem));
            let _ = CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        let _ = GlobalUnlock(hmem);
        let ok = SetClipboardData(CF_UNICODETEXT, Some(HANDLE(hmem.0))).is_ok();
        if !ok {
            let _ = GlobalFree(Some(hmem));
        }
        let _ = CloseClipboard();
        ok
    }
}

fn backdrop_for_glass(glass: GlassMaterial) -> u32 {
    match glass {
        GlassMaterial::Solid => DWMSBT_NONE,
        GlassMaterial::Mica => DWMSBT_MAINWINDOW,
        GlassMaterial::Acrylic => DWMSBT_TRANSIENTWINDOW,
    }
}

fn hwnd_from_winit(win: &slint::winit_030::winit::window::Window) -> Option<HWND> {
    let handle = win.window_handle().ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(h) => Some(HWND(h.hwnd.get() as *mut _)),
        _ => None,
    }
}

fn strip_native_caption_style(hwnd: HWND) {
    unsafe {
        let cur = GetWindowLongPtrW(hwnd, GWL_STYLE);
        let remove = (WS_CAPTION.0 | WS_SYSMENU.0) as isize;
        let keep = (WS_THICKFRAME.0 | WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0) as isize;
        let next = (cur & !remove) | keep;
        if next != cur {
            SetWindowLongPtrW(hwnd, GWL_STYLE, next);
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED,
            );
        }
    }
}

fn apply_dwm_surface(hwnd: HWND, glass: GlassMaterial, dark: bool) {
    let backdrop_type = backdrop_for_glass(glass);
    unsafe {
        let dark_val: i32 = if dark { 1 } else { 0 };
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark_val as *const _ as *const _,
            std::mem::size_of::<i32>() as u32,
        );
        let corner = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const _,
            std::mem::size_of_val(&corner) as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &backdrop_type as *const _ as *const _,
            std::mem::size_of::<u32>() as u32,
        );
        let margins = if glass == GlassMaterial::Solid {
            MARGINS {
                cxLeftWidth: 0,
                cxRightWidth: 0,
                cyTopHeight: 0,
                cyBottomHeight: 0,
            }
        } else {
            MARGINS {
                cxLeftWidth: -1,
                cxRightWidth: -1,
                cyTopHeight: -1,
                cyBottomHeight: -1,
            }
        };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
    }
}

fn apply_tool_window_style(hwnd: HWND) {
    unsafe {
        let cur = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let next = cur | (WS_EX_TOOLWINDOW.0 as isize);
        if next != cur {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
        }
    }
}

fn monitor_work_area_for_point(pt: POINT) -> (RECT, f64) {
    unsafe {
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let mut dpi_x: u32 = 96;
        let mut dpi_y: u32 = 96;
        let scale = if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok()
            && dpi_x >= 72
        {
            f64::from(dpi_x) / 96.0
        } else {
            1.0
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return (mi.rcWork, scale);
        }
    }
    (
        RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        },
        1.0,
    )
}

fn monitor_work_area_for_hwnd(hwnd: HWND) -> (RECT, f64) {
    unsafe {
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let dpi = GetDpiForWindow(hwnd);
        let scale = if dpi >= 72 { f64::from(dpi) / 96.0 } else { 1.0 };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return (mi.rcWork, scale);
        }
    }
    (
        RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        },
        1.0,
    )
}

struct HostState {
    runtime: Arc<AppRuntime>,
    shell: Win32HostHandle,
    tray: TrayWindow,
    dash: DashboardWindow,
    models: SlintModels,
    hotkey_rec: RefCell<HotkeyRecorderState>,
    hovered_rung: Cell<Option<i32>>,
    tray_visible: Cell<bool>,
    dash_visible: Cell<bool>,
    ui_visible_flag: Arc<AtomicBool>,
    tray_compact: Cell<bool>,
    tray_shown_at: Cell<Option<Instant>>,
    tray_hidden_at: Cell<Option<Instant>>,
    ignore_tray_blur: Cell<bool>,
    reduced_transparency: Cell<bool>,
    read_only: bool,
    smoke: bool,
    shutting_down: Cell<bool>,
}

thread_local! {
    static HOST_STATE: RefCell<Option<Rc<HostState>>> = const { RefCell::new(None) };
}

static CTRL_RUNTIME: Mutex<Option<Weak<AppRuntime>>> = Mutex::new(None);

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> BOOL {
    if matches!(
        ctrl_type,
        CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
    ) {
        let rt = CTRL_RUNTIME.lock().ok().and_then(|g| g.as_ref().and_then(Weak::upgrade));
        if let Some(runtime) = rt {
            runtime.shutdown_restore();
        }
    }
    BOOL(0)
}

fn install_console_ctrl_handler(runtime: &Arc<AppRuntime>) {
    if let Ok(mut g) = CTRL_RUNTIME.lock() {
        *g = Some(Arc::downgrade(runtime));
    }
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), true);
    }
}

fn clear_console_ctrl_handler() {
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), false);
    }
    if let Ok(mut g) = CTRL_RUNTIME.lock() {
        *g = None;
    }
}

fn with_host<R>(f: impl FnOnce(&Rc<HostState>) -> R) -> Option<R> {
    HOST_STATE.with(|c| c.borrow().as_ref().map(f))
}

impl HostState {
    fn update_ui_visibility(&self) {
        let any = self.tray_visible.get() || self.dash_visible.get();
        self.ui_visible_flag.store(any, Ordering::Release);
        self.runtime.set_ui_visible(any);
    }

    fn sync_dwm(&self) {
        let dark = self.runtime.resolved_dark_mode();
        let glass = if self.reduced_transparency.get() {
            GlassMaterial::Solid
        } else {
            self.runtime.resolved_glass()
        };
        let _ = self.tray.window().with_winit_window(|win| {
            if let Some(hwnd) = hwnd_from_winit(win) {
                apply_tool_window_style(hwnd);
                apply_dwm_surface(hwnd, glass, dark);
            }
        });
        let _ = self.dash.window().with_winit_window(|win| {
            if let Some(hwnd) = hwnd_from_winit(win) {
                strip_native_caption_style(hwnd);
                apply_dwm_surface(hwnd, glass, dark);
            }
        });
    }

    fn sync_ui(&self, force_tray: bool, force_dash: bool) {
        let t_vis = self.tray_visible.get();
        let d_vis = self.dash_visible.get();
        if !force_tray && !force_dash && !t_vis && !d_vis {
            return;
        }
        let reduced = self.runtime.is_reduced_motion();
        let reduced_trans = self.reduced_transparency.get();
        if force_tray || t_vis {
            let snap = self.runtime.snapshot("tray", None);
            apply_theme(&self.tray, &self.dash, &snap, reduced, reduced_trans);
            sync_tray(&self.tray, &self.models, &snap, self.tray_compact.get(), t_vis);
        }
        if force_dash || d_vis {
            let snap = self.runtime.snapshot("dashboard", None);
            apply_theme(&self.tray, &self.dash, &snap, reduced, reduced_trans);
            let rec = self.hotkey_rec.borrow();
            sync_dashboard(&self.dash, &self.models, &snap, &rec, self.hovered_rung.get(), d_vis);
        }
    }

    fn place_and_show_tray(&self, anchor: POINT) {
        if self.tray_visible.get() {
            self.hide_tray();
            return;
        }
        if let Some(t) = self.tray_hidden_at.get() {
            if t.elapsed() < Duration::from_millis(175) {
                return;
            }
        }
        self.shell.hide_preview();
        self.tray_hidden_at.set(None);
        self.ignore_tray_blur.set(true);

        let (work, mon_scale) = monitor_work_area_for_point(anchor);
        let scale = mon_scale.max(0.75);
        let work_w_dip = (f64::from(work.right - work.left) / scale).max(280.0);
        let work_h_dip = (f64::from(work.bottom - work.top) / scale).max(320.0);
        let width_dip = compact_tray_width_dip(work_w_dip, work_h_dip);
        let pref_h_dip: f64 = if width_dip <= 304.0 { 480.0 } else { 560.0 };
        let height_dip = pref_h_dip.min((work_h_dip - 24.0).max(280.0));
        self.tray_compact.set(width_dip <= 304.0);

        let width_px = (width_dip * scale).round() as i32;
        let height_px = (height_dip * scale).round() as i32;
        let margin_px = (12.0 * scale).round() as i32;
        let x = (work.right - margin_px - width_px).max(work.left + margin_px);
        let y = (work.bottom - margin_px - height_px).max(work.top + margin_px);

        self.tray_visible.set(true);
        self.sync_ui(true, false);

        self.tray
            .window()
            .set_position(PhysicalPosition::new(x, y));
        self.tray
            .window()
            .set_size(LogicalSize::new(width_dip as f32, height_dip as f32));

        let _ = self.tray.show();
        self.sync_dwm();
        let mut realized_scale = scale;
        let _ = self.tray.window().with_winit_window(|win| {
            realized_scale = win.scale_factor();
        });
        if (realized_scale - scale).abs() > 0.05 {
            let rw_px = (width_dip * realized_scale).round() as i32;
            let rh_px = (height_dip * realized_scale).round() as i32;
            let rm_px = (12.0 * realized_scale).round() as i32;
            let rx = (work.right - rm_px - rw_px).max(work.left + rm_px);
            let ry = (work.bottom - rm_px - rh_px).max(work.top + rm_px);
            self.tray
                .window()
                .set_position(PhysicalPosition::new(rx, ry));
            self.tray
                .window()
                .set_size(LogicalSize::new(width_dip as f32, height_dip as f32));
        }
        let _ = self.tray.window().with_winit_window(|win| {
            win.focus_window();
        });
        self.tray_shown_at.set(Some(Instant::now()));
        self.ignore_tray_blur.set(false);
        self.update_ui_visibility();
        self.runtime.refresh_async();
    }

    fn hide_tray(&self) {
        if !self.tray_visible.get() {
            return;
        }
        self.tray_visible.set(false);
        self.tray_shown_at.set(None);
        self.tray.set_surface_visible(false);
        let _ = self.tray.hide();
        self.tray_hidden_at.set(Some(Instant::now()));
        self.update_ui_visibility();
    }

    fn show_dashboard(&self, page: Option<String>) {
        self.hide_tray();
        self.shell.hide_preview();

        if let Some(p) = page {
            let norm = match p.to_ascii_lowercase().as_str() {
                "rules" | "games" | "ai" | "profiler" => "rules",
                "settings" | "safety" | "thermal" | "hardware" => "settings",
                _ => "now",
            };
            self.dash.set_active_page(SharedString::from(norm));
        }

        let already_vis = self.dash_visible.get();
        self.dash_visible.set(true);
        self.sync_ui(false, true);

        if !already_vis {
            let mut pt = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut pt);
            }
            let (mut work, mut scale) = monitor_work_area_for_point(pt);
            let _ = self.dash.window().with_winit_window(|win| {
                if let Some(hwnd) = hwnd_from_winit(win) {
                    let (w, s) = monitor_work_area_for_hwnd(hwnd);
                    work = w;
                    scale = s;
                }
            });
            let scale = scale.max(0.75);
            let work_w_dip = (f64::from(work.right - work.left) / scale).max(340.0);
            let work_h_dip = (f64::from(work.bottom - work.top) / scale).max(420.0);
            let w_dip = 940.0_f64.min((work_w_dip - 32.0).max(340.0));
            let h_dip = 700.0_f64.min((work_h_dip - 32.0).max(420.0));
            let w_px = (w_dip * scale).round() as i32;
            let h_px = (h_dip * scale).round() as i32;
            let x = work.left + ((work.right - work.left - w_px) / 2).max(0);
            let y = work.top + ((work.bottom - work.top - h_px) / 2).max(0);

            self.dash
                .window()
                .set_position(PhysicalPosition::new(x, y));
            self.dash
                .window()
                .set_size(LogicalSize::new(w_dip as f32, h_dip as f32));
        }

        let _ = self.dash.show();
        self.sync_dwm();
        let _ = self.dash.window().with_winit_window(|win| {
            win.set_minimized(false);
            self.dash.set_is_maximized(win.is_maximized());
            win.focus_window();
        });
        self.update_ui_visibility();
        self.runtime.refresh_async();
    }

    fn hide_dashboard(&self) {
        if !self.dash_visible.get() {
            return;
        }
        self.hotkey_rec.borrow_mut().cancel();
        self.dash_visible.set(false);
        self.dash.set_surface_visible(false);
        let _ = self.dash.hide();
        self.update_ui_visibility();
    }

    fn quit_app(&self) {
        if self.shutting_down.replace(true) {
            return;
        }
        self.shell.shutdown();
        self.runtime.shutdown_restore();
        let _ = slint::quit_event_loop();
    }

    fn relaunch_as_admin(&self) {
        if self.read_only || self.smoke {
            self.runtime.set_notice(
                "Restart as administrator is disabled in read-only mode.".into(),
                true,
                8,
            );
            return;
        }
        match ps_hw::security::relaunch_elevated() {
            Ok(()) => self.quit_app(),
            Err(e) => self.runtime.set_notice(e.to_string(), true, 12),
        }
    }

    fn dashboard_hwnd_or_null(&self) -> HWND {
        let mut out = HWND::default();
        let _ = self.dash.window().with_winit_window(|win| {
            if let Some(h) = hwnd_from_winit(win) {
                out = h;
            }
        });
        out
    }

    fn dispatch_command(&self, cmd: V3UiCommand) {
        match cmd {
            V3UiCommand::Ready { .. } => self.sync_ui(true, true),
            V3UiCommand::OpenDashboard { page } => self.show_dashboard(page),
            V3UiCommand::DismissPopover => self.hide_tray(),
            V3UiCommand::QuitApp => self.quit_app(),
            V3UiCommand::DragWindow => {
                let _ = self.dash.window().with_winit_window(|win| {
                    let _ = win.drag_window();
                });
            }
            V3UiCommand::ResizeWindow { direction } => {
                let dir = match direction.as_str() {
                    "n" => Some(ResizeDirection::North),
                    "s" => Some(ResizeDirection::South),
                    "w" => Some(ResizeDirection::West),
                    "e" => Some(ResizeDirection::East),
                    "nw" => Some(ResizeDirection::NorthWest),
                    "ne" => Some(ResizeDirection::NorthEast),
                    "sw" => Some(ResizeDirection::SouthWest),
                    "se" => Some(ResizeDirection::SouthEast),
                    _ => None,
                };
                if let Some(dir) = dir {
                    let _ = self.dash.window().with_winit_window(|win| {
                        if !win.is_maximized() {
                            let _ = win.drag_resize_window(dir);
                        }
                    });
                }
            }
            V3UiCommand::WindowAction { action } => match action.as_str() {
                "minimize" => {
                    let _ = self.dash.window().with_winit_window(|win| {
                        win.set_minimized(true);
                    });
                }
                "maximize" => {
                    let _ = self.dash.window().with_winit_window(|win| {
                        let next_max = !win.is_maximized();
                        win.set_maximized(next_max);
                        self.dash.set_is_maximized(next_max);
                    });
                }
                "close" => self.hide_dashboard(),
                _ => {}
            },
            V3UiCommand::SetFullscreenHotkey {
                enabled,
                modifiers,
                vk,
                label: _,
            } => {
                self.shell.apply_hotkey(enabled, modifiers, vk);
            }
            V3UiCommand::ClearFullscreenHotkey => {
                self.shell.clear_hotkey();
            }
            V3UiCommand::RelaunchElevated => self.relaunch_as_admin(),
            V3UiCommand::InstallUpdate => {
                let on_quit = Arc::new(|| {
                    let _ = slint::invoke_from_event_loop(|| {
                        if let Some(h) = with_host(|h| h.clone()) {
                            h.quit_app();
                        }
                    });
                });
                self.runtime.install_update_async(on_quit);
            }
            V3UiCommand::OpenExternalUrl { url } => {
                if crate::updater::is_allowed_external_url(&url) {
                    let verb = to_wide("open");
                    let url_w = to_wide(&url);
                    unsafe {
                        let _ = ShellExecuteW(
                            None,
                            PCWSTR(verb.as_ptr()),
                            PCWSTR(url_w.as_ptr()),
                            PCWSTR::null(),
                            PCWSTR::null(),
                            SW_SHOWNORMAL,
                        );
                    }
                }
            }
            V3UiCommand::ReportIssueWithLogs => {
                let bundle = self.runtime.build_diagnostics_bundle();
                let saved_path =
                    crate::diagnostics::export_diagnostics_file(self.runtime.store(), &bundle).ok();
                let saved_name = saved_path
                    .as_deref()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().to_string());
                let md = crate::diagnostics::format_markdown_report(
                    &bundle,
                    saved_name.as_deref(),
                    24,
                    24,
                );
                let copied = copy_text_to_clipboard(self.dashboard_hwnd_or_null(), &md);
                let url =
                    crate::diagnostics::format_github_issue_url(&bundle, saved_name.as_deref());
                if crate::updater::is_allowed_external_url(&url) {
                    let verb = to_wide("open");
                    let url_w = to_wide(&url);
                    unsafe {
                        let _ = ShellExecuteW(
                            None,
                            PCWSTR(verb.as_ptr()),
                            PCWSTR(url_w.as_ptr()),
                            PCWSTR::null(),
                            PCWSTR::null(),
                            SW_SHOWNORMAL,
                        );
                    }
                }
                let msg = match (saved_name, copied) {
                    (Some(f), true) => format!("Opened GitHub issue · saved {f} & copied summary."),
                    (Some(f), false) => format!("Opened GitHub issue · saved {f}."),
                    (None, true) => "Opened GitHub issue · copied scrubbed summary.".into(),
                    (None, false) => "Opened GitHub issue.".into(),
                };
                self.runtime.set_notice(msg, false, 10);
            }
            V3UiCommand::ExportDiagnostics => {
                let bundle = self.runtime.build_diagnostics_bundle();
                match crate::diagnostics::export_diagnostics_file(self.runtime.store(), &bundle) {
                    Ok(path) => {
                        let dir = self.runtime.diagnostics_dir();
                        let verb = to_wide("explore");
                        let dir_w = to_wide(&dir.to_string_lossy());
                        unsafe {
                            let _ = ShellExecuteW(
                                None,
                                PCWSTR(verb.as_ptr()),
                                PCWSTR(dir_w.as_ptr()),
                                PCWSTR::null(),
                                PCWSTR::null(),
                                SW_SHOWNORMAL,
                            );
                        }
                        let fname = path
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| "diagnostics.json".into());
                        self.runtime
                            .set_notice(format!("Saved logs to {fname}."), false, 10);
                    }
                    Err(e) => {
                        self.runtime
                            .set_notice(format!("Could not save logs: {e}"), true, 10);
                    }
                }
            }
            other => {
                let is_island_off = matches!(
                    other,
                    V3UiCommand::SetIslandBehavior {
                        behavior: IslandBehavior::Off
                    }
                );
                let is_ignore_update = matches!(other, V3UiCommand::IgnoreUpdate { .. });
                let (theme_changed, island_changed) = self.runtime.handle_command(other);
                if is_island_off {
                    self.shell.clear_hotkey();
                }
                if is_ignore_update {
                    self.shell.hide_preview();
                }
                if theme_changed {
                    self.sync_dwm();
                }
                if island_changed {
                    self.shell.sync_tray_and_island();
                }
                self.sync_ui(false, false);
            }
        }
    }

    fn handle_hotkey_action(&self, action: HotkeyAction) {
        match action {
            HotkeyAction::Toggle(enabled) => {
                let cfg = self.runtime.config_copy();
                let (mods, vk, label) = parse_chord_label(&cfg.fullscreen_hotkey_chord);
                self.shell.apply_hotkey(enabled, mods, vk);
                let _ = label;
            }
            HotkeyAction::Start => {
                self.hotkey_rec.borrow_mut().start();
                let snap = self.runtime.snapshot("dashboard", None);
                sync_hotkey_ui(&self.dash, &snap, &self.hotkey_rec.borrow());
            }
            HotkeyAction::Cancel => {
                if self.hotkey_rec.borrow().active {
                    self.hotkey_rec.borrow_mut().cancel();
                    let snap = self.runtime.snapshot("dashboard", None);
                    sync_hotkey_ui(&self.dash, &snap, &self.hotkey_rec.borrow());
                }
            }
            HotkeyAction::Clear => {
                self.hotkey_rec.borrow_mut().cancel();
                self.shell.clear_hotkey();
                let snap = self.runtime.snapshot("dashboard", None);
                sync_hotkey_ui(&self.dash, &snap, &self.hotkey_rec.borrow());
            }
            HotkeyAction::KeyDown {
                text,
                ctrl,
                shift,
                alt,
                meta,
                repeat,
            } => {
                let out = self
                    .hotkey_rec
                    .borrow_mut()
                    .handle_key_down(&text, ctrl, shift, alt, meta, repeat);
                if out != RecorderOutcome::Ignored {
                    let snap = self.runtime.snapshot("dashboard", None);
                    sync_hotkey_ui(&self.dash, &snap, &self.hotkey_rec.borrow());
                }
            }
            HotkeyAction::KeyUp {
                text,
                ctrl,
                shift,
                alt,
            } => {
                let out = self
                    .hotkey_rec
                    .borrow_mut()
                    .handle_key_up(&text, ctrl, shift, alt);
                match out {
                    RecorderOutcome::Commit {
                        modifiers,
                        vk,
                        label: _,
                    } => {
                        self.shell.apply_hotkey(true, modifiers, vk);
                        let snap = self.runtime.snapshot("dashboard", None);
                        sync_hotkey_ui(&self.dash, &snap, &self.hotkey_rec.borrow());
                    }
                    RecorderOutcome::Updated | RecorderOutcome::Cancelled => {
                        let snap = self.runtime.snapshot("dashboard", None);
                        sync_hotkey_ui(&self.dash, &snap, &self.hotkey_rec.borrow());
                    }
                    RecorderOutcome::Ignored => {}
                }
            }
        }
    }

    fn handle_shell_event(&self, ev: ShellEvent) {
        match ev {
            ShellEvent::ToggleTray(pt) => self.place_and_show_tray(pt),
            ShellEvent::OpenDashboard(page) => self.show_dashboard(page),
            ShellEvent::Refresh => self.runtime.refresh_async(),
            ShellEvent::RestoreStock => {
                let _ = self.runtime.handle_command(V3UiCommand::RestoreStock);
                self.sync_ui(false, false);
            }
            ShellEvent::RelaunchElevated => self.relaunch_as_admin(),
            ShellEvent::Exit => self.quit_app(),
            ShellEvent::SystemThemeChanged {
                dark,
                reduced_motion,
                reduced_transparency,
            } => {
                self.runtime.set_system_dark(dark);
                self.runtime.set_reduced_motion(reduced_motion);
                self.reduced_transparency.set(reduced_transparency);
                self.sync_dwm();
                self.sync_ui(false, false);
            }
            ShellEvent::DisplayChanged => {
                if self.tray_visible.get() {
                    self.hide_tray();
                }
            }
            ShellEvent::IgnoreUpdate(version) => {
                let _ = self.runtime.handle_command(V3UiCommand::IgnoreUpdate { version });
                self.sync_ui(false, false);
            }
        }
    }
}

pub fn run_app(read_only: bool, smoke: bool, start_open: bool, start_dashboard: bool) -> i32 {
    // Always use Slint's CPU/software renderer so Downshift NEVER opens a hardware
    // OpenGL/D3D GPU context on the user's dGPU (zero Downshift.exe entry in nvidia-smi).
    // Win11 DWM Acrylic/Mica/Solid backdrops still composite natively via DWMWA_SYSTEMBACKDROP_TYPE.
    let _ = slint::BackendSelector::new()
        .renderer_name("software".into())
        .select();

    let system_dark = read_windows_dark_mode();
    let reduced_motion = read_reduced_motion();
    let reduced_transparency = read_reduced_transparency();

    // Coalesced UI notification flag shared between runtime background threads & Slint event loop.
    let notify_pending = Arc::new(AtomicBool::new(false));
    let notify_flag = notify_pending.clone();
    let ui_visible_flag = Arc::new(AtomicBool::new(false));
    let ui_visible_cb = ui_visible_flag.clone();

    let notify_ui = Arc::new(move || {
        // Keep the Slint UI thread completely asleep while hidden in the tray (e.g. during gameplay).
        if !ui_visible_cb.load(Ordering::Acquire) {
            return;
        }
        if !notify_flag.swap(true, Ordering::AcqRel) {
            let flag = notify_flag.clone();
            if slint::invoke_from_event_loop(move || {
                flag.store(false, Ordering::Release);
                if let Some(h) = with_host(|h| h.clone()) {
                    h.sync_ui(false, false);
                }
            })
            .is_err()
            {
                notify_flag.store(false, Ordering::Release);
            }
        }
    });

    let runtime = match AppRuntime::new(read_only, smoke, system_dark, reduced_motion, notify_ui) {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("Initialization failed: {e}");
            return 1;
        }
    };

    let on_shell_event = Arc::new(|ev: ShellEvent| {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(h) = with_host(|h| h.clone()) {
                h.handle_shell_event(ev);
            }
        });
    });

    if smoke {
        let shell = match win32_host::spawn(runtime.clone(), read_only, smoke, on_shell_event) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Win32 shell host init failed: {e}");
                runtime.shutdown();
                return 1;
            }
        };

        let shell_for_sync = shell.clone();
        runtime.set_shell_sync_handler(Arc::new(move || {
            shell_for_sync.sync_tray_and_island();
        }));

        let tray_ok = shell.tray_registered();
        let tray_res = TrayWindow::new();
        let dash_res = DashboardWindow::new();
        let (slint_tray_ok, slint_dash_ok) = match (&tray_res, &dash_res) {
            (Ok(tray), Ok(dash)) => {
                let models = SlintModels::new(tray, dash);
                let snap = runtime.snapshot("dashboard", None);
                apply_theme(tray, dash, &snap, reduced_motion, reduced_transparency);
                let rec = HotkeyRecorderState::default();
                sync_tray(tray, &models, &snap, false, false);
                sync_dashboard(dash, &models, &snap, &rec, None, false);
                let t_theme = tray.global::<slint_bridge::ArkeTheme>();
                let d_theme = dash.global::<slint_bridge::ArkeTheme>();
                let theme_synced = t_theme.get_dark() == d_theme.get_dark()
                    && t_theme.get_glass() == d_theme.get_glass()
                    && t_theme.get_accent_key() == d_theme.get_accent_key()
                    && t_theme.get_reduced_transparency() == d_theme.get_reduced_transparency();
                (theme_synced, theme_synced)
            }
            (Ok(_), Err(e)) => {
                eprintln!("Smoke dashboard init error: {e}");
                (true, false)
            }
            (Err(e), Ok(_)) => {
                eprintln!("Smoke tray init error: {e}");
                (false, true)
            }
            (Err(e1), Err(e2)) => {
                eprintln!("Smoke tray/dashboard init errors: {e1} | {e2}");
                (false, false)
            }
        };

        let (summary, ..) = runtime.island_context();
        let dot_ok = island::render_desktop_dot_bitmap(18, 96, summary.signal, false).is_some();
        let pill_ok = island::render_preview_pill_bitmap(244, 32, 96, &summary).is_some();
        let snap = runtime.snapshot("dashboard", None);
        let hotkey_off_ok = !shell.hotkey_is_active();
        let mode_ok = snap.mode == "observeOnly" && snap.rung.is_dry_run && snap.settings.dry_run;

        println!(
            "v3.6.1 smoke: tray={tray_ok}, slint_tray={slint_tray_ok}, slint_dashboard={slint_dash_ok}, dot_bmp={dot_ok}, pill_bmp={pill_ok}, hotkey_default_off={hotkey_off_ok}, observe_only={mode_ok}"
        );
        println!(
            "GPU={} ({}) | NVML={} | PDH={} | ETW={} | Displays={} | Workload={} | Rung=R{}",
            snap.capabilities.gpu_name,
            snap.capabilities.gpu_status,
            snap.capabilities.nvml_status,
            snap.capabilities.pdh_status,
            snap.capabilities.etw_status,
            snap.displays.len(),
            snap.workload.label,
            snap.rung.active_rung,
        );

        drop(tray_res);
        drop(dash_res);
        shell.shutdown();
        runtime.shutdown();
        return if tray_ok
            && slint_tray_ok
            && slint_dash_ok
            && dot_ok
            && pill_ok
            && hotkey_off_ok
            && mode_ok
        {
            0
        } else {
            14
        };
    }

    // Create Slint windows before spawning the Win32 shell thread so Slint's event loop
    // provider is initialized before any shell event calls `invoke_from_event_loop`.
    let tray = match TrayWindow::new() {
        Ok(w) => w,
        Err(e) => {
            eprintln!("Slint TrayWindow init failed: {e}");
            runtime.shutdown();
            return 1;
        }
    };
    let dash = match DashboardWindow::new() {
        Ok(w) => w,
        Err(e) => {
            eprintln!("Slint DashboardWindow init failed: {e}");
            runtime.shutdown();
            return 1;
        }
    };

    let shell = match win32_host::spawn(runtime.clone(), read_only, smoke, on_shell_event) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Win32 shell host init failed: {e}");
            runtime.shutdown();
            return 1;
        }
    };

    {
        let shell_for_sync = shell.clone();
        runtime.set_shell_sync_handler(Arc::new(move || {
            shell_for_sync.sync_tray_and_island();
        }));
        let shell_for_toast = shell.clone();
        runtime.set_toast_handler(Arc::new(move |payload| {
            shell_for_toast.show_toast(payload);
        }));
    }

    let models = SlintModels::new(&tray, &dash);

    let host = Rc::new(HostState {
        runtime: runtime.clone(),
        shell: shell.clone(),
        tray,
        dash,
        models,
        hotkey_rec: RefCell::new(HotkeyRecorderState::default()),
        hovered_rung: Cell::new(None),
        tray_visible: Cell::new(false),
        dash_visible: Cell::new(false),
        ui_visible_flag,
        tray_compact: Cell::new(false),
        tray_shown_at: Cell::new(None),
        tray_hidden_at: Cell::new(None),
        ignore_tray_blur: Cell::new(false),
        reduced_transparency: Cell::new(reduced_transparency),
        read_only,
        smoke,
        shutting_down: Cell::new(false),
    });

    HOST_STATE.with(|c| *c.borrow_mut() = Some(host.clone()));

    // Wire Slint callbacks
    let dispatch: Rc<dyn Fn(V3UiCommand)> = Rc::new(|cmd| {
        if let Some(h) = with_host(|h| h.clone()) {
            h.dispatch_command(cmd);
        }
    });
    let hk_cb: Rc<dyn Fn(HotkeyAction)> = Rc::new(|act| {
        if let Some(h) = with_host(|h| h.clone()) {
            h.handle_hotkey_action(act);
        }
    });
    let hover_cb: Rc<dyn Fn(Option<i32>)> = Rc::new(|idx| {
        if let Some(h) = with_host(|h| h.clone()) {
            h.hovered_rung.set(idx);
            if h.dash_visible.get() {
                let eff_idx = idx.filter(|&i| (0..=5).contains(&i)).unwrap_or_else(|| {
                    if h.dash.get_is_dry_run() {
                        h.dash.get_proposed_rung().clamp(0, 5)
                    } else {
                        h.dash.get_active_rung().clamp(0, 5)
                    }
                });
                if let Some(item) = h.models.dash_rungs.row_data(eff_idx as usize) {
                    h.dash.set_rung_detail_text(item.detail);
                }
            }
        }
    });
    slint_bridge::wire_callbacks(&host.tray, &host.dash, dispatch, hk_cb, hover_cb);

    // Tray close & focus-loss auto-hide
    host.tray.window().on_close_requested(|| {
        if let Some(h) = with_host(|h| h.clone()) {
            h.hide_tray();
        }
        CloseRequestResponse::KeepWindowShown
    });
    host.tray.window().on_winit_window_event(|_win, ev| {
        if matches!(ev, WindowEvent::Focused(false)) {
            if let Some(h) = with_host(|h| h.clone()) {
                let within_grace = h
                    .tray_shown_at
                    .get()
                    .map(|t| t.elapsed() < Duration::from_millis(120))
                    .unwrap_or(false);
                if !h.ignore_tray_blur.get() && !within_grace && h.tray_visible.get() {
                    h.hide_tray();
                }
            }
        }
        WinitEventResult::Propagate
    });

    // Dashboard hide-on-close & maximize state tracking
    host.dash.window().on_close_requested(|| {
        if let Some(h) = with_host(|h| h.clone()) {
            h.hide_dashboard();
        }
        CloseRequestResponse::KeepWindowShown
    });
    host.dash.window().on_winit_window_event(|win, ev| {
        if matches!(ev, WindowEvent::Resized(_)) {
            if let Some(h) = with_host(|h| h.clone()) {
                h.dash.set_is_maximized(win.is_maximized());
            }
        }
        WinitEventResult::Propagate
    });

    // Ensure initial position doesn't flash at (0, 0)
    host.tray
        .window()
        .set_position(LogicalPosition::new(-16000.0_f32, -16000.0_f32));

    // Hydrate initial theme & state, reset coalesce flag before starting poll worker
    install_console_ctrl_handler(&runtime);
    notify_pending.store(false, Ordering::Release);
    host.sync_ui(true, true);
    runtime.start_background_loop();

    if start_dashboard {
        host.show_dashboard(None);
    } else if start_open {
        let pt = POINT::default();
        host.place_and_show_tray(pt);
    }

    let _ = slint::run_event_loop_until_quit();

    clear_console_ctrl_handler();
    host.quit_app();
    HOST_STATE.with(|c| *c.borrow_mut() = None);
    0
}
