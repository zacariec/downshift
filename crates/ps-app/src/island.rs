//! Native static layered fullscreen preview pill & shaped contact-only desktop dot.
//!
//! Architecture & safety guarantees (PREBUILD-SCRUTINY-V3.md §2, §5, P0.1):
//! - **Fullscreen Preview Pill (`244 × 32 DIP`):**
//!   `WS_POPUP` with `WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT`.
//!   Pre-rendered off the hotkey input path into a 32-bit premultiplied BGRA DIBSection.
//!   Shown via `UpdateLayeredWindow` + `SetWindowPos(HWND_TOPMOST, ..., SWP_NOACTIVATE | SWP_SHOWWINDOW)`.
//!   Toggle off on second chord press OR auto-expire after `2,800 ms` via generation-bound timer.
//!   Never steals focus, never unclips cursor, never instantiates WebView2.
//! - **Desktop Dot (`18 DIP` circle, `5 DIP` semantic core):**
//!   Shaped via `SetWindowRgn(CreateEllipticRgn(...))` so hit-testing matches the real dot only.
//!   Contact-only living presence (`WM_MOUSEMOVE` / `WM_MOUSELEAVE` via `TrackMouseEvent(TME_LEAVE)`).
//!   `200 ms` dwell with `<= 3 DIP` travel; zero outer proximity hooks, zero polling, zero frame
//!   timers at rest. Immediate `SW_HIDE` on fullscreen detection (no fade over games).

use ps_core::{
    DisplayInfo, GovernorPhase, IslandBehavior, IslandPlacement, IslandSummary, WorkloadSignal,
};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT, SIZE};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateEllipticRgn, CreateFontW, DeleteDC, DeleteObject,
    DrawTextW, GetDC, ReleaseDC, SelectObject, SetBkColor, SetBkMode, SetTextColor, SetWindowRgn,
    AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    BLENDFUNCTION, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_LEFT,
    DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, FF_DONTCARE, FW_MEDIUM, FW_SEMIBOLD, HBITMAP, HDC,
    OUT_DEFAULT_PRECIS, TRANSPARENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowLongPtrW, SetWindowLongPtrW, SetWindowPos, ShowWindow, UpdateLayeredWindow,
    GWL_EXSTYLE, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE,
    SW_SHOWNOACTIVATE, ULW_ALPHA, WS_EX_TRANSPARENT,
};

pub const DOT_SIZE_DIP: f64 = 18.0;
pub const DOT_CORE_DIP: f64 = 5.0;
pub const DOT_BOTTOM_RIGHT_INSET_DIP: f64 = 32.0;
pub const DOT_TOP_CENTER_INSET_DIP: f64 = 48.0;

pub const PREVIEW_W_DIP: f64 = 244.0;
pub const PREVIEW_H_DIP: f64 = 32.0;
pub const PREVIEW_CORE_DIP: f64 = 6.0;
pub const PREVIEW_AUTO_HIDE_MS: u32 = 2_800;

pub const GEAR_SHIFT_TOAST_MS: u32 = 2_400;
pub const UPDATE_TOAST_MS: u32 = 8_000;

pub const DWELL_MS: u32 = 100;
pub const DWELL_MAX_TRAVEL_DIP: f64 = 3.0;
pub const ISLAND_ANIM_DURATION_MS: f32 = 180.0;
pub const ISLAND_ANIM_FRAME_MS: u32 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    GearShift,
    UpdateReminder,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastPayload {
    pub kind: ToastKind,
    pub signal: WorkloadSignal,
    pub text: String,
    pub version: Option<String>,
    pub highlight_warn: bool,
    pub duration_ms: u32,
}

/// Ease-out cubic curve (`0.0 -> 0.0`, `1.0 -> 1.0`).
pub fn ease_out_cubic(t: f32) -> f32 {
    let c = t.clamp(0.0, 1.0);
    let u = 1.0 - c;
    1.0 - u * u * u
}

/// Advance linear animation progress `[0.0, 1.0]` toward `target` over `dt_ms`.
/// When `reduced_motion` is true, snaps immediately to `target`.
pub fn step_island_progress(current: f32, target: f32, dt_ms: f32, reduced_motion: bool) -> f32 {
    let tgt = target.clamp(0.0, 1.0);
    if reduced_motion {
        return tgt;
    }
    let step = (dt_ms.max(0.0)) / ISLAND_ANIM_DURATION_MS;
    if current < tgt {
        (current + step).min(tgt)
    } else if current > tgt {
        (current - step).max(tgt)
    } else {
        tgt
    }
}

/// Linearly interpolate screen bounds from `dot` to `pill` using eased progress `[0.0, 1.0]`.
pub fn interpolate_pill_rect(dot: PxRect, pill: PxRect, eased: f32) -> PxRect {
    let t = eased.clamp(0.0, 1.0) as f64;
    let lerp = |a: i32, b: i32| -> i32 { (f64::from(a) + (f64::from(b - a)) * t).round() as i32 };
    PxRect {
        x: lerp(dot.x, pill.x),
        y: lerp(dot.y, pill.y),
        w: lerp(dot.w, pill.w).max(dot.w.min(pill.w)).max(1),
        h: lerp(dot.h, pill.h).max(dot.h.min(pill.h)).max(1),
    }
}

/// Estimate comfortable pill width in DIP for a compact toast string.
pub fn estimate_toast_width_dip(text: &str) -> f64 {
    let chars = text.chars().count() as f64;
    (chars * 6.8 + 44.0).clamp(PREVIEW_W_DIP, 360.0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkArea {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub dpi: u32,
}

impl WorkArea {
    pub fn from_display(d: &DisplayInfo) -> Self {
        Self {
            left: d.rc_work.0,
            top: d.rc_work.1,
            right: d.rc_work.2,
            bottom: d.rc_work.3,
            dpi: d.dpi.max(72),
        }
    }

    pub fn from_rect(rc: RECT, dpi: u32) -> Self {
        Self {
            left: rc.left,
            top: rc.top,
            right: rc.right,
            bottom: rc.bottom,
            dpi: dpi.max(72),
        }
    }

    pub fn scale(self) -> f64 {
        let d = if self.dpi >= 72 { self.dpi } else { 96 };
        f64::from(d) / 96.0
    }

    pub fn dip_to_px(self, dip: f64) -> i32 {
        (dip * self.scale()).round() as i32
    }

    pub fn width(self) -> i32 {
        (self.right - self.left).max(1)
    }

    pub fn height(self) -> i32 {
        (self.bottom - self.top).max(1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PxRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// Compute the desktop dot's physical screen rect inside `work` (signed coordinates!).
/// Default `BottomRight`: 32 DIP inward from right and bottom of `rcWork`.
/// Option `TopCenter`: horizontally centered, 48 DIP below top of `rcWork`.
pub fn compute_desktop_dot_rect(work: WorkArea, placement: IslandPlacement) -> PxRect {
    let dot_px = work.dip_to_px(DOT_SIZE_DIP).max(12).min(work.width()).min(work.height());
    let (raw_x, raw_y) = match placement {
        IslandPlacement::BottomRight => {
            let inset = work.dip_to_px(DOT_BOTTOM_RIGHT_INSET_DIP);
            (work.right - inset - dot_px, work.bottom - inset - dot_px)
        }
        IslandPlacement::TopCenter => {
            let inset_top = work.dip_to_px(DOT_TOP_CENTER_INSET_DIP);
            (work.left + (work.width() - dot_px) / 2, work.top + inset_top)
        }
    };
    let x = clamp_i32(raw_x, work.left, (work.right - dot_px).max(work.left));
    let y = clamp_i32(raw_y, work.top, (work.bottom - dot_px).max(work.top));
    PxRect {
        x,
        y,
        w: dot_px,
        h: dot_px,
    }
}

/// Compute the compact fullscreen preview pill rect with custom DIP width inside `work`.
pub fn compute_pill_rect_for_width(
    work: WorkArea,
    placement: IslandPlacement,
    width_dip: f64,
) -> PxRect {
    let safe_margin = work.dip_to_px(8.0).min(work.width() / 8);
    let max_w = (work.width() - safe_margin * 2).max(1);
    let max_h = (work.height() - safe_margin * 2).max(1);
    let w = work.dip_to_px(width_dip).clamp(1, max_w);
    let h = work.dip_to_px(PREVIEW_H_DIP).clamp(1, max_h);

    let (raw_x, raw_y) = match placement {
        IslandPlacement::BottomRight => {
            let inset = work.dip_to_px(DOT_BOTTOM_RIGHT_INSET_DIP);
            (work.right - inset - w, work.bottom - inset - h)
        }
        IslandPlacement::TopCenter => {
            let inset_top = work.dip_to_px(DOT_TOP_CENTER_INSET_DIP);
            (work.left + (work.width() - w) / 2, work.top + inset_top)
        }
    };
    let min_x = work.left + safe_margin.min((work.width() - w).max(0));
    let max_x = (work.right - w - safe_margin).max(min_x);
    let min_y = work.top + safe_margin.min((work.height() - h).max(0));
    let max_y = (work.bottom - h - safe_margin).max(min_y);

    PxRect {
        x: clamp_i32(raw_x, min_x, max_x),
        y: clamp_i32(raw_y, min_y, max_y),
        w,
        h,
    }
}

/// Compute the compact `244 × 32 DIP` fullscreen preview pill rect inside `work`.
pub fn compute_preview_pill_rect(work: WorkArea, placement: IslandPlacement) -> PxRect {
    compute_pill_rect_for_width(work, placement, PREVIEW_W_DIP)
}

fn clamp_i32(val: i32, lo: i32, hi: i32) -> i32 {
    if lo > hi {
        lo
    } else {
        val.clamp(lo, hi)
    }
}

/// Check whether pointer travel since dwell start stayed within `<= 3 DIP`.
pub fn within_dwell_travel(start: POINT, current: POINT, dpi: u32) -> bool {
    let scale = if dpi >= 72 { f64::from(dpi) / 96.0 } else { 1.0 };
    let max_px = DWELL_MAX_TRAVEL_DIP * scale;
    let dx = f64::from(current.x - start.x);
    let dy = f64::from(current.y - start.y);
    (dx * dx + dy * dy) <= max_px * max_px
}

#[derive(Debug, Clone, PartialEq)]
pub enum PreviewTarget {
    SameScreen(DisplayInfo),
    SecondaryScreen(DisplayInfo),
    Hidden(String),
}

/// Fullscreen preview eligibility gate (PREBUILD-SCRUTINY-V3.md §2).
///
/// - When NOT fullscreen: show on the selected/primary display normally.
/// - When fullscreen AND `borderless_qualified` is true (controlled borderless host or verified
///   DWM-composed path): allow same-screen preview on the game's display.
/// - When fullscreen AND unqualified/exclusive/unknown: route to a secondary display if present;
///   otherwise stay hidden and return a plain reason for the next desktop view.
pub fn decide_preview_target(
    is_fullscreen: bool,
    borderless_qualified: bool,
    fg_display_id: Option<&str>,
    displays: &[DisplayInfo],
) -> PreviewTarget {
    let primary = displays
        .iter()
        .find(|d| d.primary)
        .or_else(|| displays.first());

    let fg_display = fg_display_id
        .and_then(|id| displays.iter().find(|d| d.id == id))
        .or(primary);

    let Some(target_fg) = fg_display else {
        return PreviewTarget::Hidden("No display detected for preview.".into());
    };

    if !is_fullscreen {
        return PreviewTarget::SameScreen(target_fg.clone());
    }

    if borderless_qualified {
        return PreviewTarget::SameScreen(target_fg.clone());
    }

    // Exclusive or unqualified fullscreen: prefer an available separate display.
    if let Some(secondary) = displays.iter().find(|d| d.id != target_fg.id) {
        return PreviewTarget::SecondaryScreen(secondary.clone());
    }

    PreviewTarget::Hidden(
        "Same-screen game preview skipped · fullscreen path is unverified and no secondary display is connected."
            .into(),
    )
}

/// Semantic LED core colors (Arke dark/obsidian palette from `tokens-v3.json`).
pub fn signal_rgb(signal: WorkloadSignal) -> (u8, u8, u8) {
    match signal {
        WorkloadSignal::Idle => (0x91, 0xAC, 0x96),      // Sage
        WorkloadSignal::Active => (0xA6, 0xBF, 0xD2),    // Steel
        WorkloadSignal::Compute => (0xAA, 0xA9, 0xC9),   // Mineral violet
        WorkloadSignal::Attention => (0xD3, 0xAC, 0x73), // Ochre
    }
}

/// Compact pill text for the `244 × 32 DIP` fullscreen preview.
pub fn format_preview_line(summary: &IslandSummary) -> String {
    let mut parts: Vec<&str> = Vec::with_capacity(5);
    parts.push(&summary.rung_code);
    let metric = summary.metric_text.trim();
    if !metric.is_empty() {
        parts.push(metric);
    } else if !summary.workload_label.is_empty() {
        parts.push(&summary.workload_label);
    }
    if summary.stale {
        parts.push("stale");
    } else if summary.is_clamped {
        parts.push("limit");
    } else if summary.phase == GovernorPhase::Calibrating {
        parts.push("calibrating");
    } else if summary.is_dry_run {
        parts.push("dry run");
    }
    parts.join(" · ")
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn signed_dist_rounded_rect(px: f32, py: f32, w: f32, h: f32, r: f32) -> f32 {
    let cx = w * 0.5;
    let cy = h * 0.5;
    let hx = (cx - r).max(0.0);
    let hy = (cy - r).max(0.0);
    let qx = (px - cx).abs() - hx;
    let qy = (py - cy).abs() - hy;
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.min(0.0).max(qy.min(0.0)) - r
}

fn create_bgra_dib(w: i32, h: i32) -> Option<(HBITMAP, *mut u32)> {
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
    let bmp = unsafe { CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }.ok()?;
    if bits.is_null() {
        unsafe {
            let _ = DeleteObject(bmp.into());
        }
        return None;
    }
    Some((bmp, bits as *mut u32))
}

fn pack_premul(r: f32, g: f32, b: f32, a: f32) -> u32 {
    let ac = a.clamp(0.0, 1.0);
    let ai = (ac * 255.0).round() as u32;
    let pr = ((r.clamp(0.0, 255.0) * ac).round() as u32).min(ai);
    let pg = ((g.clamp(0.0, 255.0) * ac).round() as u32).min(ai);
    let pb = ((b.clamp(0.0, 255.0) * ac).round() as u32).min(ai);
    (ai << 24) | (pr << 16) | (pg << 8) | pb
}

fn blend_over(dst: u32, sr: f32, sg: f32, sb: f32, sa: f32) -> u32 {
    let da = ((dst >> 24) & 0xFF) as f32 / 255.0;
    let dr = ((dst >> 16) & 0xFF) as f32;
    let dg = ((dst >> 8) & 0xFF) as f32;
    let db = (dst & 0xFF) as f32;
    let sa = sa.clamp(0.0, 1.0);
    let inv = 1.0 - sa;
    let oa = sa + da * inv;
    let or = sr * sa + dr * inv;
    let og = sg * sa + dg * inv;
    let ob = sb * sa + db * inv;
    let ai = (oa.clamp(0.0, 1.0) * 255.0).round() as u32;
    let ri = (or.clamp(0.0, 255.0).round() as u32).min(ai);
    let gi = (og.clamp(0.0, 255.0).round() as u32).min(ai);
    let bi = (ob.clamp(0.0, 255.0).round() as u32).min(ai);
    (ai << 24) | (ri << 16) | (gi << 8) | bi
}

/// Pre-rendered 32-bit premultiplied BGRA bitmap stored off the input path.
pub struct CachedBitmap {
    pub hbmp: HBITMAP,
    pub w: i32,
    pub h: i32,
}

impl Drop for CachedBitmap {
    fn drop(&mut self) {
        if !self.hbmp.is_invalid() {
            unsafe {
                let _ = DeleteObject(self.hbmp.into());
            }
            self.hbmp = HBITMAP::default();
        }
    }
}

/// Render the shaped `18 DIP` obsidian desktop dot with `5 DIP` semantic core.
pub fn render_desktop_dot_bitmap(
    size_px: i32,
    dpi: u32,
    signal: WorkloadSignal,
    hover_lift: bool,
) -> Option<CachedBitmap> {
    let w = size_px.max(8);
    let h = w;
    let scale = if dpi >= 72 { f32::from(dpi as u16) / 96.0 } else { 1.0 };
    let (bmp, bits) = create_bgra_dib(w, h)?;
    let pixels = unsafe { std::slice::from_raw_parts_mut(bits, (w * h) as usize) };

    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;
    let rad = w as f32 * 0.5 - 0.5;
    let core_r = (DOT_CORE_DIP as f32 * 0.5) * scale;
    let (sr, sg, sb) = signal_rgb(signal);

    let bg_base = if hover_lift { 0x26 as f32 } else { 0x18 as f32 };
    let rim_a = if hover_lift { 0.28 } else { 0.16 };

    for y in 0..h {
        for x in 0..w {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let d = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt() - rad;
            let body_a = (0.6 - d).clamp(0.0, 1.0);
            if body_a <= 0.0 {
                pixels[(y * w + x) as usize] = 0;
                continue;
            }

            // Quiet top reflection on the obsidian body
            let top_sheen = (1.0 - (py / (h as f32))).clamp(0.0, 1.0) * (if hover_lift { 14.0 } else { 8.0 });
            let r = bg_base + top_sheen;
            let g = bg_base + top_sheen;
            let b = bg_base + 2.0 + top_sheen;
            let mut col = pack_premul(r, g, b, body_a * 0.96);

            // Subtle 1px inner rim
            let rim = (1.0 - (d + 0.8).abs()).clamp(0.0, 1.0) * rim_a * body_a;
            if rim > 0.0 {
                col = blend_over(col, 255.0, 255.0, 255.0, rim);
            }

            // Semantic 5 DIP core
            let dc = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt() - core_r;
            let core_a = (0.7 - dc).clamp(0.0, 1.0);
            if core_a > 0.0 {
                col = blend_over(col, sr as f32, sg as f32, sb as f32, core_a);
            }

            pixels[(y * w + x) as usize] = col;
        }
    }

    Some(CachedBitmap { hbmp: bmp, w, h })
}

/// Render the static obsidian preview pill for `summary` with full text opacity.
pub fn render_preview_pill_bitmap(
    w_px: i32,
    h_px: i32,
    dpi: u32,
    summary: &IslandSummary,
) -> Option<CachedBitmap> {
    let text = format_preview_line(summary);
    render_pill_with_text_bitmap(w_px, h_px, dpi, summary.signal, &text, summary.is_clamped, 1.0)
}

/// Render an obsidian pill bitmap with custom text and optional text alpha fade (`0.0..=1.0`).
pub fn render_pill_with_text_bitmap(
    w_px: i32,
    h_px: i32,
    dpi: u32,
    signal: WorkloadSignal,
    text: &str,
    highlight_warn: bool,
    text_alpha: f32,
) -> Option<CachedBitmap> {
    let w = w_px.max(12);
    let h = h_px.max(12);
    let scale = if dpi >= 72 { f32::from(dpi as u16) / 96.0 } else { 1.0 };
    let (bmp, bits) = create_bgra_dib(w, h)?;
    let pixels = unsafe { std::slice::from_raw_parts_mut(bits, (w * h) as usize) };

    let radius = h as f32 * 0.5 - 0.5;
    let core_cx = (14.0 * scale).min(w as f32 * 0.5);
    let core_cy = h as f32 * 0.5;
    let core_r = (PREVIEW_CORE_DIP as f32 * 0.5) * scale;
    let (sr, sg, sb) = signal_rgb(signal);

    for y in 0..h {
        for x in 0..w {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let d = signed_dist_rounded_rect(px, py, w as f32, h as f32, radius);
            let body_a = (0.6 - d).clamp(0.0, 1.0);
            if body_a <= 0.0 {
                pixels[(y * w + x) as usize] = 0;
                continue;
            }

            let top_sheen = (1.0 - (py / (h as f32))).clamp(0.0, 1.0) * 6.0;
            let mut col = pack_premul(24.0 + top_sheen, 24.0 + top_sheen, 26.0 + top_sheen, body_a * 0.94);

            // Crisp 1px inner specular rim
            let rim = (1.0 - (d + 0.85).abs()).clamp(0.0, 1.0) * 0.16 * body_a;
            if rim > 0.0 {
                col = blend_over(col, 255.0, 255.0, 255.0, rim);
            }

            // Semantic signal core
            let dc = ((px - core_cx).powi(2) + (py - core_cy).powi(2)).sqrt() - core_r;
            let core_a = (0.7 - dc).clamp(0.0, 1.0);
            if core_a > 0.0 {
                col = blend_over(col, sr as f32, sg as f32, sb as f32, core_a);
            }

            pixels[(y * w + x) as usize] = col;
        }
    }

    // Render crisp white text into a scratch black DIB (ANTIALIASED_QUALITY, never ClearType),
    // then composite its luminance as alpha over the premultiplied obsidian pill!
    let t_alpha = text_alpha.clamp(0.0, 1.0);
    if !text.is_empty() && t_alpha > 0.02 && w >= (44.0 * scale).round() as i32 {
        if let Some((txt_bmp, txt_bits)) = create_bgra_dib(w, h) {
            unsafe {
                let mem_dc: HDC = CreateCompatibleDC(None);
                let old_bmp = SelectObject(mem_dc, txt_bmp.into());
                let font_h = -((12.5 * scale).round() as i32).max(10);
                let face = to_wide("Segoe UI Variable Text");
                let hfont = CreateFontW(
                    font_h,
                    0,
                    0,
                    0,
                    if highlight_warn { FW_SEMIBOLD.0 as i32 } else { FW_MEDIUM.0 as i32 },
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    ANTIALIASED_QUALITY,
                    (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
                    PCWSTR(face.as_ptr()),
                );
                let old_font = SelectObject(mem_dc, hfont.into());
                SetBkMode(mem_dc, TRANSPARENT);
                SetBkColor(mem_dc, COLORREF(0x000000));
                SetTextColor(mem_dc, COLORREF(0x00FFFFFF));

                let left_pad = (24.0 * scale).round() as i32;
                let right_pad = (12.0 * scale).round() as i32;
                let mut rc = RECT {
                    left: left_pad,
                    top: 0,
                    right: (w - right_pad).max(left_pad + 8),
                    bottom: h,
                };
                let mut wtext = to_wide(text);
                // Drop trailing null before DrawTextW length slice
                if wtext.last() == Some(&0) {
                    wtext.pop();
                }
                let _ = DrawTextW(
                    mem_dc,
                    &mut wtext,
                    &mut rc,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                );

                let txt_pixels = std::slice::from_raw_parts(txt_bits, (w * h) as usize);
                // Ink color: Arke warm off-white (#EFEEEC) or muted ochre on clamp/warn
                let (tr, tg, tb) = if highlight_warn {
                    (0xE8 as f32, 0xCA as f32, 0x99 as f32)
                } else {
                    (0xEF as f32, 0xEE as f32, 0xEC as f32)
                };

                for i in 0..pixels.len() {
                    let tp = txt_pixels[i];
                    let lum = ((tp >> 8) & 0xFF) as f32 / 255.0;
                    if lum > 0.02 {
                        pixels[i] = blend_over(pixels[i], tr, tg, tb, lum * 0.96 * t_alpha);
                    }
                }

                let _ = SelectObject(mem_dc, old_font);
                let _ = DeleteObject(hfont.into());
                let _ = SelectObject(mem_dc, old_bmp);
                let _ = DeleteDC(mem_dc);
                let _ = DeleteObject(txt_bmp.into());
            }
        }
    }

    Some(CachedBitmap { hbmp: bmp, w, h })
}

/// Blit a premultiplied BGRA bitmap into a `WS_EX_LAYERED` window at `(x, y)` without activating.
pub fn present_layered_bitmap(hwnd: HWND, bmp: &CachedBitmap, x: i32, y: i32) -> bool {
    present_layered_bitmap_alpha(hwnd, bmp, x, y, 255)
}

/// Blit a premultiplied BGRA bitmap with a constant window alpha (`0..=255`).
pub fn present_layered_bitmap_alpha(
    hwnd: HWND,
    bmp: &CachedBitmap,
    x: i32,
    y: i32,
    alpha: u8,
) -> bool {
    unsafe {
        let screen_dc = GetDC(None);
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        let old = SelectObject(mem_dc, bmp.hbmp.into());

        let dst_pt = POINT { x, y };
        let size = SIZE {
            cx: bmp.w,
            cy: bmp.h,
        };
        let src_pt = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: alpha,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };

        let ok = UpdateLayeredWindow(
            hwnd,
            Some(screen_dc),
            Some(&dst_pt),
            Some(&size),
            Some(mem_dc),
            Some(&src_pt),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        )
        .is_ok();

        let _ = SelectObject(mem_dc, old);
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
        ok
    }
}

/// Toggle `WS_EX_TRANSPARENT` on the preview pill HWND.
/// MUST stay `true` for all fullscreen/hover/gear-shift pills; only temporarily `false`
/// for interactive desktop-only update reminder toasts.
pub fn set_preview_click_through(hwnd: HWND, transparent: bool) {
    unsafe {
        let cur = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let next = if transparent {
            cur | (WS_EX_TRANSPARENT.0 as isize)
        } else {
            cur & !(WS_EX_TRANSPARENT.0 as isize)
        };
        if next != cur {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
        }
    }
}

/// Confine a desktop dot HWND's real Win32 hit-test region strictly to its shaped circle.
pub fn apply_elliptic_hit_region(hwnd: HWND, diameter_px: i32) {
    unsafe {
        let d = diameter_px.max(8);
        let rgn = CreateEllipticRgn(0, 0, d + 1, d + 1);
        if !rgn.is_invalid() {
            // System owns rgn after SetWindowRgn succeeds.
            if SetWindowRgn(hwnd, Some(rgn), false) == 0 {
                let _ = DeleteObject(rgn.into());
            }
        }
    }
}

pub fn show_preview_topmost_noactivate(hwnd: HWND, rect: PxRect) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
}

pub fn hide_immediate(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

pub fn show_dot_noactivate(hwnd: HWND, rect: PxRect) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSIZE,
        );
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }
}

pub fn should_show_desktop_dot(behavior: IslandBehavior, is_fullscreen: bool) -> bool {
    behavior != IslandBehavior::Off && !is_fullscreen
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disp(id: &str, primary: bool, rc: (i32, i32, i32, i32), dpi: u32) -> DisplayInfo {
        DisplayInfo {
            id: id.into(),
            name: id.into(),
            primary,
            width: (rc.2 - rc.0).unsigned_abs(),
            height: (rc.3 - rc.1).unsigned_abs(),
            refresh_num: 165,
            refresh_den: 1,
            dpi,
            rc_work: rc,
            rc_monitor: rc,
        }
    }

    #[test]
    fn dot_anchor_bottom_right_and_top_center_across_dpi() {
        // 1920x1040 @ 96 DPI (1.0x)
        let w1 = WorkArea {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
            dpi: 96,
        };
        let br = compute_desktop_dot_rect(w1, IslandPlacement::BottomRight);
        assert_eq!(br, PxRect { x: 1920 - 32 - 18, y: 1040 - 32 - 18, w: 18, h: 18 });
        let tc = compute_desktop_dot_rect(w1, IslandPlacement::TopCenter);
        assert_eq!(tc, PxRect { x: (1920 - 18) / 2, y: 48, w: 18, h: 18 });

        // 3840x2100 @ 192 DPI (2.0x)
        let w2 = WorkArea {
            left: 0,
            top: 0,
            right: 3840,
            bottom: 2100,
            dpi: 192,
        };
        let br2 = compute_desktop_dot_rect(w2, IslandPlacement::BottomRight);
        assert_eq!(br2, PxRect { x: 3840 - 64 - 36, y: 2100 - 64 - 36, w: 36, h: 36 });
        let tc2 = compute_desktop_dot_rect(w2, IslandPlacement::TopCenter);
        assert_eq!(tc2, PxRect { x: (3840 - 36) / 2, y: 96, w: 36, h: 36 });
    }

    #[test]
    fn anchor_math_handles_negative_origin_and_small_work_areas() {
        // Secondary monitor to the LEFT of primary: [-2560, -100, 0, 1340] @ 120 DPI (1.25x)
        let neg = WorkArea {
            left: -2560,
            top: -100,
            right: 0,
            bottom: 1340,
            dpi: 120,
        };
        let dot = compute_desktop_dot_rect(neg, IslandPlacement::BottomRight);
        assert!(dot.x >= neg.left && dot.x + dot.w <= neg.right);
        assert!(dot.y >= neg.top && dot.y + dot.h <= neg.bottom);
        assert_eq!(dot.w, 23); // round(18 * 1.25) = 23

        let pill = compute_preview_pill_rect(neg, IslandPlacement::TopCenter);
        assert!(pill.x >= neg.left && pill.x + pill.w <= neg.right);
        assert!(pill.y >= neg.top && pill.y + pill.h <= neg.bottom);

        // Tiny work area (200x120 @ 96 DPI): must clamp cleanly inside without panic or overflow.
        let tiny = WorkArea {
            left: 100,
            top: 100,
            right: 300,
            bottom: 220,
            dpi: 96,
        };
        let tiny_pill = compute_preview_pill_rect(tiny, IslandPlacement::BottomRight);
        assert!(tiny_pill.x >= tiny.left && tiny_pill.x + tiny_pill.w <= tiny.right);
        assert!(tiny_pill.y >= tiny.top && tiny_pill.y + tiny_pill.h <= tiny.bottom);
        assert!(tiny_pill.w <= tiny.width());
    }

    #[test]
    fn preview_eligibility_gates_exclusive_and_routes_secondary() {
        let d1 = disp("DISPLAY1", true, (0, 0, 2560, 1440), 96);
        let d2 = disp("DISPLAY2", false, (-1440, 0, 0, 2560), 120);

        // Desktop: same screen.
        assert_eq!(
            decide_preview_target(false, false, Some("DISPLAY1"), &[d1.clone()]),
            PreviewTarget::SameScreen(d1.clone())
        );

        // Borderless qualified fullscreen: same screen allowed.
        assert_eq!(
            decide_preview_target(true, true, Some("DISPLAY1"), &[d1.clone(), d2.clone()]),
            PreviewTarget::SameScreen(d1.clone())
        );

        // Unqualified fullscreen with secondary monitor: route to secondary.
        assert_eq!(
            decide_preview_target(true, false, Some("DISPLAY1"), &[d1.clone(), d2.clone()]),
            PreviewTarget::SecondaryScreen(d2.clone())
        );

        // Unqualified fullscreen with single monitor: stay hidden and explain why.
        match decide_preview_target(true, false, Some("DISPLAY1"), &[d1]) {
            PreviewTarget::Hidden(reason) => assert!(reason.contains("secondary")),
            other => panic!("expected Hidden, got {other:?}"),
        }
    }

    #[test]
    fn dwell_travel_respects_dpi() {
        assert!(within_dwell_travel(POINT { x: 100, y: 100 }, POINT { x: 103, y: 100 }, 96));
        assert!(!within_dwell_travel(POINT { x: 100, y: 100 }, POINT { x: 104, y: 100 }, 96));
        // At 192 DPI (2x), 3 DIP = 6 px.
        assert!(within_dwell_travel(POINT { x: 100, y: 100 }, POINT { x: 106, y: 100 }, 192));
        assert!(!within_dwell_travel(POINT { x: 100, y: 100 }, POINT { x: 107, y: 100 }, 192));
    }

    #[test]
    fn v35_island_animation_helpers_and_anchor_lock() {
        assert_eq!(DWELL_MS, 100);
        assert_eq!(ease_out_cubic(0.0), 0.0);
        assert_eq!(ease_out_cubic(1.0), 1.0);
        assert!(ease_out_cubic(0.5) > 0.8); // ease-out moves fast early

        // Reduced motion snaps immediately.
        assert_eq!(step_island_progress(0.0, 1.0, 16.0, true), 1.0);
        assert_eq!(step_island_progress(1.0, 0.0, 16.0, true), 0.0);

        // Normal progression reaches target in ~180 ms.
        let mut p = 0.0;
        let mut frames = 0;
        while p < 1.0 && frames < 20 {
            p = step_island_progress(p, 1.0, 16.0, false);
            frames += 1;
        }
        assert_eq!(p, 1.0);
        assert!((10..=13).contains(&frames));

        // BottomRight anchor stays pinned at right & bottom edges during morph!
        let work = WorkArea {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
            dpi: 96,
        };
        let dot = compute_desktop_dot_rect(work, IslandPlacement::BottomRight);
        let pill = compute_preview_pill_rect(work, IslandPlacement::BottomRight);
        let mid = interpolate_pill_rect(dot, pill, 0.5);
        assert_eq!(mid.x + mid.w, dot.x + dot.w);
        assert_eq!(mid.y + mid.h, dot.y + dot.h);
        assert!(mid.w > dot.w && mid.w < pill.w);

        // Toast width scales within safe bounds.
        assert_eq!(estimate_toast_width_dip("R1 → R4"), PREVIEW_W_DIP);
        assert_eq!(estimate_toast_width_dip(&"x".repeat(100)), 360.0);
    }
}
