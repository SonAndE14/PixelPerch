//! Picturing windows and finding their title buttons and dock targets.

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUNDSMALL,
    DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject,
    GdiFlush, GetDC, HDC, ReleaseDC, SelectObject,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetClassNameW, GetWindowLongPtrW, GetWindowRect, GWL_STYLE, HTCLOSE, HTMINBUTTON, IsIconic,
    IsWindow, IsWindowVisible, IsZoomed, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_NCHITTEST, WS_CAPTION,
    WS_CHILD, WindowFromPoint,
};
use windows::core::BOOL;

use super::spots;
use crate::animations::registry::Kind;
use crate::layout::RectI;

const PW_RENDERFULLCONTENT: u32 = 2;

#[link(name = "user32")]
unsafe extern "system" {
    fn PrintWindow(hwnd: HWND, hdcblt: HDC, nflags: u32) -> BOOL;
}

/// A window's picture: its screen rect, dock target identity, corner radius,
/// and premultiplied BGRA pixels.
#[derive(Clone)]
pub struct Snapshot {
    pub rect: RectI,
    /// Where the dock button sits (if the PixelPerch dock tracks it).
    pub spot: Option<RectI>,
    /// App identity for Windows' own taskbar fallback.
    pub app: spots::AppKey,
    pub w: usize,
    pub h: usize,
    /// Premultiplied BGRA, top-down.
    pub px: Vec<u8>,
    /// Corner radius in physical px (0 when square or maximized).
    pub radius: f32,
}

impl Snapshot {
    /// Non-blocking target icon lookup from dock or cached Windows taskbar
    /// (used for `Close` / `Minimize` so zero frames flicker).
    pub fn target_fast(&self) -> RectI {
        self.spot
            .or_else(|| spots::taskbar_of_cached(self.rect, &self.app, false))
            .map(spots::icon_rect)
            .unwrap_or_else(|| slit_rect(self.rect))
    }

    /// Target icon lookup for `Open` / `Restore` (populates cache if cold and
    /// estimates new taskbar slot for brand-new unpinned apps).
    pub fn target_entrance(&self) -> RectI {
        self.spot
            .or_else(|| spots::taskbar_of_sync(self.rect, &self.app, true))
            .map(spots::icon_rect)
            .unwrap_or_else(|| slit_rect(self.rect))
    }
}

/// Whether `(x, y)` is in the top-right title-bar button zone (physical px).
pub fn in_button_zone(rect: RectI, x: i32, y: i32, scale: f32) -> bool {
    let strip = (44.0 * scale).round() as i32;
    let zone = (180.0 * scale).round() as i32;
    y >= rect.top && y < rect.top + strip && x >= rect.right - zone && x < rect.right
}

/// Classifies a click inside a custom titlebar's button zone: the rightmost
/// ~48 DIPs is Close; the rest is Minimize/Maximize.
pub fn title_button_hint(rect: RectI, x: i32, scale: f32) -> Kind {
    let close_w = (48.0 * scale).round() as i32;
    if x >= rect.right - close_w { Kind::Close } else { Kind::Minimize }
}

/// The top-level window under `(x, y)` if the point is in its top-right button
/// area (used for custom-chrome apps whose `WM_NCHITTEST` returns `HTCLIENT`).
pub fn title_button_at(x: i32, y: i32) -> Option<(HWND, Kind)> {
    unsafe {
        let root = root_at(x, y)?;
        if !is_app_window(root) {
            return None;
        }
        let rect = window_rect(root)?;
        let dpi = GetDpiForWindow(root);
        let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
        in_button_zone(rect, x, y, scale).then(|| (root, title_button_hint(rect, x, scale)))
    }
}

fn root_at(x: i32, y: i32) -> Option<HWND> {
    unsafe {
        let under = WindowFromPoint(POINT { x, y });
        if under.is_invalid() {
            return None;
        }
        let root = GetAncestor(under, GA_ROOT);
        (!root.is_invalid()).then_some(root)
    }
}

/// The top-level app window whose standard close or minimize button is under `(x, y)`.
pub fn button_target_at(x: i32, y: i32) -> Option<(HWND, Kind)> {
    unsafe {
        let root = root_at(x, y)?;
        if !is_app_window(root) {
            return None;
        }
        let mut result: usize = 0;
        let lparam = ((x as i16 as u16 as u32) | ((y as i16 as u16 as u32) << 16)) as i32 as isize;
        let ok = SendMessageTimeoutW(
            root,
            WM_NCHITTEST,
            WPARAM(0),
            LPARAM(lparam),
            SMTO_ABORTIFHUNG,
            45,
            Some(&mut result as *mut usize),
        );
        if ok.0 == 0 {
            return None;
        }
        match result as u32 {
            HTCLOSE => Some((root, Kind::Close)),
            HTMINBUTTON => Some((root, Kind::Minimize)),
            _ => None,
        }
    }
}

/// Whether `hwnd` is a real visible, non-iconic top-level app window.
pub unsafe fn is_app_window(hwnd: HWND) -> bool {
    unsafe {
        if hwnd.is_invalid() || !IsWindow(Some(hwnd)).as_bool() || GetAncestor(hwnd, GA_ROOT) != hwnd {
            return false;
        }
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return false;
        }
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        if (style & WS_CHILD.0) != 0 {
            return false;
        }
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&raw mut cloaked).cast(), size_of::<u32>() as u32);
        if cloaked != 0 {
            return false;
        }
        let mut name = [0u16; 64];
        let n = GetClassNameW(hwnd, &mut name).max(0) as usize;
        let class = String::from_utf16_lossy(&name[..n]);
        if is_ignored_class(&class) {
            return false;
        }
        !window_rect(hwnd).is_none_or(|r| r.width() < 80 || r.height() < 60)
    }
}

/// Additional transient / shell classes that should never get window animations.
pub fn is_ignored_class(class: &str) -> bool {
    crate::taskbar::tasks::IGNORED_CLASSES.contains(&class)
        || matches!(
            class,
            "tooltips_class32"
                | "#32768"
                | "NotifyIconOverflowWindow"
                | "TopLevelWindowForOverflowXamlIsland"
                | "Xaml_WindowedPopupClass"
                | "Windows.UI.Core.CoreWindow"
                | "MultitaskingViewFrame"
                | "TaskListThumbnailWnd"
                | "IME"
                | "MSCTFIME UI"
        )
}

/// Same as `is_app_window`, except it also checks whether `hwnd` looks like a
/// top-level app window suitable for open animations (requires caption or
/// reasonable app size, skips tiny popups/menus).
pub unsafe fn is_open_candidate(hwnd: HWND) -> bool {
    unsafe {
        if !is_app_window(hwnd) {
            return false;
        }
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let has_caption = (style & WS_CAPTION.0) == WS_CAPTION.0;
        let Some(r) = window_rect(hwnd) else { return false };
        has_caption || (r.width() >= 220 && r.height() >= 140)
    }
}

/// The visible rectangle of a window without invisible resize borders.
pub unsafe fn window_rect(hwnd: HWND) -> Option<RectI> {
    unsafe {
        let mut r = RECT::default();
        if DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, (&raw mut r).cast(), size_of::<RECT>() as u32).is_err() {
            GetWindowRect(hwnd, &mut r).ok()?;
        }
        let rect = RectI { left: r.left, top: r.top, right: r.right, bottom: r.bottom };
        (rect.left > -10000 && rect.top > -10000 && rect.width() > 0 && rect.height() > 0).then_some(rect)
    }
}

/// Windows 11 corner radius hint (physical px) for `hwnd`.
pub unsafe fn corner_radius(hwnd: HWND) -> f32 {
    unsafe {
        if IsZoomed(hwnd).as_bool() {
            return 0.0;
        }
        let mut pref = 0i32;
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, (&raw mut pref).cast(), size_of::<i32>() as u32);
        if pref == DWMWCP_DONOTROUND.0 {
            return 0.0;
        }
        let dpi = GetDpiForWindow(hwnd);
        let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
        let base = if pref == DWMWCP_ROUNDSMALL.0 { 4.0 } else { 8.0 };
        base * scale
    }
}

/// Fast screen `BitBlt` snapshot for exit transitions (`Close` / `Minimize`),
/// where the window is visible right now.
pub fn capture_window(hwnd: HWND) -> Option<Snapshot> {
    unsafe {
        if hwnd.is_invalid() || !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return None;
        }
    }
    let rect = unsafe { window_rect(hwnd) }?;
    let screen = crate::tools::capture::whole();
    let rect = RectI {
        left: rect.left.max(screen.left),
        top: rect.top.max(screen.top),
        right: rect.right.min(screen.right),
        bottom: rect.bottom.min(screen.bottom),
    };
    if rect.width() < 32 || rect.height() < 32 {
        return None;
    }
    let shot = crate::tools::capture::grab(rect).ok()?;
    let (w, h) = (rect.width() as usize, rect.height() as usize);
    if shot.px.len() != w * h * 4 {
        return None;
    }
    let radius = unsafe { corner_radius(hwnd) };
    let h_raw = hwnd.0 as isize;
    let spot = spots::dock_of(h_raw);
    let app = if spot.is_some() { spots::AppKey::default() } else { spots::AppKey::of(h_raw) };
    Some(Snapshot { rect, spot, app, w, h, px: shot.px, radius })
}

/// Captures `hwnd` directly via `PrintWindow(PW_RENDERFULLCONTENT)`, which
/// works even while the window has `LWA_ALPHA = 0` during an entrance
/// animation (`Open` / `Restore`) and excludes overlapping windows.
/// Returns `None` if the window failed to render or produced a blank frame.
pub fn capture_print_window(hwnd: HWND) -> Option<Snapshot> {
    unsafe {
        if hwnd.is_invalid() || !IsWindow(Some(hwnd)).as_bool() || IsIconic(hwnd).as_bool() {
            return None;
        }
        let mut win_r = RECT::default();
        GetWindowRect(hwnd, &mut win_r).ok()?;
        let ext = window_rect(hwnd)?;
        let (ww, wh) = (win_r.right - win_r.left, win_r.bottom - win_r.top);
        if ww <= 0 || wh <= 0 {
            return None;
        }
        let screen = GetDC(None);
        let dc = CreateCompatibleDC(Some(screen));
        if dc.is_invalid() {
            ReleaseDC(None, screen);
            return None;
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: ww,
                biHeight: -wh,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let ok_bmp = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0);
        let mut cropped: Option<Vec<u8>> = None;
        if let Ok(bmp) = ok_bmp {
            let old = SelectObject(dc, bmp.into());
            let printed = PrintWindow(hwnd, dc, PW_RENDERFULLCONTENT).as_bool()
                || PrintWindow(hwnd, dc, 0).as_bool();
            let _ = GdiFlush();
            if printed && !bits.is_null() {
                let raw = std::slice::from_raw_parts(bits.cast::<u8>(), ww as usize * wh as usize * 4);
                cropped = crop_extended(raw, ww, wh, win_r, ext);
            }
            SelectObject(dc, old);
            let _ = DeleteObject(bmp.into());
        }
        let _ = DeleteDC(dc);
        ReleaseDC(None, screen);

        let mut px = cropped?;
        let (w, h) = (ext.width() as usize, ext.height() as usize);
        if !fix_and_check_content(&mut px, w, h) {
            return None;
        }
        let radius = corner_radius(hwnd);
        let h_raw = hwnd.0 as isize;
        let spot = spots::dock_of(h_raw);
        let app = if spot.is_some() { spots::AppKey::default() } else { spots::AppKey::of(h_raw) };
        Some(Snapshot { rect: ext, spot, app, w, h, px, radius })
    }
}

fn crop_extended(raw: &[u8], ww: i32, wh: i32, win_r: RECT, ext: RectI) -> Option<Vec<u8>> {
    let x0 = (ext.left - win_r.left).clamp(0, ww) as usize;
    let y0 = (ext.top - win_r.top).clamp(0, wh) as usize;
    let cw = (ext.width().max(0) as usize).min(ww as usize - x0);
    let ch = (ext.height().max(0) as usize).min(wh as usize - y0);
    if cw < 32 || ch < 32 {
        return None;
    }
    let src_stride = ww as usize * 4;
    let dst_stride = cw * 4;
    let mut out = Vec::with_capacity(cw * ch * 4);
    for row in 0..ch {
        let start = (y0 + row) * src_stride + x0 * 4;
        out.extend_from_slice(&raw[start..start + dst_stride]);
    }
    Some(out)
}

/// Ensures valid premultiplied alpha (GDI `PrintWindow` on classic apps can
/// leave alpha = 0 on opaque pixels) and rejects completely empty frames.
fn fix_and_check_content(px: &mut [u8], w: usize, h: usize) -> bool {
    if w < 32 || h < 32 || px.len() != w * h * 4 {
        return false;
    }
    // Sample interior region (middle 50%) to see whether alpha is populated
    // and whether the window has rendered any non-zero content.
    let x0 = w / 4;
    let x1 = (w * 3) / 4;
    let y0 = h / 4;
    let y1 = (h * 3) / 4;
    let step_x = ((x1 - x0) / 16).max(1);
    let step_y = ((y1 - y0) / 16).max(1);
    let mut any_rgb = false;
    let mut any_alpha = false;
    let mut y = y0;
    while y < y1 {
        let mut x = x0;
        while x < x1 {
            let o = (y * w + x) * 4;
            if px[o] != 0 || px[o + 1] != 0 || px[o + 2] != 0 {
                any_rgb = true;
            }
            if px[o + 3] != 0 {
                any_alpha = true;
            }
            x += step_x;
        }
        y += step_y;
    }
    if !any_rgb && !any_alpha {
        return false;
    }
    if !any_alpha {
        // Classic GDI app left alpha bytes zeroed; make all pixels opaque.
        for p in px.chunks_exact_mut(4) {
            p[3] = 0xFF;
        }
    }
    true
}

/// Fallback target when no dock or taskbar button is known: a small slit at the
/// bottom center of the window's monitor work area.
pub fn slit_rect(src: RectI) -> RectI {
    let monitors = crate::monitors::enumerate();
    let cx = (src.left + src.right) / 2;
    let cy = (src.top + src.bottom) / 2;
    let monitor = monitors
        .iter()
        .find(|m| m.rect.contains(cx, cy))
        .or_else(|| monitors.iter().find(|m| m.primary))
        .or_else(|| monitors.first());
    let scale = monitor.map_or(1.0, |m| m.scale).max(0.5);
    let work = crate::monitors::work_area(src)
        .or_else(|| monitor.map(|m| m.rect))
        .unwrap_or(src);
    let tw = (52.0 * scale).round().max(24.0) as i32;
    let th = (12.0 * scale).round().max(6.0) as i32;
    let mx = (work.left + work.right) / 2;
    let bottom = work.bottom - (2.0 * scale).round() as i32;
    let left = (mx - tw / 2).clamp(work.left, (work.right - tw).max(work.left));
    RectI { left, top: bottom - th, right: left + tw, bottom }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_button_zone_is_the_top_right_corner() {
        let r = RectI { left: 100, top: 100, right: 1100, bottom: 700 };
        assert!(in_button_zone(r, 1080, 110, 1.0));
        assert_eq!(title_button_hint(r, 1080, 1.0), Kind::Close);
        assert_eq!(title_button_hint(r, 1000, 1.0), Kind::Minimize);
        assert!(!in_button_zone(r, 600, 110, 1.0));
        assert!(!in_button_zone(r, 1080, 300, 1.0));
        assert!(in_button_zone(r, 1080, 150, 1.5));
        assert!(!in_button_zone(r, 1080, 150, 1.0));
    }

    #[test]
    fn the_fallback_target_is_a_small_slit_at_the_bottom_of_the_monitor() {
        let src = RectI { left: 200, top: 100, right: 900, bottom: 700 };
        let t = slit_rect(src);
        assert!(t.width() > 0 && t.height() > 0);
        assert!(t.width() < src.width() && t.height() < src.height());
    }

    #[test]
    fn empty_or_gdi_frames_are_handled_correctly() {
        let mut blank = vec![0u8; 40 * 40 * 4];
        assert!(!fix_and_check_content(&mut blank, 40, 40));

        let mut gdi = vec![0u8; 40 * 40 * 4];
        for p in gdi.chunks_exact_mut(4) {
            p[0] = 32;
            p[1] = 64;
            p[2] = 96;
            p[3] = 0;
        }
        assert!(fix_and_check_content(&mut gdi, 40, 40));
        assert_eq!(gdi[3], 255);
    }
}
