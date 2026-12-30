//! Dedicated Win32 shell thread for Downshift v3.4.
//!
//! Owns the hidden tray host HWND, `TrayIcon`, `HotkeyManager<Win32HotkeyRegistrar>`,
//! `WTSRegisterSessionNotification`, Desktop Dot HWND, and Preview Pill HWND (`island.rs`)
//! on its own dedicated `GetMessageW` loop.
//!
//! Guarantees:
//! - Strictly zero-blocking `WM_HOTKEY` and desktop dot hover dwell (never waits on Slint or GPU).
//! - Clean thread shutdown via `PostMessageW(WM_SHELL_QUIT)` + `JoinHandle::join()`.

use crate::hotkey::{HotkeyManager, Win32HotkeyRegistrar};
use crate::island::{self, CachedBitmap, PreviewTarget, WorkArea, DWELL_MS, PREVIEW_AUTO_HIDE_MS};
use crate::runtime::AppRuntime;
use crate::tray::{
    TrayIcon, MENU_DASHBOARD, MENU_ELEVATE, MENU_EXIT, MENU_REFRESH, MENU_RESTORE_STOCK,
    MENU_RULES, MENU_SETTINGS, MENU_TRAY_VIEW, TRAY_WINDOW_TITLE, WM_APP_SUMMON, WM_TRAY_CALLBACK,
};
use ps_core::{IslandBehavior, IslandPlacement, IslandSummary};
use std::cell::{Cell, RefCell};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD,
    REG_VALUE_TYPE,
};
use windows::Win32::System::RemoteDesktop::{
    WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    KillTimer, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetTimer,
    SystemParametersInfoW, TranslateMessage, MSG, SPI_GETCLIENTAREAANIMATION,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_HOTKEY,
    WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_SETTINGCHANGE, WM_TIMER, WM_WTSSESSION_CHANGE, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
};

const WM_SHELL_SYNC: u32 = 0x8000 + 360;
const WM_SHELL_CMD: u32 = 0x8000 + 361;
const WM_SHELL_HIDE_PREVIEW: u32 = 0x8000 + 362;
const WM_SHELL_QUIT: u32 = 0x8000 + 363;

const TIMER_PREVIEW_EXPIRE: usize = 702;
const TIMER_DOT_DWELL: usize = 703;
const WM_MOUSELEAVE: u32 = 0x02A3;

const WTS_SESSION_LOCK: usize = 0x7;
const WTS_SESSION_UNLOCK: usize = 0x8;

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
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

pub fn read_reduced_transparency() -> bool {
    let subkey = to_wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let val_name = to_wide("EnableTransparency");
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
            return false;
        }
        let mut ty = REG_VALUE_TYPE::default();
        let mut val = 1u32;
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
        ok && ty == REG_DWORD && val == 0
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

#[derive(Debug, Clone)]
pub enum ShellEvent {
    ToggleTray(POINT),
    OpenDashboard(Option<String>),
    Refresh,
    RestoreStock,
    RelaunchElevated,
    Exit,
    SystemThemeChanged {
        dark: bool,
        reduced_motion: bool,
        reduced_transparency: bool,
    },
    DisplayChanged,
}

#[derive(Debug, Clone)]
enum ShellCommand {
    ApplyHotkey {
        enabled: bool,
        modifiers: u32,
        vk: u32,
    },
    ClearHotkey,
}

#[derive(Clone)]
pub struct Win32HostHandle {
    tray_hwnd_raw: isize,
    cmd_tx: Sender<ShellCommand>,
    join: Arc<Mutex<Option<JoinHandle<()>>>>,
    tray_registered: bool,
    hotkey_active: Arc<Mutex<bool>>,
}

impl Win32HostHandle {
    pub fn tray_registered(&self) -> bool {
        self.tray_registered
    }

    pub fn hotkey_is_active(&self) -> bool {
        self.hotkey_active.lock().map(|g| *g).unwrap_or(false)
    }

    pub fn sync_tray_and_island(&self) {
        if self.tray_hwnd_raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.tray_hwnd_raw as *mut _)),
                    WM_SHELL_SYNC,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    pub fn apply_hotkey(&self, enabled: bool, modifiers: u32, vk: u32) {
        let _ = self.cmd_tx.send(ShellCommand::ApplyHotkey {
            enabled,
            modifiers,
            vk,
        });
        if self.tray_hwnd_raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.tray_hwnd_raw as *mut _)),
                    WM_SHELL_CMD,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    pub fn clear_hotkey(&self) {
        let _ = self.cmd_tx.send(ShellCommand::ClearHotkey);
        if self.tray_hwnd_raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.tray_hwnd_raw as *mut _)),
                    WM_SHELL_CMD,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    pub fn hide_preview(&self) {
        if self.tray_hwnd_raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.tray_hwnd_raw as *mut _)),
                    WM_SHELL_HIDE_PREVIEW,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    pub fn shutdown(&self) {
        if self.tray_hwnd_raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.tray_hwnd_raw as *mut _)),
                    WM_SHELL_QUIT,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
        if let Ok(mut guard) = self.join.lock() {
            if let Some(handle) = guard.take() {
                let _ = handle.join();
            }
        }
    }
}

struct ShellState {
    runtime: Arc<AppRuntime>,
    on_event: Arc<dyn Fn(ShellEvent) + Send + Sync>,
    cmd_rx: RefCell<Receiver<ShellCommand>>,
    tray_hwnd: HWND,
    dot_hwnd: HWND,
    preview_hwnd: HWND,
    taskbar_created_msg: u32,
    tray: RefCell<TrayIcon>,
    hotkeys: RefCell<HotkeyManager<Win32HotkeyRegistrar>>,
    hotkey_active_flag: Arc<Mutex<bool>>,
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
    read_only: bool,
    smoke: bool,
}

thread_local! {
    static SHELL_STATE: RefCell<Option<Arc<ShellState>>> = const { RefCell::new(None) };
}

fn current_shell() -> Option<Arc<ShellState>> {
    SHELL_STATE.with(|c| c.borrow().clone())
}

pub fn spawn(
    runtime: Arc<AppRuntime>,
    read_only: bool,
    smoke: bool,
    on_event: Arc<dyn Fn(ShellEvent) + Send + Sync>,
) -> Result<Win32HostHandle, String> {
    let (cmd_tx, cmd_rx) = mpsc::channel::<ShellCommand>();
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(isize, bool), String>>(1);
    let hotkey_active_flag = Arc::new(Mutex::new(false));
    let hk_flag_thread = hotkey_active_flag.clone();

    let join = std::thread::Builder::new()
        .name("downshift-win32-shell".into())
        .spawn(move || {
            let tray_class = to_wide("DownshiftV34.TrayHost");
            let dot_class = to_wide("DownshiftV34.DesktopDot");
            let preview_class = to_wide("DownshiftV34.GamePreview");
            let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };

            unsafe {
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(tray_wndproc),
                    hInstance: hinst.into(),
                    lpszClassName: PCWSTR(tray_class.as_ptr()),
                    ..Default::default()
                });
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(dot_wndproc),
                    hInstance: hinst.into(),
                    lpszClassName: PCWSTR(dot_class.as_ptr()),
                    ..Default::default()
                });
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(preview_wndproc),
                    hInstance: hinst.into(),
                    lpszClassName: PCWSTR(preview_class.as_ptr()),
                    ..Default::default()
                });
            }

            let tray_title = to_wide(if smoke {
                "Downshift.Tests"
            } else {
                TRAY_WINDOW_TITLE
            });
            let dot_title = to_wide("Downshift Indicator");
            let preview_title = to_wide("Downshift Preview");

            let tray_hwnd = match unsafe {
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
            } {
                Ok(h) => h,
                Err(e) => {
                    let _ = ready_tx.send(Err(format!("CreateWindowExW tray host failed: {e}")));
                    return;
                }
            };

            let dot_hwnd = match unsafe {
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
            } {
                Ok(h) => h,
                Err(e) => {
                    unsafe {
                        let _ = DestroyWindow(tray_hwnd);
                    }
                    let _ = ready_tx.send(Err(format!("CreateWindowExW dot failed: {e}")));
                    return;
                }
            };

            let preview_hwnd = match unsafe {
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
            } {
                Ok(h) => h,
                Err(e) => {
                    unsafe {
                        let _ = DestroyWindow(dot_hwnd);
                        let _ = DestroyWindow(tray_hwnd);
                    }
                    let _ = ready_tx.send(Err(format!("CreateWindowExW preview failed: {e}")));
                    return;
                }
            };

            let tray = TrayIcon::new(tray_hwnd, smoke);
            let tray_ok = tray.is_registered();
            let hotkeys = HotkeyManager::new(Win32HotkeyRegistrar::new(tray_hwnd));
            let taskbar_created_msg =
                unsafe { RegisterWindowMessageW(PCWSTR(to_wide("TaskbarCreated").as_ptr())) };

            unsafe {
                let _ = WTSRegisterSessionNotification(tray_hwnd, NOTIFY_FOR_THIS_SESSION);
            }

            let (init_summary, init_seq, ..) = runtime.island_context();
            let state = Arc::new(ShellState {
                runtime,
                on_event,
                cmd_rx: RefCell::new(cmd_rx),
                tray_hwnd,
                dot_hwnd,
                preview_hwnd,
                taskbar_created_msg,
                tray: RefCell::new(tray),
                hotkeys: RefCell::new(hotkeys),
                hotkey_active_flag: hk_flag_thread,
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
                read_only,
                smoke,
            });

            SHELL_STATE.with(|c| *c.borrow_mut() = Some(state.clone()));

            if !smoke {
                state.apply_saved_hotkey_on_startup();
                state.sync_tray();
                state.sync_island_state();
            }

            let _ = ready_tx.send(Ok((tray_hwnd.0 as isize, tray_ok)));

            let mut msg = MSG::default();
            unsafe {
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                let _ = KillTimer(Some(tray_hwnd), TIMER_PREVIEW_EXPIRE);
                let _ = KillTimer(Some(dot_hwnd), TIMER_DOT_DWELL);
            }

            state.hotkeys.borrow_mut().clear();
            if let Ok(mut f) = state.hotkey_active_flag.lock() {
                *f = false;
            }
            island::hide_immediate(preview_hwnd);
            island::hide_immediate(dot_hwnd);
            SHELL_STATE.with(|c| *c.borrow_mut() = None);
            drop(state);

            unsafe {
                let _ = WTSUnRegisterSessionNotification(tray_hwnd);
                let _ = DestroyWindow(preview_hwnd);
                let _ = DestroyWindow(dot_hwnd);
                let _ = DestroyWindow(tray_hwnd);
            }
        })
        .map_err(|e| format!("Failed to spawn Win32 shell thread: {e}"))?;

    let (tray_hwnd_raw, tray_registered) = ready_rx
        .recv()
        .map_err(|_| "Win32 shell thread exited before ready".to_string())??;

    Ok(Win32HostHandle {
        tray_hwnd_raw,
        cmd_tx,
        join: Arc::new(Mutex::new(Some(join))),
        tray_registered,
        hotkey_active: hotkey_active_flag,
    })
}

impl ShellState {
    fn emit(&self, ev: ShellEvent) {
        (self.on_event)(ev);
    }

    fn set_hk_flag(&self, active: bool) {
        if let Ok(mut g) = self.hotkey_active_flag.lock() {
            *g = active;
        }
    }

    fn apply_saved_hotkey_on_startup(&self) {
        let cfg = self.runtime.config_copy();
        if cfg.island_behavior == IslandBehavior::Off || !cfg.fullscreen_hotkey_enabled {
            self.hotkeys.borrow_mut().clear();
            self.set_hk_flag(false);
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
                self.set_hk_flag(true);
                self.runtime
                    .set_hotkey_runtime_status(Some(chord.format_label()), None);
            }
            Ok(None) => {
                self.set_hk_flag(false);
                self.runtime.set_hotkey_runtime_status(None, None);
            }
            Err(err) => {
                self.set_hk_flag(self.hotkeys.borrow().active_chord().is_some());
                self.runtime.set_hotkey_runtime_status(None, Some(err));
            }
        }
    }

    fn drain_commands(&self) {
        let Ok(rx) = self.cmd_rx.try_borrow() else {
            return;
        };
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                ShellCommand::ApplyHotkey {
                    enabled,
                    modifiers,
                    vk,
                } => {
                    let res = self.hotkeys.borrow_mut().apply_binding(enabled, modifiers, vk);
                    match res {
                        Ok(Some(chord)) => {
                            self.set_hk_flag(true);
                            self.runtime.persist_hotkey_config(
                                true,
                                chord.modifiers,
                                chord.vk,
                                chord.format_label(),
                            );
                        }
                        Ok(None) => {
                            self.set_hk_flag(false);
                            let cfg = self.runtime.config_copy();
                            self.runtime.persist_hotkey_config(
                                false,
                                cfg.fullscreen_hotkey_modifiers,
                                cfg.fullscreen_hotkey_vk,
                                cfg.fullscreen_hotkey_chord,
                            );
                        }
                        Err(err) => {
                            let active_lbl = self
                                .hotkeys
                                .borrow()
                                .active_chord()
                                .map(|c| c.format_label());
                            self.set_hk_flag(active_lbl.is_some());
                            self.runtime.set_hotkey_runtime_status(active_lbl, Some(err));
                        }
                    }
                }
                ShellCommand::ClearHotkey => {
                    self.hotkeys.borrow_mut().clear();
                    self.set_hk_flag(false);
                    self.hide_preview();
                    self.runtime.persist_hotkey_clear();
                }
            }
        }
    }

    fn sync_tray(&self) {
        let (color, tip) = self.runtime.tray_summary();
        if let Ok(mut tray) = self.tray.try_borrow_mut() {
            tray.update(color, &tip);
        }
    }

    fn sync_island_state(&self) {
        let (summary, seq, behavior, placement, living_presence, is_fullscreen, _bq, _fg_disp, displays) =
            self.runtime.island_context();

        *self.cached_summary.borrow_mut() = Arc::clone(&summary);
        self.cached_summary_seq.set(seq);

        if is_fullscreen || behavior == IslandBehavior::Off {
            self.cancel_dot_dwell();
            island::hide_immediate(self.dot_hwnd);
            if behavior == IslandBehavior::Off {
                self.hide_preview();
            }
            return;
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

    fn handle_hotkey(&self, hotkey_id: i32) {
        if !self.hotkeys.borrow().is_current_id(hotkey_id) {
            return;
        }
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
        } else if behavior == IslandBehavior::Hover
            && !island::within_dwell_travel(self.dot_dwell_start_pt.get(), pt, self.dot_dpi.get())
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

    fn handle_tray_menu(&self) {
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
            MENU_TRAY_VIEW => {
                let pt = self.tray.borrow().anchor_point();
                self.emit(ShellEvent::ToggleTray(pt));
            }
            MENU_DASHBOARD => self.emit(ShellEvent::OpenDashboard(Some("now".into()))),
            MENU_RULES => self.emit(ShellEvent::OpenDashboard(Some("rules".into()))),
            MENU_SETTINGS => self.emit(ShellEvent::OpenDashboard(Some("settings".into()))),
            MENU_REFRESH => self.emit(ShellEvent::Refresh),
            MENU_RESTORE_STOCK => self.emit(ShellEvent::RestoreStock),
            MENU_ELEVATE => self.emit(ShellEvent::RelaunchElevated),
            MENU_EXIT => self.emit(ShellEvent::Exit),
            _ => {}
        }
    }
}

unsafe extern "system" fn tray_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_SHELL_SYNC => {
            if let Some(sh) = current_shell() {
                sh.sync_tray();
                sh.sync_island_state();
            }
            LRESULT(0)
        }
        WM_SHELL_CMD => {
            if let Some(sh) = current_shell() {
                sh.drain_commands();
            }
            LRESULT(0)
        }
        WM_SHELL_HIDE_PREVIEW => {
            if let Some(sh) = current_shell() {
                sh.hide_preview();
            }
            LRESULT(0)
        }
        WM_SHELL_QUIT => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        WM_APP_SUMMON => {
            if let Some(sh) = current_shell() {
                if !sh.smoke {
                    let pt = sh.tray.borrow().anchor_point();
                    sh.emit(ShellEvent::ToggleTray(pt));
                }
            }
            LRESULT(0)
        }
        WM_HOTKEY => {
            if let Some(sh) = current_shell() {
                if !sh.smoke {
                    sh.handle_hotkey(wparam.0 as i32);
                }
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_PREVIEW_EXPIRE => {
            if let Some(sh) = current_shell() {
                sh.hide_preview();
            }
            LRESULT(0)
        }
        WM_WTSSESSION_CHANGE => {
            if let Some(sh) = current_shell() {
                if wparam.0 == WTS_SESSION_LOCK {
                    sh.hide_preview();
                    sh.cancel_dot_dwell();
                    island::hide_immediate(sh.dot_hwnd);
                } else if wparam.0 == WTS_SESSION_UNLOCK {
                    let res = sh.hotkeys.borrow_mut().reverify();
                    if let Err(err) = res {
                        sh.runtime.set_hotkey_runtime_status(None, Some(err));
                    }
                    sh.sync_island_state();
                }
            }
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            let dark = read_windows_dark_mode();
            let reduced = read_reduced_motion();
            let reduced_transparency = read_reduced_transparency();
            if let Some(sh) = current_shell() {
                if reduced {
                    sh.cancel_dot_dwell();
                }
                sh.emit(ShellEvent::SystemThemeChanged {
                    dark,
                    reduced_motion: reduced,
                    reduced_transparency,
                });
                sh.sync_island_state();
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            if let Some(sh) = current_shell() {
                sh.hide_preview();
                sh.runtime.refresh_displays();
                let res = sh.hotkeys.borrow_mut().reverify();
                if let Err(err) = res {
                    sh.runtime.set_hotkey_runtime_status(None, Some(err));
                }
                sh.sync_island_state();
                sh.emit(ShellEvent::DisplayChanged);
            }
            LRESULT(0)
        }
        WM_DESTROY => LRESULT(0),
        WM_TRAY_CALLBACK => {
            let code = (lparam.0 & 0xffff) as u32;
            if let Some(sh) = current_shell() {
                if !sh.smoke {
                    let is_v4 = sh.tray.borrow().is_v4();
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
                        sh.handle_tray_menu();
                    } else if is_primary {
                        let pt = sh.tray.borrow().anchor_point();
                        sh.emit(ShellEvent::ToggleTray(pt));
                    }
                }
            }
            LRESULT(0)
        }
        _ => {
            if let Some(sh) = current_shell() {
                if msg == sh.taskbar_created_msg && sh.taskbar_created_msg != 0 {
                    if let Ok(mut tray) = sh.tray.try_borrow_mut() {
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
            if let Some(sh) = current_shell() {
                sh.handle_dot_mouse_move();
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            if let Some(sh) = current_shell() {
                sh.handle_dot_mouse_leave();
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_DOT_DWELL => {
            if let Some(sh) = current_shell() {
                sh.handle_dot_dwell_fired();
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if let Some(sh) = current_shell() {
                sh.cancel_dot_dwell();
                sh.hide_preview();
                let pt = sh.tray.borrow().anchor_point();
                sh.emit(ShellEvent::ToggleTray(pt));
            }
            LRESULT(0)
        }
        WM_DPICHANGED | WM_DISPLAYCHANGE => {
            if let Some(sh) = current_shell() {
                sh.sync_island_state();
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
