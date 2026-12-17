//! The click-through layered overlay window and safe entrance window hider.

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP, HDC, HGDIOBJ, ReleaseDC, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GWL_EXSTYLE, GetLayeredWindowAttributes, GetWindowLongPtrW,
    HWND_BOTTOM, HWND_NOTOPMOST, HWND_TOPMOST, IsWindow, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, RegisterClassExW,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE, SetLayeredWindowAttributes,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, ULW_ALPHA, UpdateLayeredWindow, WNDCLASSEXW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use crate::layout::RectI;

pub const OVERLAY_CLASS: PCWSTR = w!("PixelPerchAnim");

/// RAII guard that temporarily sets `WS_EX_LAYERED` + `LWA_ALPHA = 0` on a
/// third-party window during an entrance animation (`Open` / `Restore`) so the
/// real window stays invisible until the overlay finishes animating it in.
/// Automatically restores the original extended style and opacity on drop.
pub struct HiddenWindow {
    hwnd: isize,
    orig_ex: isize,
    was_layered: bool,
    orig_key: COLORREF,
    orig_alpha: u8,
    orig_flags: LAYERED_WINDOW_ATTRIBUTES_FLAGS,
}

impl HiddenWindow {
    /// Tries to hide `hwnd` via `LWA_ALPHA = 0`, preserving any existing
    /// `WS_EX_LAYERED` attributes if the window already uses `SetLayeredWindowAttributes`.
    pub fn hide(hwnd: isize) -> Option<HiddenWindow> {
        let w = HWND(hwnd as *mut _);
        unsafe {
            if w.is_invalid() || !IsWindow(Some(w)).as_bool() {
                return None;
            }
            let ex = GetWindowLongPtrW(w, GWL_EXSTYLE);
            let was_layered = (ex & WS_EX_LAYERED.0 as isize) != 0;
            let mut orig_key = COLORREF(0);
            let mut orig_alpha = 255u8;
            let mut orig_flags = LWA_ALPHA;

            if was_layered {
                if GetLayeredWindowAttributes(w, Some(&mut orig_key), Some(&mut orig_alpha), Some(&mut orig_flags)).is_err() {
                    return None;
                }
            } else {
                let _ = SetWindowLongPtrW(w, GWL_EXSTYLE, ex | WS_EX_LAYERED.0 as isize);
                if (GetWindowLongPtrW(w, GWL_EXSTYLE) & WS_EX_LAYERED.0 as isize) == 0 {
                    return None;
                }
            }

            if SetLayeredWindowAttributes(w, COLORREF(0), 0, LWA_ALPHA).is_err() {
                if !was_layered {
                    let _ = SetWindowLongPtrW(w, GWL_EXSTYLE, ex);
                }
                return None;
            }
            Some(HiddenWindow { hwnd, orig_ex: ex, was_layered, orig_key, orig_alpha, orig_flags })
        }
    }

    /// Re-asserts `LWA_ALPHA = 0` in case `ShowWindow` initialization reset it.
    pub fn ensure_hidden(&self) {
        let w = HWND(self.hwnd as *mut _);
        unsafe {
            if !w.is_invalid() && IsWindow(Some(w)).as_bool() {
                let ex = GetWindowLongPtrW(w, GWL_EXSTYLE);
                if (ex & WS_EX_LAYERED.0 as isize) == 0 {
                    let _ = SetWindowLongPtrW(w, GWL_EXSTYLE, ex | WS_EX_LAYERED.0 as isize);
                }
                let _ = SetLayeredWindowAttributes(w, COLORREF(0), 0, LWA_ALPHA);
            }
        }
    }

    pub fn reveal(self) {
        drop(self);
    }
}

impl Drop for HiddenWindow {
    fn drop(&mut self) {
        let w = HWND(self.hwnd as *mut _);
        unsafe {
            if !w.is_invalid() && IsWindow(Some(w)).as_bool() {
                if self.was_layered {
                    let _ = SetLayeredWindowAttributes(w, self.orig_key, self.orig_alpha, self.orig_flags);
                } else {
                    let _ = SetLayeredWindowAttributes(w, COLORREF(0), 255, LWA_ALPHA);
                    let _ = SetWindowLongPtrW(w, GWL_EXSTYLE, self.orig_ex);
                }
            }
        }
    }
}

/// The click-through layered window animations render into.
pub struct Overlay {
    hwnd: HWND,
    canvas: Canvas,
}

impl Overlay {
    pub fn new() -> Result<Overlay, String> {
        unsafe {
            let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(overlay_wndproc),
                hInstance: instance.into(),
                lpszClassName: OVERLAY_CLASS,
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                OVERLAY_CLASS,
                w!(""),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .map_err(|e| format!("animation overlay: {e}"))?;
            Ok(Overlay { hwnd, canvas: Canvas::default() })
        }
    }

    pub fn show(&mut self, behind: bool) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            if behind {
                let _ = SetWindowPos(self.hwnd, Some(HWND_NOTOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_BOTTOM),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            } else {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
        }
    }

    pub fn draw(&mut self, rect: RectI, px: &[u8]) {
        self.canvas.draw(self.hwnd, rect, px);
    }

    pub fn hide(&mut self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

unsafe extern "system" fn overlay_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

#[derive(Default)]
struct Canvas {
    screen: HDC,
    dc: HDC,
    bmp: Option<HBITMAP>,
    old: HGDIOBJ,
    bits: *mut core::ffi::c_void,
    size: (i32, i32),
}

impl Canvas {
    fn draw(&mut self, hwnd: HWND, rect: RectI, px: &[u8]) {
        let (w, h) = (rect.width(), rect.height());
        if w <= 0 || h <= 0 {
            return;
        }
        unsafe {
            if self.screen.is_invalid() {
                self.screen = GetDC(None);
                self.dc = CreateCompatibleDC(Some(self.screen));
            }
            if self.dc.is_invalid() {
                return;
            }
            if self.size != (w, h) {
                if let Some(bmp) = self.bmp.take() {
                    SelectObject(self.dc, self.old);
                    let _ = DeleteObject(bmp.into());
                }
                let info = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: w,
                        biHeight: -h,
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut bits = std::ptr::null_mut();
                match CreateDIBSection(Some(self.dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                    Ok(bmp) => {
                        self.old = SelectObject(self.dc, bmp.into());
                        self.bmp = Some(bmp);
                        self.bits = bits;
                        self.size = (w, h);
                    }
                    Err(_) => return,
                }
            }
            let n = (w as usize * h as usize * 4).min(px.len());
            if self.bits.is_null() || n == 0 {
                return;
            }
            std::ptr::copy_nonoverlapping(px.as_ptr(), self.bits.cast::<u8>(), n);
            let dst = POINT { x: rect.left, y: rect.top };
            let size = SIZE { cx: w, cy: h };
            let src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let _ = UpdateLayeredWindow(
                hwnd,
                None,
                Some(&dst as *const POINT),
                Some(&size as *const SIZE),
                Some(self.dc),
                Some(&src as *const POINT),
                COLORREF(0),
                Some(&blend as *const BLENDFUNCTION),
                ULW_ALPHA,
            );
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            if let Some(bmp) = self.bmp.take() {
                SelectObject(self.dc, self.old);
                let _ = DeleteObject(bmp.into());
            }
            if !self.dc.is_invalid() {
                let _ = DeleteDC(self.dc);
            }
            if !self.screen.is_invalid() {
                ReleaseDC(None, self.screen);
            }
        }
    }
}
