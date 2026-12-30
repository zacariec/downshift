use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconGetRect, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP,
    NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NOTIFYICONDATAW, NOTIFYICONIDENTIFIER,
    NOTIFYICON_VERSION_4,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, DestroyIcon, DestroyMenu, FindWindowW,
    GetCursorPos, PostMessageW, SetForegroundWindow, TrackPopupMenuEx, HICON, ICONINFO, MF_GRAYED,
    MF_SEPARATOR, MF_STRING, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON,
};

pub const WM_TRAY_CALLBACK: u32 = 0x8000 + 329;
pub const WM_APP_SUMMON: u32 = 0x8000 + 330;
pub const TRAY_WINDOW_TITLE: &str = "Downshift.Notification.084a55cd";

pub const MENU_STATUS_HEADER: u32 = 1000;
pub const MENU_TRAY_VIEW: u32 = 1009;
pub const MENU_DASHBOARD: u32 = 1010;
pub const MENU_REFRESH: u32 = 1011;
pub const MENU_RULES: u32 = 1012;
pub const MENU_SETTINGS: u32 = 1013;
pub const MENU_ELEVATE: u32 = 1020;
pub const MENU_RESTORE_STOCK: u32 = 1021;
pub const MENU_EXIT: u32 = 1099;

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

/// Encode `s` into a fixed-size UTF-16 buffer, reserving the final slot for a null terminator
/// and avoiding splitting UTF-16 surrogate pairs.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn encode_utf16_truncated(s: &str, dst: &mut [u16]) {
    dst.fill(0);
    if dst.is_empty() {
        return;
    }
    let max_units = dst.len() - 1;
    let mut pos = 0;
    for ch in s.chars() {
        let len = ch.len_utf16();
        if pos + len > max_units {
            break;
        }
        let mut tmp = [0u16; 2];
        let encoded = ch.encode_utf16(&mut tmp);
        dst[pos..pos + len].copy_from_slice(encoded);
        pos += len;
    }
}

pub fn summon_existing_instance() -> bool {
    let title = to_wide(TRAY_WINDOW_TITLE);
    unsafe {
        if let Ok(hwnd) = FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr())) {
            if !hwnd.is_invalid() {
                return PostMessageW(Some(hwnd), WM_APP_SUMMON, WPARAM(0), LPARAM(0)).is_ok();
            }
        }
        false
    }
}

/// Render a crisp 48x48 anti-aliased 32-bit BGRA slider badge HICON tinted by Arke signal color.
fn render_tray_icon(hex: &str) -> HICON {
    let parsed = u32::from_str_radix(hex.trim_start_matches('#'), 16).unwrap_or(0xA6BFD2);
    let tr = ((parsed >> 16) & 0xFF) as f32;
    let tg = ((parsed >> 8) & 0xFF) as f32;
    let tb = (parsed & 0xFF) as f32;

    const SIZE: i32 = 48;
    let mut pixels = vec![0u32; (SIZE * SIZE) as usize];

    let s = SIZE as f32;
    let cx = s * 0.5;
    let cy = s * 0.5;
    let rad = s * 0.47;

    let dist_segment = |px: f32, py: f32, x1: f32, y1: f32, x2: f32, y2: f32| -> f32 {
        let dx = x2 - x1;
        let dy = y2 - y1;
        let t = (((px - x1) * dx + (py - y1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
        let nx = x1 + t * dx;
        let ny = y1 + t * dy;
        ((px - nx).powi(2) + (py - ny).powi(2)).sqrt()
    };

    let scale = s / 16.0;
    for y in 0..SIZE {
        for x in 0..SIZE {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let d_circle = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt();
            let alpha_bg = (rad - d_circle + 0.7).clamp(0.0, 1.0);
            if alpha_bg <= 0.0 {
                continue;
            }

            let d_line1 = dist_segment(px, py, 4.25 * scale, 5.1 * scale, 11.75 * scale, 5.1 * scale)
                - 0.72 * scale;
            let d_line2 =
                dist_segment(px, py, 3.6 * scale, 8.0 * scale, 12.4 * scale, 8.0 * scale)
                    - 0.72 * scale;
            let d_line3 = dist_segment(
                px,
                py,
                4.25 * scale,
                10.9 * scale,
                11.75 * scale,
                10.9 * scale,
            ) - 0.72 * scale;

            let d_k1 = ((px - 6.65 * scale).powi(2) + (py - 5.1 * scale).powi(2)).sqrt()
                - 1.45 * scale;
            let d_k2 = ((px - 10.3 * scale).powi(2) + (py - 8.0 * scale).powi(2)).sqrt()
                - 1.45 * scale;
            let d_k3 = ((px - 6.3 * scale).powi(2) + (py - 10.9 * scale).powi(2)).sqrt()
                - 1.45 * scale;

            let d_ink = d_line1
                .min(d_line2)
                .min(d_line3)
                .min(d_k1)
                .min(d_k2)
                .min(d_k3);
            let ink_mix = (0.7 - d_ink).clamp(0.0, 1.0);

            let r = tr * (1.0 - ink_mix) + 34.0 * ink_mix;
            let g = tg * (1.0 - ink_mix) + 34.0 * ink_mix;
            let b = tb * (1.0 - ink_mix) + 35.0 * ink_mix;
            let a = (alpha_bg * 255.0).round() as u32;
            let pr = ((r * alpha_bg).round() as u32).min(255);
            let pg = ((g * alpha_bg).round() as u32).min(255);
            let pb = ((b * alpha_bg).round() as u32).min(255);
            pixels[(y * SIZE + x) as usize] = (a << 24) | (pr << 16) | (pg << 8) | pb;
        }
    }

    unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: SIZE,
                biHeight: -SIZE, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let color_bmp: HBITMAP =
            CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                .unwrap_or_default();
        if !bits.is_null() {
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u32, pixels.len());
        }
        let mask_bmp = CreateBitmap(SIZE, SIZE, 1, 1, None);
        let ii = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon = CreateIconIndirect(&ii).unwrap_or_default();
        let _ = DeleteObject(color_bmp.into());
        let _ = DeleteObject(mask_bmp.into());
        icon
    }
}

pub struct TrayIcon {
    data: NOTIFYICONDATAW,
    registered: bool,
    v4: bool,
    last_color: String,
    last_tip: String,
}

impl TrayIcon {
    pub fn new(hwnd: HWND, diagnostic: bool) -> Self {
        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
            uCallbackMessage: WM_TRAY_CALLBACK,
            ..Default::default()
        };
        data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        let mut tray = Self {
            data,
            registered: false,
            v4: false,
            last_color: String::new(),
            last_tip: String::new(),
        };
        tray.update(
            "A6BFD2",
            if diagnostic {
                "Downshift v3.6.1 · Read-only smoke test"
            } else {
                "Downshift v3.6.1 · Observe only"
            },
        );
        tray
    }

    pub fn is_registered(&self) -> bool {
        self.registered
    }

    pub fn is_v4(&self) -> bool {
        self.v4
    }

    pub fn re_register(&mut self) {
        self.registered = false;
        self.register();
    }

    fn register(&mut self) {
        unsafe {
            self.registered = Shell_NotifyIconW(NIM_ADD, &self.data).as_bool();
            if self.registered {
                self.data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                self.v4 = Shell_NotifyIconW(NIM_SETVERSION, &self.data).as_bool();
            }
        }
    }

    pub fn update(&mut self, color_hex: &str, tip: &str) {
        let short_tip: String = tip.chars().take(127).collect();
        if self.registered && self.last_color == color_hex && self.last_tip == short_tip {
            return;
        }
        self.last_tip = short_tip.clone();
        encode_utf16_truncated(&short_tip, &mut self.data.szTip);
        if self.last_color != color_hex {
            let old = self.data.hIcon;
            self.data.hIcon = render_tray_icon(color_hex);
            if !old.is_invalid() {
                unsafe {
                    let _ = DestroyIcon(old);
                }
            }
            self.last_color = color_hex.to_string();
        }
        if !self.registered {
            self.register();
        } else {
            let ok = unsafe { Shell_NotifyIconW(NIM_MODIFY, &self.data).as_bool() };
            if !ok {
                self.register();
            }
        }
    }

    pub fn anchor_point(&self) -> POINT {
        let key = NOTIFYICONIDENTIFIER {
            cbSize: std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32,
            hWnd: self.data.hWnd,
            uID: self.data.uID,
            ..Default::default()
        };
        if let Ok(rect) = unsafe { Shell_NotifyIconGetRect(&key) } {
            if rect.right > rect.left {
                return POINT {
                    x: (rect.left + rect.right) / 2,
                    y: (rect.top + rect.bottom) / 2,
                };
            }
        }
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        pt
    }

    /// v3.4 tray menu (keyboard-accessible alternative to Island hover).
    /// Exposes one-click elevation relaunch when unelevated, and stock restore when elevated.
    pub fn show_context_menu(
        &self,
        hwnd: HWND,
        status_line: &str,
        show_elevate: bool,
        show_restore_stock: bool,
    ) -> u32 {
        unsafe {
            let Ok(menu) = CreatePopupMenu() else {
                return 0;
            };

            let header = to_wide(status_line);
            let _ = AppendMenuW(
                menu,
                MF_STRING | MF_GRAYED,
                MENU_STATUS_HEADER as usize,
                PCWSTR(header.as_ptr()),
            );
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

            let tray_view = to_wide("Open Tray View");
            let _ = AppendMenuW(menu, MF_STRING, MENU_TRAY_VIEW as usize, PCWSTR(tray_view.as_ptr()));
            let dash = to_wide("Open Dashboard…");
            let _ = AppendMenuW(menu, MF_STRING, MENU_DASHBOARD as usize, PCWSTR(dash.as_ptr()));
            let rules = to_wide("Rules");
            let _ = AppendMenuW(menu, MF_STRING, MENU_RULES as usize, PCWSTR(rules.as_ptr()));
            let settings = to_wide("Settings");
            let _ = AppendMenuW(menu, MF_STRING, MENU_SETTINGS as usize, PCWSTR(settings.as_ptr()));
            let refr = to_wide("Refresh Status");
            let _ = AppendMenuW(menu, MF_STRING, MENU_REFRESH as usize, PCWSTR(refr.as_ptr()));

            if show_restore_stock || show_elevate {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            }
            if show_restore_stock {
                let restore = to_wide("Restore stock GPU");
                let _ = AppendMenuW(
                    menu,
                    MF_STRING,
                    MENU_RESTORE_STOCK as usize,
                    PCWSTR(restore.as_ptr()),
                );
            }
            if show_elevate {
                let elev = to_wide("Restart as administrator");
                let _ = AppendMenuW(menu, MF_STRING, MENU_ELEVATE as usize, PCWSTR(elev.as_ptr()));
            }

            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let exit = to_wide("Exit Downshift");
            let _ = AppendMenuW(menu, MF_STRING, MENU_EXIT as usize, PCWSTR(exit.as_ptr()));

            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = SetForegroundWindow(hwnd);
            let chosen = TrackPopupMenuEx(
                menu,
                (TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_BOTTOMALIGN)
                    .0,
                pt.x,
                pt.y,
                hwnd,
                None,
            );
            let _ = DestroyMenu(menu);
            if chosen.as_bool() {
                chosen.0 as u32
            } else {
                0
            }
        }
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        unsafe {
            if self.registered {
                let _ = Shell_NotifyIconW(NIM_DELETE, &self.data);
                self.registered = false;
            }
            if !self.data.hIcon.is_invalid() {
                let _ = DestroyIcon(self.data.hIcon);
                self.data.hIcon = HICON::default();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::encode_utf16_truncated;

    fn decode_null_terminated(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16(&buf[..end]).expect("valid UTF-16 without split surrogates")
    }

    #[test]
    fn utf16_truncation_respects_win32_limits_and_surrogate_pairs() {
        let mut title = [0u16; 64];
        let long_title = "T".repeat(100);
        encode_utf16_truncated(&long_title, &mut title);
        assert_eq!(title[63], 0);
        assert_eq!(decode_null_terminated(&title).len(), 63);

        let mut body = [0u16; 256];
        let long_body = "B".repeat(400);
        encode_utf16_truncated(&long_body, &mut body);
        assert_eq!(body[255], 0);
        assert_eq!(decode_null_terminated(&body).len(), 255);

        let mut edge = [0u16; 64];
        let with_emoji = format!("{}🔥", "A".repeat(62));
        encode_utf16_truncated(&with_emoji, &mut edge);
        assert_eq!(edge[62], 0);
        assert_eq!(edge[63], 0);
        assert_eq!(decode_null_terminated(&edge), "A".repeat(62));
    }
}
