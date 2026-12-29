//! Win32 UI host for Downshift v3.2.
//!
//! Key guarantees:
//! - Isolated `RegisterHotKey` + `MOD_NOREPEAT` on the main standard-user message loop with
//!   strictly non-blocking `WM_HOTKEY` handling (reads cached immutable `IslandSummary` and
//!   pre-rendered layered bitmap; zero disk I/O, zero hardware queries, zero WebView2 creation).
//! - Static layered `244 × 32 DIP` fullscreen preview pill (`WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE |
//!   WS_EX_LAYERED | WS_EX_TRANSPARENT`, `HWND_TOPMOST`, `2,800 ms` generation-bound timer).
//! - Shaped `18 DIP` contact-only desktop dot (`Bottom-right 32 DIP` default / `Top-center 48 DIP`
//!   option), `200 ms` hover dwell with `<= 3 DIP` travel, immediate `SW_HIDE` on fullscreen.
//! - Tray `328 / 304 DIP`, Dashboard `940 DIP` (responsive portrait min without forcing `380` into
//!   smaller work areas).
//! - Single cancellable `60 s` joint WebView2 teardown timer starting ONLY after BOTH tray and
//!   dashboard close; skips snapshot JS push to hidden WebViews; drops unchecked temp-dir fallback.

use crate::assets;
use crate::hotkey::{HotkeyManager, Win32HotkeyRegistrar};
use crate::ipc::{V3UiCommand, V3UiSnapshot};
use crate::island::{
    self, CachedBitmap, PreviewTarget, WorkArea, DWELL_MS, PREVIEW_AUTO_HIDE_MS,
};
use crate::runtime::AppRuntime;
use crate::tray::{
    TrayIcon, MENU_DASHBOARD, MENU_ELEVATE, MENU_EXIT, MENU_REFRESH, MENU_RESTORE_STOCK,
    MENU_RULES, MENU_SETTINGS, MENU_TRAY_VIEW, TRAY_WINDOW_TITLE, WM_APP_SUMMON, WM_TRAY_CALLBACK,
};
use dpi::{LogicalPosition, PhysicalSize};
use ps_core::{GlassMaterial, IslandBehavior, IslandPlacement, IslandSummary};
use raw_window_handle::{HandleError, HasWindowHandle, RawWindowHandle, Win32WindowHandle};
use std::cell::{Cell, RefCell};
use std::ffi::OsStr;
use std::num::NonZeroIsize;
use std::os::windows::ffi::OsStrExt;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMWA_SYSTEMBACKDROP_TYPE,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD,
    REG_VALUE_TYPE,
};
use windows::Win32::System::RemoteDesktop::{
    WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
    GetCursorPos, GetMessageW, GetWindowLongPtrW, IsIconic, IsWindowVisible, IsZoomed, KillTimer,
    PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SendMessageW,
    SetForegroundWindow, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    SystemParametersInfoW, TranslateMessage, CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA,
    HTCAPTION, MINMAXINFO, MSG, NCCALCSIZE_PARAMS, SPI_GETCLIENTAREAANIMATION, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SW_HIDE, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE,
    SW_SHOW, SW_SHOWNOACTIVATE, SW_SHOWNORMAL, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WA_INACTIVE,
    WM_ACTIVATE, WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_GETMINMAXINFO,
    WM_HOTKEY, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCCALCSIZE, WM_NCCREATE, WM_NCLBUTTONDOWN,
    WM_SETTINGCHANGE, WM_SIZE, WM_TIMER, WM_WTSSESSION_CHANGE, WNDCLASSW, WS_CLIPCHILDREN,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    WS_OVERLAPPEDWINDOW, WS_POPUP,
};
use wry::{Rect as WryRect, WebContext, WebView, WebViewBuilder};

const WM_APP_STATE_UPDATED: u32 = 0x8000 + 340;
const WM_APP_IPC_CMD: u32 = 0x8000 + 341;
const WM_APP_QUIT: u32 = 0x8000 + 342;

const TIMER_JOINT_TEARDOWN: usize = 701;
const JOINT_TEARDOWN_MS: u32 = 60_000;

const TIMER_PREVIEW_EXPIRE: usize = 702;
const TIMER_DOT_DWELL: usize = 703;
const WM_MOUSELEAVE: u32 = 0x02A3;

const WTS_SESSION_LOCK: usize = 0x7;
const WTS_SESSION_UNLOCK: usize = 0x8;

// DWM_SYSTEMBACKDROP_TYPE constants (Win11 22H2+)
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
    use windows::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
    };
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

pub fn read_windows_dark_mode() -> bool {
    let subkey = to_wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let val_name = to_wide("AppsUseLightTheme");
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_READ,
            &mut key,
        )
        .is_err()
        {
            return true;
        }
        let mut ty = REG_VALUE_TYPE::default();
        let mut val = 0u32;
        let mut size = std::mem::size_of::<u32>() as u32;
        let ok = RegQueryValueExW(
            key,
            PCWSTR(val_name.as_ptr()),
            None,
            Some(&mut ty),
            Some(&mut val as *mut u32 as *mut u8),
            Some(&mut size),
        )
        .is_ok();
        let _ = RegCloseKey(key);
        if ok && ty == REG_DWORD {
            val == 0
        } else {
            true
        }
    }
}

pub fn read_reduced_motion() -> bool {
    let mut anim_enabled: i32 = 1;
    unsafe {
        let ok = SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(&mut anim_enabled as *mut i32 as *mut core::ffi::c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        if ok.is_ok() {
            anim_enabled == 0
        } else {
            false
        }
    }
}

struct HwndHandle(HWND);

impl HasWindowHandle for HwndHandle {
    fn window_handle(&self) -> Result<raw_window_handle::WindowHandle<'_>, HandleError> {
        let nz = NonZeroIsize::new(self.0 .0 as isize).ok_or(HandleError::Unavailable)?;
        let handle = Win32WindowHandle::new(nz);
        Ok(unsafe { raw_window_handle::WindowHandle::borrow_raw(RawWindowHandle::Win32(handle)) })
    }
}

fn backdrop_for_glass(glass: GlassMaterial, is_tray: bool) -> u32 {
    match glass {
        GlassMaterial::Solid => DWMSBT_NONE,
        GlassMaterial::Mica => DWMSBT_MAINWINDOW,
        GlassMaterial::Acrylic => {
            if is_tray {
                DWMSBT_TRANSIENTWINDOW
            } else {
                DWMSBT_TRANSIENTWINDOW
            }
        }
    }
}

fn apply_dwm_surface(hwnd: HWND, backdrop_type: u32, dark: bool) {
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
        let margins = MARGINS {
            cxLeftWidth: -1,
            cxRightWidth: -1,
            cyTopHeight: -1,
            cyBottomHeight: -1,
        };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
    }
}

fn window_dpi(hwnd: HWND) -> u32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi >= 72 {
        dpi
    } else {
        96
    }
}

fn window_dpi_scale(hwnd: HWND) -> f64 {
    f64::from(window_dpi(hwnd)) / 96.0
}

fn monitor_work_area_for_point(pt: POINT) -> RECT {
    unsafe {
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return mi.rcWork;
        }
    }
    RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    }
}

fn monitor_work_area_for_window(hwnd: HWND) -> RECT {
    unsafe {
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return mi.rcWork;
        }
    }
    RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    }
}

/// Re-entrancy-safe Win32 UI host for v3.2.
pub struct AppUi {
    runtime: Arc<AppRuntime>,
    tray_hwnd: HWND,
    popover_hwnd: HWND,
    dashboard_hwnd: HWND,
    dot_hwnd: HWND,
    preview_hwnd: HWND,
    taskbar_created_msg: u32,
    tray: RefCell<TrayIcon>,
    hotkeys: RefCell<HotkeyManager<Win32HotkeyRegistrar>>,
    web_ctx: RefCell<WebContext>,
    popover_wv: RefCell<Option<WebView>>,
    dashboard_wv: RefCell<Option<WebView>>,
    popover_hidden_at: Cell<Option<Instant>>,
    teardown_armed: Cell<bool>,
    teardown_gen: Cell<u64>,
    ignore_popover_blur: Cell<bool>,
    // Cached UI-thread state for lock-free / non-blocking WM_HOTKEY handling
    cached_summary: RefCell<Arc<IslandSummary>>,
    cached_summary_seq: Cell<u64>,
    cached_pill_bmp: RefCell<Option<(u64, u32, i32, i32, CachedBitmap)>>,
    cached_dot_bmp: RefCell<Option<(u64, u32, i32, bool, CachedBitmap)>>,
    preview_visible: Cell<bool>,
    preview_gen: Cell<u64>,
    preview_from_hover: Cell<bool>,
    dot_hovered: Cell<bool>,
    dot_dwell_gen: Cell<u64>,
    dot_dwell_start_pt: Cell<POINT>,
    dot_dpi: Cell<u32>,
    pending_cmds: Arc<Mutex<Vec<V3UiCommand>>>,
    read_only: bool,
    smoke: bool,
    smoke_wv_dir: Option<std::path::PathBuf>,
}

thread_local! {
    static APP_UI: RefCell<Option<Rc<AppUi>>> = const { RefCell::new(None) };
}

fn current_ui() -> Option<Rc<AppUi>> {
    APP_UI.with(|cell| cell.borrow().clone())
}

pub fn run_app(read_only: bool, smoke: bool, start_open: bool, start_dashboard: bool) -> i32 {
    let tray_class = to_wide("DownshiftV3.TrayHost");
    let pop_class = to_wide("DownshiftV3.TrayFlyout");
    let dash_class = to_wide("DownshiftV3.Dashboard");
    let dot_class = to_wide("DownshiftV3.DesktopDot");
    let preview_class = to_wide("DownshiftV3.GamePreview");
    let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };

    unsafe {
        let wc_tray = WNDCLASSW {
            lpfnWndProc: Some(tray_wndproc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(tray_class.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc_tray);

        let wc_pop = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(popover_wndproc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(pop_class.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc_pop);

        let wc_dash = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(dashboard_wndproc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(dash_class.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc_dash);

        let wc_dot = WNDCLASSW {
            lpfnWndProc: Some(dot_wndproc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(dot_class.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc_dot);

        let wc_preview = WNDCLASSW {
            lpfnWndProc: Some(preview_wndproc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(preview_class.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc_preview);
    }

    let tray_title = to_wide(if smoke {
        "Downshift.Tests"
    } else {
        TRAY_WINDOW_TITLE
    });
    let app_title = to_wide("Downshift");
    let dot_title = to_wide("Downshift Indicator");
    let preview_title = to_wide("Downshift Preview");

    let tray_hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            PCWSTR(tray_class.as_ptr()),
            PCWSTR(tray_title.as_ptr()),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .expect("Failed to create tray host window")
    };

    let popover_hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            PCWSTR(pop_class.as_ptr()),
            PCWSTR(app_title.as_ptr()),
            WS_POPUP | WS_CLIPCHILDREN,
            -16000,
            -16000,
            328,
            560,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .expect("Failed to create tray flyout window")
    };

    let dashboard_hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            PCWSTR(dash_class.as_ptr()),
            PCWSTR(app_title.as_ptr()),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            100,
            100,
            940,
            700,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .expect("Failed to create dashboard window")
    };

    // Shaped contact-only desktop dot (never activates, layered premultiplied alpha).
    let dot_hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
            PCWSTR(dot_class.as_ptr()),
            PCWSTR(dot_title.as_ptr()),
            WS_POPUP,
            -16000,
            -16000,
            18,
            18,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .expect("Failed to create desktop dot window")
    };

    // Static click-through fullscreen preview pill (never activates, never intercepts clicks).
    let preview_hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
            PCWSTR(preview_class.as_ptr()),
            PCWSTR(preview_title.as_ptr()),
            WS_POPUP,
            -16000,
            -16000,
            244,
            32,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .expect("Failed to create fullscreen preview window")
    };

    let tray_hwnd_raw = tray_hwnd.0 as isize;
    let notify_ui = Arc::new(move || unsafe {
        let _ = PostMessageW(
            Some(HWND(tray_hwnd_raw as *mut _)),
            WM_APP_STATE_UPDATED,
            WPARAM(0),
            LPARAM(0),
        );
    });

    let system_dark = read_windows_dark_mode();
    let reduced_motion = read_reduced_motion();
    let runtime = match AppRuntime::new(read_only, smoke, system_dark, reduced_motion, notify_ui) {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("Initialization failed: {e}");
            unsafe {
                let _ = DestroyWindow(preview_hwnd);
                let _ = DestroyWindow(dot_hwnd);
                let _ = DestroyWindow(popover_hwnd);
                let _ = DestroyWindow(dashboard_hwnd);
                let _ = DestroyWindow(tray_hwnd);
            }
            return 1;
        }
    };

    // Drop unchecked temp-dir WebView2 data fallback (PREBUILD-SCRUTINY-V3.md §3).
    let smoke_wv_dir = if smoke {
        let d = runtime
            .store()
            .root()
            .join(format!("smoke-wv-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        Some(d)
    } else {
        None
    };

    let webview_dir = match &smoke_wv_dir {
        Some(d) => d.clone(),
        None => match runtime.store().webview_data_dir() {
            Ok(d) => d,
            Err(e) => {
                eprintln!("WebView2 data directory error: {e}");
                runtime.shutdown();
                unsafe {
                    let _ = DestroyWindow(preview_hwnd);
                    let _ = DestroyWindow(dot_hwnd);
                    let _ = DestroyWindow(popover_hwnd);
                    let _ = DestroyWindow(dashboard_hwnd);
                    let _ = DestroyWindow(tray_hwnd);
                }
                return 1;
            }
        },
    };
    let web_ctx = WebContext::new(Some(webview_dir));

    let dark = runtime.resolved_dark_mode();
    let glass = runtime.resolved_glass();
    apply_dwm_surface(popover_hwnd, backdrop_for_glass(glass, true), dark);
    apply_dwm_surface(dashboard_hwnd, backdrop_for_glass(glass, false), dark);

    let tray = TrayIcon::new(tray_hwnd, smoke);
    let hotkeys = HotkeyManager::new(Win32HotkeyRegistrar::new(tray_hwnd));
    let taskbar_created_msg =
        unsafe { RegisterWindowMessageW(PCWSTR(to_wide("TaskbarCreated").as_ptr())) };

    unsafe {
        let _ = WTSRegisterSessionNotification(tray_hwnd, NOTIFY_FOR_THIS_SESSION);
    }

    let (init_summary, init_seq, ..) = runtime.island_context();

    let ui = Rc::new(AppUi {
        runtime: runtime.clone(),
        tray_hwnd,
        popover_hwnd,
        dashboard_hwnd,
        dot_hwnd,
        preview_hwnd,
        taskbar_created_msg,
        tray: RefCell::new(tray),
        hotkeys: RefCell::new(hotkeys),
        web_ctx: RefCell::new(web_ctx),
        popover_wv: RefCell::new(None),
        dashboard_wv: RefCell::new(None),
        popover_hidden_at: Cell::new(None),
        teardown_armed: Cell::new(false),
        teardown_gen: Cell::new(0),
        ignore_popover_blur: Cell::new(false),
        cached_summary: RefCell::new(init_summary),
        cached_summary_seq: Cell::new(init_seq),
        cached_pill_bmp: RefCell::new(None),
        cached_dot_bmp: RefCell::new(None),
        preview_visible: Cell::new(false),
        preview_gen: Cell::new(0),
        preview_from_hover: Cell::new(false),
        dot_hovered: Cell::new(false),
        dot_dwell_gen: Cell::new(0),
        dot_dwell_start_pt: Cell::new(POINT::default()),
        dot_dpi: Cell::new(96),
        pending_cmds: Arc::new(Mutex::new(Vec::new())),
        read_only,
        smoke,
        smoke_wv_dir: smoke_wv_dir.clone(),
    });

    APP_UI.with(|cell| {
        *cell.borrow_mut() = Some(ui.clone());
    });

    if smoke {
        let exit_code = ui.run_smoke();
        runtime.shutdown();
        ui.hotkeys.borrow_mut().clear();
        drop(ui);
        APP_UI.with(|cell| {
            *cell.borrow_mut() = None;
        });
        unsafe {
            let _ = WTSUnRegisterSessionNotification(tray_hwnd);
            let _ = DestroyWindow(preview_hwnd);
            let _ = DestroyWindow(dot_hwnd);
            let _ = DestroyWindow(popover_hwnd);
            let _ = DestroyWindow(dashboard_hwnd);
            let _ = DestroyWindow(tray_hwnd);
        }
        if let Some(d) = smoke_wv_dir {
            let _ = std::fs::remove_dir_all(d);
        }
        return exit_code;
    }

    // Apply persisted hotkey binding (default is Off; never blocks startup if contended).
    ui.apply_saved_hotkey_on_startup();
    ui.sync_tray();
    ui.sync_island_state();

    runtime.start_background_loop();

    if start_dashboard {
        ui.show_dashboard(None);
    } else if start_open {
        ui.show_popover();
    }
    drop(ui);

    // Standard Win32 message loop
    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = KillTimer(Some(tray_hwnd), TIMER_JOINT_TEARDOWN);
        let _ = KillTimer(Some(tray_hwnd), TIMER_PREVIEW_EXPIRE);
        let _ = KillTimer(Some(dot_hwnd), TIMER_DOT_DWELL);
    }

    runtime.shutdown_restore();
    if let Some(ui) = current_ui() {
        ui.hotkeys.borrow_mut().clear();
        island::hide_immediate(ui.preview_hwnd);
        island::hide_immediate(ui.dot_hwnd);
    }
    APP_UI.with(|cell| {
        *cell.borrow_mut() = None;
    });
    unsafe {
        let _ = WTSUnRegisterSessionNotification(tray_hwnd);
        let _ = DestroyWindow(preview_hwnd);
        let _ = DestroyWindow(dot_hwnd);
        let _ = DestroyWindow(popover_hwnd);
        let _ = DestroyWindow(dashboard_hwnd);
        let _ = DestroyWindow(tray_hwnd);
    }
    0
}

impl AppUi {
    fn apply_saved_hotkey_on_startup(&self) {
        let cfg = self.runtime.config_copy();
        if cfg.island_behavior == IslandBehavior::Off || !cfg.fullscreen_hotkey_enabled {
            self.hotkeys.borrow_mut().clear();
            self.runtime.set_hotkey_runtime_status(None, None);
            return;
        }
        let res = self.hotkeys.borrow_mut().apply_binding(
            true,
            cfg.fullscreen_hotkey_modifiers,
            cfg.fullscreen_hotkey_vk,
        );
        match res {
            Ok(Some(chord)) => {
                self.runtime
                    .set_hotkey_runtime_status(Some(chord.format_label()), None);
            }
            Ok(None) => {
                self.runtime.set_hotkey_runtime_status(None, None);
            }
            Err(err) => {
                self.runtime.set_hotkey_runtime_status(None, Some(err));
            }
        }
    }

    fn sync_tray(&self) {
        let (color, tip) = self.runtime.tray_summary();
        if let Ok(mut tray) = self.tray.try_borrow_mut() {
            tray.update(color, &tip);
        }
    }

    fn build_child_webview(&self, hwnd: HWND, surface: &str) -> Result<WebView, String> {
        let pending = self.pending_cmds.clone();
        let tray_raw = self.tray_hwnd.0 as isize;
        let html = assets::build_surface_html(surface);
        let bounds = client_wry_rect(hwnd);
        let handle = HwndHandle(hwnd);
        let mut ctx = self
            .web_ctx
            .try_borrow_mut()
            .map_err(|_| "WebContext busy".to_string())?;
        WebViewBuilder::new_with_web_context(&mut ctx)
            .with_transparent(true)
            .with_background_color((0, 0, 0, 0))
            .with_devtools(false)
            // Restrict navigation strictly to embedded HTML (no http/https/file/js/arbitrary data).
            .with_navigation_handler(|url| {
                url == "about:blank" || url.starts_with("data:text/html")
            })
            .with_ipc_handler(move |req| {
                if let Ok(cmd) = serde_json::from_str::<V3UiCommand>(req.body()) {
                    if let Ok(mut q) = pending.lock() {
                        q.push(cmd);
                    }
                    unsafe {
                        let _ = PostMessageW(
                            Some(HWND(tray_raw as *mut _)),
                            WM_APP_IPC_CMD,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
            })
            .with_bounds(bounds)
            .with_html(html)
            .build_as_child(&handle)
            .map_err(|e| format!("WebView2 {surface} init failed: {e}"))
    }

    fn ensure_popover_webview(&self) -> Result<(), String> {
        if self.popover_wv.borrow().is_some() {
            return Ok(());
        }
        let wv = self.build_child_webview(self.popover_hwnd, "tray")?;
        *self.popover_wv.borrow_mut() = Some(wv);
        Ok(())
    }

    fn ensure_dashboard_webview(&self) -> Result<(), String> {
        if self.dashboard_wv.borrow().is_some() {
            return Ok(());
        }
        let wv = self.build_child_webview(self.dashboard_hwnd, "dashboard")?;
        *self.dashboard_wv.borrow_mut() = Some(wv);
        Ok(())
    }

    /// Push snapshot ONLY to visible WebViews (skip serialization & script eval when hidden!).
    fn push_snapshot_visible(&self, requested_page: Option<String>, force_tray: bool, force_dash: bool) {
        let tray_vis = force_tray || unsafe { IsWindowVisible(self.popover_hwnd).as_bool() };
        let dash_vis = force_dash || unsafe { IsWindowVisible(self.dashboard_hwnd).as_bool() };
        if !tray_vis && !dash_vis {
            return;
        }

        if tray_vis {
            let snap: V3UiSnapshot = self.runtime.snapshot("tray", None);
            if let Ok(json) = serde_json::to_string(&snap) {
                let js = format!("window.__PS_RECEIVE__ && window.__PS_RECEIVE__({json});");
                if let Ok(guard) = self.popover_wv.try_borrow() {
                    if let Some(ref wv) = *guard {
                        let _ = wv.evaluate_script(&js);
                    }
                }
            }
        }

        if dash_vis {
            let snap: V3UiSnapshot = self.runtime.snapshot("dashboard", requested_page);
            if let Ok(json) = serde_json::to_string(&snap) {
                let js = format!("window.__PS_RECEIVE__ && window.__PS_RECEIVE__({json});");
                if let Ok(guard) = self.dashboard_wv.try_borrow() {
                    if let Some(ref wv) = *guard {
                        let _ = wv.evaluate_script(&js);
                    }
                }
            }
        }
    }

    fn update_visibility_and_teardown_timer(&self) {
        let tray_vis = unsafe { IsWindowVisible(self.popover_hwnd).as_bool() };
        let dash_vis = unsafe { IsWindowVisible(self.dashboard_hwnd).as_bool() };
        let any_vis = tray_vis || dash_vis;
        self.runtime.set_ui_visible(any_vis);

        if any_vis {
            // Cancel the single joint 60 s teardown timer on reopen.
            if self.teardown_armed.get() {
                unsafe {
                    let _ = KillTimer(Some(self.tray_hwnd), TIMER_JOINT_TEARDOWN);
                }
                self.teardown_armed.set(false);
                self.teardown_gen.set(self.teardown_gen.get().wrapping_add(1));
            }
        } else {
            // Start ONE joint 60 s teardown timer only once BOTH surfaces are closed.
            let has_wv = self.popover_wv.borrow().is_some() || self.dashboard_wv.borrow().is_some();
            if has_wv && !self.teardown_armed.get() {
                self.teardown_gen.set(self.teardown_gen.get().wrapping_add(1));
                self.teardown_armed.set(true);
                unsafe {
                    let _ = SetTimer(
                        Some(self.tray_hwnd),
                        TIMER_JOINT_TEARDOWN,
                        JOINT_TEARDOWN_MS,
                        None,
                    );
                }
            }
        }
    }

    fn handle_joint_teardown_timer(&self) {
        unsafe {
            let _ = KillTimer(Some(self.tray_hwnd), TIMER_JOINT_TEARDOWN);
        }
        if !self.teardown_armed.get() {
            return;
        }
        self.teardown_armed.set(false);

        let tray_vis = unsafe { IsWindowVisible(self.popover_hwnd).as_bool() };
        let dash_vis = unsafe { IsWindowVisible(self.dashboard_hwnd).as_bool() };
        if !tray_vis && !dash_vis {
            if let Ok(mut guard) = self.popover_wv.try_borrow_mut() {
                *guard = None;
            }
            if let Ok(mut guard) = self.dashboard_wv.try_borrow_mut() {
                *guard = None;
            }
        }
    }

    /// Update cached immutable summary + pre-rendered bitmaps OFF the hotkey input path,
    /// and sync the desktop dot visibility/position immediately.
    fn sync_island_state(&self) {
        let (summary, seq, behavior, placement, living_presence, is_fullscreen, _bq, _fg_disp, displays) =
            self.runtime.island_context();

        *self.cached_summary.borrow_mut() = Arc::clone(&summary);
        self.cached_summary_seq.set(seq);

        if is_fullscreen || behavior == IslandBehavior::Off {
            // Immediate SW_HIDE on fullscreen or Off (no fade over games!).
            self.cancel_dot_dwell();
            island::hide_immediate(self.dot_hwnd);
            if behavior == IslandBehavior::Off {
                self.hide_preview();
            }
            return;
        }

        // Hide an active fullscreen preview when returning to desktop? Only keep hover peeks if hovered.
        if self.preview_visible.get() && !self.preview_from_hover.get() {
            // Keep explicit timed preview until its 2.8 s expiry or second chord press.
        }

        let target_display = displays
            .iter()
            .find(|d| d.primary)
            .or_else(|| displays.first());
        let work = match target_display {
            Some(d) => WorkArea::from_display(d),
            None => WorkArea::from_rect(monitor_work_area_for_window(self.tray_hwnd), 96),
        };
        let rect = island::compute_desktop_dot_rect(work, placement);
        self.dot_dpi.set(work.dpi);

        // Pre-render dot bitmap only when summary seq, DPI, size, or hover state changes.
        let hover_lift = living_presence
            && self.dot_hovered.get()
            && !self.runtime.is_reduced_motion();
        let needs_dot_render = {
            let g = self.cached_dot_bmp.borrow();
            match &*g {
                Some((s, dpi, sz, hl, _)) => {
                    *s != seq || *dpi != work.dpi || *sz != rect.w || *hl != hover_lift
                }
                None => true,
            }
        };
        if needs_dot_render {
            if let Some(bmp) = island::render_desktop_dot_bitmap(
                rect.w,
                work.dpi,
                summary.signal,
                hover_lift,
            ) {
                island::present_layered_bitmap(self.dot_hwnd, &bmp, rect.x, rect.y);
                island::apply_elliptic_hit_region(self.dot_hwnd, rect.w);
                *self.cached_dot_bmp.borrow_mut() = Some((seq, work.dpi, rect.w, hover_lift, bmp));
            }
        }

        if island::should_show_desktop_dot(behavior, is_fullscreen) {
            island::show_dot_noactivate(self.dot_hwnd, rect);
        }

        // Pre-render preview pill bitmap off the hotkey input path so WM_HOTKEY is instant.
        let pill_rect = island::compute_preview_pill_rect(work, placement);
        let needs_pill_render = {
            let g = self.cached_pill_bmp.borrow();
            match &*g {
                Some((s, dpi, w, h, _)) => {
                    *s != seq || *dpi != work.dpi || *w != pill_rect.w || *h != pill_rect.h
                }
                None => true,
            }
        };
        if needs_pill_render {
            if let Some(bmp) = island::render_preview_pill_bitmap(
                pill_rect.w,
                pill_rect.h,
                work.dpi,
                &summary,
            ) {
                *self.cached_pill_bmp.borrow_mut() =
                    Some((seq, work.dpi, pill_rect.w, pill_rect.h, bmp));
            }
        }
    }

    fn show_preview_for_target(&self, work: WorkArea, placement: IslandPlacement, from_hover: bool) {
        let summary = self.cached_summary.borrow().clone();
        let seq = self.cached_summary_seq.get();
        let pill_rect = island::compute_preview_pill_rect(work, placement);

        // Reuse pre-rendered bitmap whenever DPI & size match (zero render work on hot path!).
        let need_render = {
            let g = self.cached_pill_bmp.borrow();
            match &*g {
                Some((s, dpi, w, h, _)) => {
                    *s != seq || *dpi != work.dpi || *w != pill_rect.w || *h != pill_rect.h
                }
                None => true,
            }
        };
        if need_render {
            if let Some(bmp) = island::render_preview_pill_bitmap(
                pill_rect.w,
                pill_rect.h,
                work.dpi,
                &summary,
            ) {
                *self.cached_pill_bmp.borrow_mut() =
                    Some((seq, work.dpi, pill_rect.w, pill_rect.h, bmp));
            }
        }

        if let Some((_, _, _, _, ref bmp)) = *self.cached_pill_bmp.borrow() {
            island::present_layered_bitmap(self.preview_hwnd, bmp, pill_rect.x, pill_rect.y);
            island::show_preview_topmost_noactivate(self.preview_hwnd, pill_rect);
            self.preview_visible.set(true);
            self.preview_from_hover.set(from_hover);

            let next_gen = self.preview_gen.get().wrapping_add(1);
            self.preview_gen.set(next_gen);
            if !from_hover {
                unsafe {
                    let _ = SetTimer(
                        Some(self.tray_hwnd),
                        TIMER_PREVIEW_EXPIRE,
                        PREVIEW_AUTO_HIDE_MS,
                        None,
                    );
                }
            }
        }
    }

    fn hide_preview(&self) {
        unsafe {
            let _ = KillTimer(Some(self.tray_hwnd), TIMER_PREVIEW_EXPIRE);
        }
        self.preview_gen.set(self.preview_gen.get().wrapping_add(1));
        self.preview_visible.set(false);
        self.preview_from_hover.set(false);
        island::hide_immediate(self.preview_hwnd);
    }

    /// Strictly non-blocking `WM_HOTKEY` handler (P0.1 / §2).
    /// Zero process scans, zero hardware queries, zero disk I/O, zero WebView creation!
    fn handle_hotkey(&self, hotkey_id: i32) {
        if !self.hotkeys.borrow().is_current_id(hotkey_id) {
            // Ignore retired hotkey IDs cleanly.
            return;
        }

        // Toggle off on second chord press.
        if self.preview_visible.get() && !self.preview_from_hover.get() {
            self.hide_preview();
            return;
        }

        let (_, _, behavior, placement, _, is_fullscreen, borderless_qualified, fg_display_id, displays) =
            self.runtime.island_context();

        if behavior == IslandBehavior::Off {
            self.hide_preview();
            return;
        }

        match island::decide_preview_target(
            is_fullscreen,
            borderless_qualified,
            fg_display_id.as_deref(),
            &displays,
        ) {
            PreviewTarget::SameScreen(disp) | PreviewTarget::SecondaryScreen(disp) => {
                let work = WorkArea::from_display(&disp);
                self.show_preview_for_target(work, placement, false);
            }
            PreviewTarget::Hidden(reason) => {
                self.hide_preview();
                self.runtime.record_preview_skip_reason(reason);
            }
        }
    }

    fn cancel_dot_dwell(&self) {
        unsafe {
            let _ = KillTimer(Some(self.dot_hwnd), TIMER_DOT_DWELL);
        }
        self.dot_dwell_gen.set(self.dot_dwell_gen.get().wrapping_add(1));
    }

    fn handle_dot_mouse_move(&self) {
        let (_, _, behavior, _, living_presence, is_fullscreen, _, _, _) =
            self.runtime.island_context();
        if behavior == IslandBehavior::Off || is_fullscreen {
            return;
        }

        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }

        if !self.dot_hovered.get() {
            self.dot_hovered.set(true);
            let mut tme = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: self.dot_hwnd,
                dwHoverTime: 0,
            };
            unsafe {
                let _ = TrackMouseEvent(&mut tme);
            }

            if living_presence && !self.runtime.is_reduced_motion() {
                self.sync_island_state();
            }

            if behavior == IslandBehavior::Hover {
                self.dot_dwell_start_pt.set(pt);
                let next_gen = self.dot_dwell_gen.get().wrapping_add(1);
                self.dot_dwell_gen.set(next_gen);
                unsafe {
                    let _ = SetTimer(Some(self.dot_hwnd), TIMER_DOT_DWELL, DWELL_MS, None);
                }
            }
        } else if behavior == IslandBehavior::Hover {
            // Reset dwell if pointer travels > 3 DIP before dwell fires.
            if !island::within_dwell_travel(self.dot_dwell_start_pt.get(), pt, self.dot_dpi.get())
                && !self.preview_visible.get()
            {
                self.dot_dwell_start_pt.set(pt);
                let next_gen = self.dot_dwell_gen.get().wrapping_add(1);
                self.dot_dwell_gen.set(next_gen);
                unsafe {
                    let _ = SetTimer(Some(self.dot_hwnd), TIMER_DOT_DWELL, DWELL_MS, None);
                }
            }
        }
    }

    fn handle_dot_mouse_leave(&self) {
        self.dot_hovered.set(false);
        self.cancel_dot_dwell();
        if self.preview_from_hover.get() {
            self.hide_preview();
        }
        self.sync_island_state();
    }

    fn handle_dot_dwell_fired(&self) {
        self.cancel_dot_dwell();
        if !self.dot_hovered.get() {
            return;
        }
        let (_, _, behavior, placement, _, is_fullscreen, _, _, displays) =
            self.runtime.island_context();
        if behavior != IslandBehavior::Hover || is_fullscreen {
            return;
        }
        // Hover peek shows the non-activating static pill (never steals focus or opens WebView2!).
        let target_display = displays
            .iter()
            .find(|d| d.primary)
            .or_else(|| displays.first());
        let work = match target_display {
            Some(d) => WorkArea::from_display(d),
            None => WorkArea::from_rect(monitor_work_area_for_window(self.dot_hwnd), 96),
        };
        self.show_preview_for_target(work, placement, true);
    }

    fn place_popover(&self) {
        let pt = self.tray.borrow().anchor_point();
        let work = monitor_work_area_for_point(pt);
        let scale = window_dpi_scale(self.popover_hwnd);
        let work_w_dp = ((work.right - work.left) as f64 / scale).max(280.0);
        let work_h_dp = ((work.bottom - work.top) as f64 / scale).max(320.0);

        // v3.2 tray sizes: 328 DIP standard, 304 DIP compact.
        let width_dp = if work_w_dp < 420.0 || work_h_dp < 640.0 {
            304.0
        } else {
            328.0
        };
        let pref_h_dp: f64 = if width_dp <= 304.0 { 480.0 } else { 580.0 };
        let height_dp = pref_h_dp.min((work_h_dp - 24.0).max(280.0));

        let width_px = (width_dp * scale).round() as i32;
        let height_px = (height_dp * scale).round() as i32;
        let margin_px = (12.0 * scale).round() as i32;

        let x = (work.right - margin_px - width_px).max(work.left + margin_px);
        let y = (work.bottom - margin_px - height_px).max(work.top + margin_px);

        unsafe {
            let _ = SetWindowPos(
                self.popover_hwnd,
                None,
                x,
                y,
                width_px,
                height_px,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        if let Ok(guard) = self.popover_wv.try_borrow() {
            if let Some(ref wv) = *guard {
                let _ = wv.set_bounds(client_wry_rect(self.popover_hwnd));
            }
        }
    }

    fn show_popover(&self) {
        if unsafe { IsWindowVisible(self.popover_hwnd).as_bool() } {
            self.hide_popover();
            return;
        }
        if let Some(t) = self.popover_hidden_at.get() {
            if t.elapsed() < Duration::from_millis(175) {
                return;
            }
        }
        self.hide_preview();
        self.popover_hidden_at.set(None);
        self.ignore_popover_blur.set(true);
        self.place_popover();
        let _ = self.ensure_popover_webview();
        self.sync_theme_dwm();
        // Restore latest snapshot before showing.
        self.push_snapshot_visible(None, true, false);
        unsafe {
            let _ = ShowWindow(self.popover_hwnd, SW_SHOW);
            let _ = SetForegroundWindow(self.popover_hwnd);
        }
        self.ignore_popover_blur.set(false);
        self.update_visibility_and_teardown_timer();
        self.runtime.refresh_async();
    }

    fn hide_popover(&self) {
        if unsafe { IsWindowVisible(self.popover_hwnd).as_bool() } {
            unsafe {
                let _ = ShowWindow(self.popover_hwnd, SW_HIDE);
            }
            self.popover_hidden_at.set(Some(Instant::now()));
            self.update_visibility_and_teardown_timer();
        }
    }

    fn show_dashboard(&self, page: Option<String>) {
        self.hide_popover();
        self.hide_preview();
        let _ = self.ensure_dashboard_webview();
        self.sync_theme_dwm();

        if !unsafe { IsWindowVisible(self.dashboard_hwnd).as_bool() } {
            let work = monitor_work_area_for_window(self.dashboard_hwnd);
            let work_w = (work.right - work.left).max(200);
            let work_h = (work.bottom - work.top).max(200);
            let scale = window_dpi_scale(self.dashboard_hwnd);
            // v3.2 dashboard frame: 940 DIP clamped cleanly inside work area.
            let w_px = ((940.0 * scale).round() as i32).min((work_w - 32).max(work_w.min(300)));
            let h_px = ((700.0 * scale).round() as i32).min((work_h - 32).max(work_h.min(360)));
            let x = work.left + ((work_w - w_px) / 2).max(0);
            let y = work.top + ((work_h - h_px) / 2).max(0);
            unsafe {
                let _ = SetWindowPos(
                    self.dashboard_hwnd,
                    None,
                    x,
                    y,
                    w_px,
                    h_px,
                    SWP_NOZORDER | SWP_FRAMECHANGED,
                );
            }
        }
        if let Ok(guard) = self.dashboard_wv.try_borrow() {
            if let Some(ref wv) = *guard {
                let _ = wv.set_bounds(client_wry_rect(self.dashboard_hwnd));
            }
        }
        // Restore latest snapshot before showing.
        self.push_snapshot_visible(page, false, true);
        unsafe {
            if IsIconic(self.dashboard_hwnd).as_bool() {
                let _ = ShowWindow(self.dashboard_hwnd, SW_RESTORE);
            } else {
                let _ = ShowWindow(self.dashboard_hwnd, SW_SHOW);
            }
            let _ = SetForegroundWindow(self.dashboard_hwnd);
        }
        self.update_visibility_and_teardown_timer();
        self.runtime.refresh_async();
    }

    fn hide_dashboard(&self) {
        if unsafe { IsWindowVisible(self.dashboard_hwnd).as_bool() } {
            unsafe {
                let _ = ShowWindow(self.dashboard_hwnd, SW_HIDE);
            }
            self.update_visibility_and_teardown_timer();
        }
    }

    fn sync_theme_dwm(&self) {
        let dark = self.runtime.resolved_dark_mode();
        let glass = self.runtime.resolved_glass();
        apply_dwm_surface(self.popover_hwnd, backdrop_for_glass(glass, true), dark);
        apply_dwm_surface(self.dashboard_hwnd, backdrop_for_glass(glass, false), dark);
    }

    fn drain_ipc_commands(&self) {
        let cmds: Vec<V3UiCommand> = {
            let mut q = self.pending_cmds.lock().unwrap();
            std::mem::take(&mut *q)
        };
        for cmd in cmds {
            match cmd {
                V3UiCommand::Ready { surface } => {
                    if surface == "tray" || surface == "popover" {
                        self.push_snapshot_visible(None, true, false);
                    } else {
                        self.push_snapshot_visible(None, false, true);
                    }
                }
                V3UiCommand::OpenDashboard { page } => {
                    self.show_dashboard(page);
                }
                V3UiCommand::DismissPopover => {
                    self.hide_popover();
                }
                V3UiCommand::DragWindow => unsafe {
                    let _ = ReleaseCapture();
                    SendMessageW(
                        self.dashboard_hwnd,
                        WM_NCLBUTTONDOWN,
                        Some(WPARAM(HTCAPTION as usize)),
                        Some(LPARAM(0)),
                    );
                },
                V3UiCommand::WindowAction { action } => match action.as_str() {
                    "minimize" => unsafe {
                        let _ = ShowWindow(self.dashboard_hwnd, SW_MINIMIZE);
                    },
                    "maximize" => unsafe {
                        if IsZoomed(self.dashboard_hwnd).as_bool() {
                            let _ = ShowWindow(self.dashboard_hwnd, SW_RESTORE);
                        } else {
                            let _ = ShowWindow(self.dashboard_hwnd, SW_MAXIMIZE);
                        }
                    },
                    "close" => self.hide_dashboard(),
                    _ => {}
                },
                V3UiCommand::SetFullscreenHotkey {
                    enabled,
                    modifiers,
                    vk,
                    label: _,
                } => {
                    let res = self.hotkeys.borrow_mut().apply_binding(enabled, modifiers, vk);
                    match res {
                        Ok(Some(chord)) => {
                            self.runtime.persist_hotkey_config(
                                true,
                                chord.modifiers,
                                chord.vk,
                                chord.format_label(),
                            );
                        }
                        Ok(None) => {
                            let cfg = self.runtime.config_copy();
                            self.runtime.persist_hotkey_config(
                                false,
                                cfg.fullscreen_hotkey_modifiers,
                                cfg.fullscreen_hotkey_vk,
                                cfg.fullscreen_hotkey_chord,
                            );
                        }
                        Err(err) => {
                            // Keep previous active binding and surface actionable error!
                            let active_lbl = self
                                .hotkeys
                                .borrow()
                                .active_chord()
                                .map(|c| c.format_label());
                            self.runtime.set_hotkey_runtime_status(active_lbl, Some(err));
                        }
                    }
                }
                V3UiCommand::ClearFullscreenHotkey => {
                    self.hotkeys.borrow_mut().clear();
                    self.hide_preview();
                    self.runtime.persist_hotkey_clear();
                }
                V3UiCommand::RelaunchElevated => {
                    self.relaunch_as_admin();
                }
                V3UiCommand::InstallUpdate => {
                    let tray_raw = self.tray_hwnd.0 as isize;
                    let on_quit = Arc::new(move || unsafe {
                        let _ = PostMessageW(
                            Some(HWND(tray_raw as *mut _)),
                            WM_APP_QUIT,
                            WPARAM(0),
                            LPARAM(0),
                        );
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
                        crate::diagnostics::export_diagnostics_file(self.runtime.store(), &bundle)
                            .ok();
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
                    let copied = copy_text_to_clipboard(self.dashboard_hwnd, &md);
                    let url = crate::diagnostics::format_github_issue_url(
                        &bundle,
                        saved_name.as_deref(),
                    );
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
                            self.runtime.set_notice(format!("Saved logs to {fname}."), false, 10);
                        }
                        Err(e) => {
                            self.runtime.set_notice(format!("Could not save logs: {e}"), true, 10);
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
                    let (theme_changed, island_changed) = self.runtime.handle_command(other);
                    if is_island_off {
                        self.hotkeys.borrow_mut().clear();
                        self.runtime.set_hotkey_runtime_status(None, None);
                    }
                    if theme_changed {
                        self.sync_theme_dwm();
                    }
                    if island_changed {
                        self.sync_island_state();
                    }
                }
            }
        }
    }

    fn relaunch_as_admin(&self) {
        if self.read_only || self.smoke {
            self.runtime
                .set_notice("Restart as administrator is disabled in read-only mode.".into(), true, 8);
            return;
        }
        match ps_hw::security::relaunch_elevated() {
            Ok(()) => {
                self.runtime.shutdown_restore();
                unsafe { PostQuitMessage(0) };
            }
            Err(e) => {
                self.runtime.set_notice(e.to_string(), true, 12);
            }
        }
    }

    fn handle_tray_menu(&self) {
        self.hide_popover();
        let snap = self.runtime.snapshot("tray", None);
        let prefix = match snap.mode.as_str() {
            "live" => "Live",
            "dryRun" => "Dry run",
            _ if !self.runtime.is_elevated() => "Read-only",
            _ => "Observe only",
        };
        let status_line = format!(
            "{prefix} · {} · R{}",
            snap.workload.label, snap.rung.active_rung
        );
        let show_elevate = !self.runtime.is_elevated() && !self.read_only;
        let show_restore_stock = self.runtime.is_elevated() && !self.read_only;
        let choice = self.tray.borrow().show_context_menu(
            self.tray_hwnd,
            &status_line,
            show_elevate,
            show_restore_stock,
        );
        match choice {
            MENU_TRAY_VIEW => self.show_popover(),
            MENU_DASHBOARD => self.show_dashboard(Some("now".into())),
            MENU_RULES => self.show_dashboard(Some("rules".into())),
            MENU_SETTINGS => self.show_dashboard(Some("settings".into())),
            MENU_REFRESH => self.runtime.refresh_async(),
            MENU_RESTORE_STOCK => {
                let _ = self.runtime.handle_command(V3UiCommand::RestoreStock);
            }
            MENU_ELEVATE => self.relaunch_as_admin(),
            MENU_EXIT => {
                self.runtime.shutdown_restore();
                unsafe { PostQuitMessage(0) };
            }
            _ => {}
        }
    }

    /// Strict read-only smoke test (`--smoke`): registers tray, loads both v3.2 WebView2 surfaces
    /// off-screen, renders native dot + preview pill layered bitmaps, verifies observe-only state
    /// and zero hardware writes, cleans up, and exits with code 0.
    fn run_smoke(&self) -> i32 {
        let tray_ok = self.tray.borrow().is_registered();
        if !tray_ok {
            println!("Smoke failed: tray registration failed.");
            return 12;
        }

        let snap = self.runtime.snapshot("dashboard", None);
        let pop_ok = self.ensure_popover_webview().is_ok();
        let dash_ok = self.ensure_dashboard_webview().is_ok();
        self.push_snapshot_visible(None, true, true);

        // Verify native layered dot + preview pill render cleanly without stealing focus.
        let summary = self.cached_summary.borrow().clone();
        let dot_ok = island::render_desktop_dot_bitmap(18, 96, summary.signal, false).is_some();
        let pill_ok = island::render_preview_pill_bitmap(244, 32, 96, &summary).is_some();

        unsafe {
            let _ = SetWindowPos(
                self.popover_hwnd,
                None,
                -16000,
                -16000,
                328,
                560,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let _ = ShowWindow(self.popover_hwnd, SW_SHOWNOACTIVATE);
            let _ = ShowWindow(self.popover_hwnd, SW_HIDE);
            let _ = SetWindowPos(
                self.dashboard_hwnd,
                None,
                -16000,
                -16000,
                940,
                700,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let _ = ShowWindow(self.dashboard_hwnd, SW_SHOWNOACTIVATE);
            let _ = ShowWindow(self.dashboard_hwnd, SW_HIDE);
        }

        // Release WebViews before deleting smoke WebView2 data directory.
        *self.popover_wv.borrow_mut() = None;
        *self.dashboard_wv.borrow_mut() = None;

        let hotkey_off_ok = self.hotkeys.borrow().active_chord().is_none();
        let mode_ok = snap.mode == "observeOnly" && snap.rung.is_dry_run && snap.settings.dry_run;

        println!(
            "v3.3 smoke: tray={tray_ok}, popover_wv={pop_ok}, dashboard_wv={dash_ok}, dot_bmp={dot_ok}, pill_bmp={pill_ok}, hotkey_default_off={hotkey_off_ok}, observe_only={mode_ok}"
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
        if let Some(ref d) = self.smoke_wv_dir {
            println!("Smoke WebView2 dir (will clean): {}", d.display());
        }

        if tray_ok && pop_ok && dash_ok && dot_ok && pill_ok && hotkey_off_ok && mode_ok {
            0
        } else {
            14
        }
    }
}

fn client_wry_rect(hwnd: HWND) -> WryRect {
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    let w = (rc.right - rc.left).max(1) as u32;
    let h = (rc.bottom - rc.top).max(1) as u32;
    WryRect {
        position: LogicalPosition::new(0, 0).into(),
        size: PhysicalSize::new(w, h).into(),
    }
}

unsafe extern "system" fn tray_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_APP_STATE_UPDATED => {
            if let Some(ui) = current_ui() {
                ui.sync_tray();
                ui.sync_island_state();
                ui.push_snapshot_visible(None, false, false);
            }
            LRESULT(0)
        }
        WM_APP_IPC_CMD => {
            if let Some(ui) = current_ui() {
                ui.drain_ipc_commands();
            }
            LRESULT(0)
        }
        WM_APP_QUIT => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        WM_APP_SUMMON => {
            if let Some(ui) = current_ui() {
                if !ui.smoke {
                    ui.show_popover();
                }
            }
            LRESULT(0)
        }
        WM_HOTKEY => {
            // Strictly non-blocking hotkey path (P0.1 / §2).
            if let Some(ui) = current_ui() {
                if !ui.smoke {
                    ui.handle_hotkey(wparam.0 as i32);
                }
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_JOINT_TEARDOWN => {
            if let Some(ui) = current_ui() {
                ui.handle_joint_teardown_timer();
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_PREVIEW_EXPIRE => {
            if let Some(ui) = current_ui() {
                ui.hide_preview();
            }
            LRESULT(0)
        }
        WM_WTSSESSION_CHANGE => {
            if let Some(ui) = current_ui() {
                if wparam.0 == WTS_SESSION_LOCK {
                    ui.hide_preview();
                    ui.cancel_dot_dwell();
                    island::hide_immediate(ui.dot_hwnd);
                } else if wparam.0 == WTS_SESSION_UNLOCK {
                    let res = ui.hotkeys.borrow_mut().reverify();
                    if let Err(err) = res {
                        ui.runtime.set_hotkey_runtime_status(None, Some(err));
                    }
                    ui.sync_island_state();
                }
            }
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            let dark = read_windows_dark_mode();
            let reduced = read_reduced_motion();
            if let Some(ui) = current_ui() {
                ui.runtime.set_system_dark(dark);
                ui.runtime.set_reduced_motion(reduced);
                if reduced {
                    ui.cancel_dot_dwell();
                }
                ui.sync_theme_dwm();
                ui.sync_island_state();
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            if let Some(ui) = current_ui() {
                ui.hide_preview();
                ui.runtime.refresh_displays();
                let res = ui.hotkeys.borrow_mut().reverify();
                if let Err(err) = res {
                    ui.runtime.set_hotkey_runtime_status(None, Some(err));
                }
                if unsafe { IsWindowVisible(ui.popover_hwnd).as_bool() } {
                    ui.place_popover();
                }
                ui.sync_island_state();
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            if let Some(ui) = current_ui() {
                if !ui.smoke {
                    ui.runtime.shutdown_restore();
                }
            }
            LRESULT(0)
        }
        WM_TRAY_CALLBACK => {
            let code = (lparam.0 & 0xffff) as u32;
            if let Some(ui) = current_ui() {
                if !ui.smoke {
                    let is_v4 = ui.tray.borrow().is_v4();
                    let is_menu = if is_v4 {
                        code == 0x007b
                    } else {
                        code == 0x0205
                    };
                    let is_primary = if is_v4 {
                        code == 0x0400 || code == 0x0401
                    } else {
                        code == 0x0202
                    };
                    if is_menu {
                        ui.handle_tray_menu();
                    } else if is_primary {
                        ui.show_popover();
                    }
                }
            }
            LRESULT(0)
        }
        _ => {
            if let Some(ui) = current_ui() {
                if msg == ui.taskbar_created_msg && ui.taskbar_created_msg != 0 {
                    if let Ok(mut tray) = ui.tray.try_borrow_mut() {
                        tray.re_register();
                    }
                    return LRESULT(0);
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

unsafe extern "system" fn dot_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEMOVE => {
            if let Some(ui) = current_ui() {
                ui.handle_dot_mouse_move();
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            if let Some(ui) = current_ui() {
                ui.handle_dot_mouse_leave();
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_DOT_DWELL => {
            if let Some(ui) = current_ui() {
                ui.handle_dot_dwell_fired();
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if let Some(ui) = current_ui() {
                ui.cancel_dot_dwell();
                ui.hide_preview();
                ui.show_popover();
            }
            LRESULT(0)
        }
        WM_DPICHANGED | WM_DISPLAYCHANGE => {
            if let Some(ui) = current_ui() {
                ui.sync_island_state();
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn preview_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

unsafe extern "system" fn popover_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ACTIVATE => {
            let state = (wparam.0 & 0xffff) as u32;
            if state == WA_INACTIVE {
                if let Some(ui) = current_ui() {
                    if !ui.ignore_popover_blur.get() {
                        ui.hide_popover();
                    }
                }
            }
            LRESULT(0)
        }
        WM_SIZE => {
            if let Some(ui) = current_ui() {
                if let Ok(guard) = ui.popover_wv.try_borrow() {
                    if let Some(ref wv) = *guard {
                        let _ = wv.set_bounds(client_wry_rect(hwnd));
                    }
                }
            }
            LRESULT(0)
        }
        WM_DPICHANGED | WM_DISPLAYCHANGE => {
            if let Some(ui) = current_ui() {
                if unsafe { IsWindowVisible(hwnd).as_bool() } {
                    ui.place_popover();
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            if let Some(ui) = current_ui() {
                ui.hide_popover();
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn dashboard_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            let cs = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_NCCALCSIZE => {
            if wparam.0 != 0 {
                let params = unsafe { &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS) };
                let scale = window_dpi_scale(hwnd);
                let border = (7.0 * scale).round() as i32;
                if unsafe { IsZoomed(hwnd).as_bool() } {
                    params.rgrc[0].top += border;
                    params.rgrc[0].left += border;
                    params.rgrc[0].right -= border;
                    params.rgrc[0].bottom -= border;
                } else {
                    params.rgrc[0].left += border;
                    params.rgrc[0].right -= border;
                    params.rgrc[0].bottom -= border;
                }
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_GETMINMAXINFO => {
            let mmi = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
            let work = monitor_work_area_for_window(hwnd);
            let work_w = (work.right - work.left).max(200);
            let work_h = (work.bottom - work.top).max(200);
            let scale = window_dpi_scale(hwnd);
            // Responsive portrait minimum: never force 380 DIP into a smaller work area!
            mmi.ptMinTrackSize.x = ((340.0 * scale).round() as i32).min(work_w);
            mmi.ptMinTrackSize.y = ((420.0 * scale).round() as i32).min(work_h);
            LRESULT(0)
        }
        WM_SIZE => {
            if let Some(ui) = current_ui() {
                if let Ok(guard) = ui.dashboard_wv.try_borrow() {
                    if let Some(ref wv) = *guard {
                        let _ = wv.set_bounds(client_wry_rect(hwnd));
                    }
                }
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let suggested = unsafe { &*(lparam.0 as *const RECT) };
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    suggested.left,
                    suggested.top,
                    suggested.right - suggested.left,
                    suggested.bottom - suggested.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            if let Some(ui) = current_ui() {
                if let Ok(guard) = ui.dashboard_wv.try_borrow() {
                    if let Some(ref wv) = *guard {
                        let _ = wv.set_bounds(client_wry_rect(hwnd));
                    }
                }
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            let work = monitor_work_area_for_window(hwnd);
            let work_w = (work.right - work.left).max(200);
            let work_h = (work.bottom - work.top).max(200);
            let mut cur = RECT::default();
            unsafe {
                let _ = GetClientRect(hwnd, &mut cur);
                let w = (cur.right - cur.left).min(work_w).max(work_w.min(300));
                let h = (cur.bottom - cur.top).min(work_h).max(work_h.min(360));
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    work.left,
                    work.top,
                    w,
                    h,
                    SWP_NOZORDER | SWP_NOMOVE | SWP_NOACTIVATE,
                );
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            if let Some(ui) = current_ui() {
                ui.hide_dashboard();
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
