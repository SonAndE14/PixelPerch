//! App icons for the dock, from the shell (the same icons Windows' own
//! taskbar and Start show), cached per app.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_FAIL, HWND, LPARAM, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap1;
use windows::Win32::Graphics::Gdi::{DeleteObject, HPALETTE};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmapSource, IWICImagingFactory, WICBitmapDitherTypeNone,
    WICBitmapInterpolationModeHighQualityCubic, WICBitmapPaletteTypeMedianCut, WICBitmapUsePremultipliedAlpha,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{ExtractIconExW, IShellItem, IShellItemImageFactory, SHCreateItemFromIDList, SHCreateItemFromParsingName, SHDefExtractIconW, SIGDN_NORMALDISPLAY, SIIGBF, SIIGBF_ICONONLY, SIIGBF_THUMBNAILONLY};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, GCLP_HICON, GCLP_HICONSM, GetClassLongPtrW, HICON, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTCOLOR, LoadIconW, LoadImageW, SMTO_ABORTIFHUNG,
    SendMessageTimeoutW, WM_GETICON,
};
use windows::core::{HSTRING, Interface, PCWSTR, Result};

use crate::render::device::RenderDevice;
use crate::render::image::{icon_bitmap, upload_pbgra};

/// How a running window's own icon is named among an app's icon sources.
const WINDOW_PREFIX: &str = "window:";
/// An icon inside a file, by index: `iconfile:<index>|<path>` (what a
/// browser profile's window asks for).
const FILE_PREFIX: &str = "iconfile:";
/// How long a window gets to hand over its icon.
const WINDOW_ASK_MS: u32 = 50;
/// A window with no icon yet (an app sets it a moment after it opens) is
/// asked again this often, this many times.
const WINDOW_RETRY_MS: u64 = 2000;
const WINDOW_TRIES: u32 = 10;
/// WM_GETICON's sizes: the big one, the small one, the one Windows makes.
const ICON_SIZES: [usize; 3] = [1, 0, 2];

/// The icon source that is window `hwnd`'s own icon.
pub fn window_source(hwnd: isize) -> String {
    format!("{WINDOW_PREFIX}{hwnd}")
}

/// The icon source for icon `index` of `path` (an .exe, .dll or .ico).
pub fn file_icon_source(path: &str, index: i32) -> String {
    format!("{FILE_PREFIX}{index}|{path}")
}

/// The file and index an icon source names, if it names one.
fn file_of(source: &str) -> Option<(i32, &str)> {
    let (index, path) = source.strip_prefix(FILE_PREFIX)?.split_once('|')?;
    Some((index.parse().ok()?, path))
}

/// Icon `index` of `path`, `px` square.
fn file_icon(dev: &RenderDevice, path: &str, index: i32, px: i32) -> Result<ID2D1Bitmap1> {
    let mut icon = HICON::default();
    let side = px.max(1) as u32;
    unsafe { SHDefExtractIconW(&HSTRING::from(path), index, 0, Some(&mut icon), None, side) }.ok()?;
    if icon.is_invalid() {
        return Err(windows::core::Error::from_hresult(E_FAIL));
    }
    let bmp = icon_bitmap(dev, icon, side);
    unsafe {
        let _ = DestroyIcon(icon);
    }
    bmp
}

/// The icon source for icon `icon` that window `hwnd` set for itself: it
/// names the icon too, so one the app sets while running is drawn.
pub fn custom_source(hwnd: isize, icon: usize) -> String {
    format!("{WINDOW_PREFIX}{hwnd}:{icon}")
}

/// The window an icon source names, if it names one.
fn window_of(source: &str) -> Option<isize> {
    source.strip_prefix(WINDOW_PREFIX)?.split(':').next()?.parse().ok()
}

/// How often a window's own icon is looked at again: an app may change it.
const CUSTOM_CHECK: Duration = Duration::from_secs(2);
/// Icons are told apart at this size.
const COMPARE_PX: i32 = 32;
/// Closer than this on average, per colour channel (0-255), is the same
/// picture drawn again at another size.
const SAME_ICON_DIFF: u64 = 24;
/// Past this many windows looked at, the ones not seen lately are forgotten.
const CUSTOM_KEEP: usize = 256;

thread_local! {
    /// Per window: when its icon was last looked at, which icon it was, and
    /// whether that differs from its program's.
    static CUSTOM: RefCell<HashMap<isize, (Instant, usize, bool)>> = RefCell::new(HashMap::new());
}

/// Whether two icons' pixels (same size, PBGRA) show the same picture.
fn looks_alike(a: &[u8], b: &[u8]) -> bool {
    if a.is_empty() || a.len() != b.len() {
        return false;
    }
    let diff: u64 = a.iter().zip(b).map(|(x, y)| u64::from(x.abs_diff(*y))).sum();
    diff <= SAME_ICON_DIFF * a.len() as u64
}

/// WM_GETICON's ICON_BIG.
const ICON_BIG: usize = 1;

/// The large icon window `hwnd` set for itself (WM_SETICON), not its
/// class's. Only the large one: a 16 px icon drawn bigger would look unlike
/// the program's sharp one, and would wrongly pass for an icon of its own.
fn set_icon(hwnd: isize) -> Option<usize> {
    let h = HWND(hwnd as *mut _);
    let mut icon = 0usize;
    let sent = unsafe { SendMessageTimeoutW(h, WM_GETICON, WPARAM(ICON_BIG), LPARAM(0), SMTO_ABORTIFHUNG, WINDOW_ASK_MS, Some(&mut icon)) };
    (sent.0 != 0 && icon != 0).then_some(icon)
}

/// An icon's pixels, `px` square (PBGRA).
fn hicon_pixels(icon: HICON, px: i32) -> Result<Vec<u8>> {
    let side = px.max(1) as u32;
    unsafe {
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let src = wic.CreateBitmapFromHICON(icon)?;
        let conv = wic.CreateFormatConverter()?;
        conv.Initialize(&src, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeMedianCut)?;
        let scaler = wic.CreateBitmapScaler()?;
        scaler.Initialize(&conv, side, side, WICBitmapInterpolationModeHighQualityCubic)?;
        let mut out = vec![0u8; (side * side * 4) as usize];
        scaler.CopyPixels(std::ptr::null(), side * 4, &mut out)?;
        Ok(out)
    }
}

/// Whether `icon` is another picture than the one inside program `exe`
/// and than Windows' plain program icon.
fn differs_from_program(icon: usize, exe: &str) -> bool {
    let Ok(mine) = hicon_pixels(HICON(icon as *mut _), COMPARE_PX) else { return false };
    let program = icon_pixels(exe, COMPARE_PX).map(|(_, _, b)| b).unwrap_or_default();
    let plain = unsafe { LoadIconW(None, IDI_APPLICATION) }.ok().and_then(|i| hicon_pixels(i, COMPARE_PX).ok()).unwrap_or_default();
    !looks_alike(&mine, &program) && !looks_alike(&mine, &plain)
}

/// The icon window `hwnd` set for itself when it is not the one inside its
/// program `exe`: one picked in the app's settings, or a web app's (#63).
/// Looked at again every few seconds; compared only when it changed.
pub fn custom_window_icon(hwnd: isize, exe: &str) -> Option<usize> {
    let known = CUSTOM.with_borrow(|m| m.get(&hwnd).copied());
    if let Some((at, icon, custom)) = known
        && at.elapsed() < CUSTOM_CHECK
    {
        return custom.then_some(icon);
    }
    let icon = set_icon(hwnd);
    let custom = match (icon, known) {
        (None, _) => false,
        (Some(i), Some((_, was, custom))) if was == i => custom,
        (Some(i), _) => differs_from_program(i, exe),
    };
    CUSTOM.with_borrow_mut(|m| {
        if m.len() > CUSTOM_KEEP {
            m.retain(|_, (at, _, _)| at.elapsed() < CUSTOM_CHECK * 30);
        }
        m.insert(hwnd, (Instant::now(), icon.unwrap_or(0), custom));
    });
    icon.filter(|_| custom)
}

thread_local! {
    /// Whether each program has an icon inside it, as found.
    static HAS_ICON: RefCell<HashMap<String, bool>> = RefCell::new(HashMap::new());
}

/// Whether the program `exe` has an icon of its own inside it. Without
/// one the shell shows Windows' plain program icon, and the app's icon is
/// only on its windows (Avalonia apps, #49). Unknown programs count as
/// having one.
pub fn has_icon(exe: &str) -> bool {
    if exe.is_empty() {
        return true;
    }
    HAS_ICON.with_borrow_mut(|m| *m.entry(exe.to_ascii_lowercase()).or_insert_with(|| unsafe { ExtractIconExW(&HSTRING::from(exe), -1, None, None, 0) } > 0))
}

/// The icon window `hwnd` shows in its title bar and Alt+Tab, at most `px`.
fn window_icon(dev: &RenderDevice, hwnd: isize, px: i32) -> Result<ID2D1Bitmap1> {
    let h = HWND(hwnd as *mut _);
    let ask = |size: usize| {
        let mut icon = 0usize;
        let sent = unsafe { SendMessageTimeoutW(h, WM_GETICON, WPARAM(size), LPARAM(0), SMTO_ABORTIFHUNG, WINDOW_ASK_MS, Some(&mut icon)) };
        (sent.0 != 0 && icon != 0).then_some(icon)
    };
    let class = |which| Some(unsafe { GetClassLongPtrW(h, which) }).filter(|&i| i != 0);
    let icon = ICON_SIZES.into_iter().find_map(ask).or_else(|| class(GCLP_HICON)).or_else(|| class(GCLP_HICONSM)).ok_or_else(|| windows::core::Error::from_hresult(E_FAIL))?;
    // The icon stays the window's.
    icon_bitmap(dev, HICON(icon as *mut _), px.max(1) as u32)
}

/// Whether an app whose window had no icon is due to be asked again, after
/// `tries` and `since` the last.
fn retry_due(tries: u32, since: Duration) -> bool {
    tries < WINDOW_TRIES && since >= Duration::from_millis(WINDOW_RETRY_MS)
}

/// The icon of a pin entry, program or `shell:AppsFolder\<id>`, at least
/// `px` square.
pub fn shell_icon(dev: &RenderDevice, source: &str, px: i32) -> Result<ID2D1Bitmap1> {
    let (w, h, buf) = icon_pixels(source, px)?;
    upload_pbgra(dev, w, h, &buf)
}

/// Icon sizes Windows apps ship (the sizes Windows itself asks for at its
/// usual scales).
const STOCK_PX: [i32; 7] = [16, 20, 24, 32, 40, 48, 64];

/// The shipped icon size nearest a `dip` slot at `scale` (a tie takes the
/// larger): drawn at that size, an icon shows its own hand-made pixels
/// instead of a resampled blur (a 20 DIP slot at 125% is 25 px, a size no
/// app ships; 24 px is crisp).
pub fn native_icon_px(dip: f32, scale: f32) -> i32 {
    let want = dip * scale;
    let off = |s: i32| (s as f32 - want).abs();
    STOCK_PX.into_iter().min_by(|a, b| off(*a).total_cmp(&off(*b)).then(b.cmp(a))).unwrap_or(24)
}

/// BGRA pixels with their colour multiplied by their alpha. The shell hands
/// out both kinds without saying which; only plain alpha has a colour
/// brighter than its alpha.
fn premultiplied(px: Vec<u8>) -> Vec<u8> {
    let brightest = |p: &[u8]| p[0].max(p[1]).max(p[2]);
    if px.chunks_exact(4).all(|p| brightest(p) <= p[3]) {
        return px;
    }
    if px.chunks_exact(4).all(|p| p[3] == 0) {
        // No alpha kept at all: a solid picture.
        return px.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2], 255]).collect();
    }
    let times = |c: u8, a: u8| ((c as u32 * a as u32 + 127) / 255) as u8;
    px.chunks_exact(4).flat_map(|p| [times(p[0], p[3]), times(p[1], p[3]), times(p[2], p[3]), p[3]]).collect()
}

/// The icon as premultiplied BGRA pixels, `px` square: (width, height,
/// pixels). Our own program's comes straight from its resources (the
/// shell's icon cache can hold an old one).
pub fn icon_pixels(source: &str, px: i32) -> Result<(u32, u32, Vec<u8>)> {
    let own = std::env::current_exe().map(|p| p.to_string_lossy().eq_ignore_ascii_case(source)).unwrap_or(false);
    let side = px.max(1) as u32;
    let wic: IWICImagingFactory = unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)? };
    let (w, h, buf) = if own { own_icon(&wic, px)? } else { shell_pixels(&wic, source, px, SIIGBF_ICONONLY)? };
    resized(&wic, (w, h, buf), side)
}

/// Pixels made `side` square, smoothly (as they are when they already are).
fn resized(wic: &IWICImagingFactory, (w, h, buf): (u32, u32, Vec<u8>), side: u32) -> Result<(u32, u32, Vec<u8>)> {
    if (w, h) == (side, side) {
        return Ok((w, h, buf));
    }
    unsafe {
        let src = wic.CreateBitmapFromMemory(w, h, &GUID_WICPixelFormat32bppPBGRA, w * 4, &buf)?;
        let scaler = wic.CreateBitmapScaler()?;
        scaler.Initialize(&src, side, side, WICBitmapInterpolationModeHighQualityCubic)?;
        let mut out = vec![0u8; (side * side * 4) as usize];
        scaler.CopyPixels(std::ptr::null(), side * 4, &mut out)?;
        Ok((side, side, out))
    }
}

/// How far apart two same-size icons' outlines are: the mean difference of
/// their alpha, 0 to 255.
fn shape_distance(a: &[u8], b: &[u8]) -> f32 {
    let n = (a.len() / 4).max(1) as f32;
    a.chunks_exact(4).zip(b.chunks_exact(4)).map(|(x, y)| (x[3] as i32 - y[3] as i32).unsigned_abs()).sum::<u32>() as f32 / n
}

/// Outlines this close are the same drawing at another size; apps that
/// ship another drawing for large sizes (DBeaver: the whole beaver, small
/// it is a head in a ring) are much further apart.
const SAME_SHAPE: f32 = 20.0;

/// The icon at `large` px for the dock's zoom: the largest size the app
/// ships that is the drawing shown at `small` px, else that drawing made
/// larger, so the icon doesn't change under the pointer.
pub fn zoom_pixels(source: &str, small: i32, large: i32) -> Result<(u32, u32, Vec<u8>)> {
    let wic: IWICImagingFactory = unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)? };
    let base = icon_pixels(source, small)?;
    let mut sizes = vec![large];
    sizes.extend(STOCK_PX.into_iter().rev().filter(|p| *p > small && *p < large));
    for px in sizes {
        let Ok(big) = icon_pixels(source, px) else { continue };
        let down = resized(&wic, (big.0, big.1, big.2.clone()), base.0)?;
        if shape_distance(&base.2, &down.2) <= SAME_SHAPE {
            return resized(&wic, big, large.max(1) as u32);
        }
    }
    resized(&wic, base, large.max(1) as u32)
}

/// Windows' picture of what is in a file (a video's, a document's first
/// page), at most `px` square. Fails for files it has none of.
pub fn thumbnail_pixels(path: &str, px: i32) -> Result<(u32, u32, Vec<u8>)> {
    let wic: IWICImagingFactory = unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)? };
    shell_pixels(&wic, path, px, SIIGBF_THUMBNAILONLY)
}

/// Our own program's icon, as premultiplied pixels.
fn own_icon(wic: &IWICImagingFactory, px: i32) -> Result<(u32, u32, Vec<u8>)> {
    unsafe {
        let h = LoadImageW(Some(GetModuleHandleW(None)?.into()), PCWSTR(1 as _), IMAGE_ICON, px, px, LR_DEFAULTCOLOR)?;
        let icon = HICON(h.0);
        let bmp = wic.CreateBitmapFromHICON(icon);
        let _ = DestroyIcon(icon);
        let conv = wic.CreateFormatConverter()?;
        conv.Initialize(&bmp?, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeMedianCut)?;
        pixels_of(&conv.cast()?)
    }
}

/// Converts a borrowed `HICON` into a crisp, premultiplied `px`-square D2D bitmap.
pub(super) fn hicon_bitmap(dev: &RenderDevice, icon: HICON, px: i32) -> Result<ID2D1Bitmap1> {
    let side = px.max(1) as u32;
    unsafe {
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let src = wic.CreateBitmapFromHICON(icon)?;
        let conv = wic.CreateFormatConverter()?;
        conv.Initialize(&src, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeMedianCut)?;
        let (w, h, buf) = pixels_of(&conv.cast()?)?;
        let (w, h, buf) = resized(&wic, (w, h, premultiplied(buf)), side)?;
        upload_pbgra(dev, w, h, &buf)
    }
}

/// Decodes an image file (`.png`, `.jpg`, etc.) into a `px`-square D2D bitmap.
pub(super) fn image_file_bitmap(dev: &RenderDevice, path: &str, px: i32) -> Result<ID2D1Bitmap1> {
    let side = px.max(1) as u32;
    // An icon is small; anything larger isn't one and would hold up the menu.
    const MOST: u64 = 4 << 20;
    let fail = || windows::core::Error::from_hresult(E_FAIL);
    if std::fs::metadata(path).map_err(|_| fail())?.len() > MOST {
        return Err(fail());
    }
    let bytes = std::fs::read(path).map_err(|_| fail())?;
    let (w, h, buf) = crate::render::image::decode_pixels(&bytes, side)?;
    let wic: IWICImagingFactory = unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)? };
    let (w, h, buf) = resized(&wic, (w, h, buf), side)?;
    upload_pbgra(dev, w, h, &buf)
}

/// Loads the shell icon for a serialized PIDL using `IShellItemImageFactory`.
pub(super) fn pidl_icon(dev: &RenderDevice, pidl: &[u8], px: i32) -> Result<ID2D1Bitmap1> {
    let side = px.max(1) as u32;
    let mut aligned = vec![0u16; pidl.len() / 2 + 2];
    unsafe { std::ptr::copy_nonoverlapping(pidl.as_ptr(), aligned.as_mut_ptr().cast::<u8>(), pidl.len()) };
    let factory: IShellItemImageFactory = unsafe { SHCreateItemFromIDList(aligned.as_ptr().cast::<ITEMIDLIST>()) }?;
    let wic: IWICImagingFactory = unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)? };
    let (w, h, buf) = factory_pixels(&wic, &factory, px, SIIGBF_ICONONLY)?;
    let (w, h, buf) = resized(&wic, (w, h, buf), side)?;
    upload_pbgra(dev, w, h, &buf)
}

/// The shell's icon, asked for at exactly `px` (the app's own image of that
/// size when it has one), as premultiplied pixels.
fn shell_pixels(wic: &IWICImagingFactory, source: &str, px: i32, what: SIIGBF) -> Result<(u32, u32, Vec<u8>)> {
    let factory: IShellItemImageFactory = unsafe { SHCreateItemFromParsingName(&HSTRING::from(source), None)? };
    factory_pixels(wic, &factory, px, what)
}

fn factory_pixels(wic: &IWICImagingFactory, factory: &IShellItemImageFactory, px: i32, what: SIIGBF) -> Result<(u32, u32, Vec<u8>)> {
    unsafe {
        let hbm = factory.GetImage(SIZE { cx: px, cy: px }, what)?;
        // The bytes exactly as the shell made them.
        let bmp = wic.CreateBitmapFromHBITMAP(hbm, HPALETTE::default(), WICBitmapUsePremultipliedAlpha);
        let _ = DeleteObject(hbm.into());
        let conv = wic.CreateFormatConverter()?;
        conv.Initialize(&bmp?, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeMedianCut)?;
        let (w, h, buf) = pixels_of(&conv.cast()?)?;
        Ok((w, h, premultiplied(buf)))
    }
}

fn pixels_of(src: &IWICBitmapSource) -> Result<(u32, u32, Vec<u8>)> {
    let (mut w, mut h) = (0u32, 0u32);
    unsafe {
        src.GetSize(&mut w, &mut h)?;
        let mut buf = vec![0u8; (w * h * 4) as usize];
        src.CopyPixels(std::ptr::null(), w * 4, &mut buf)?;
        Ok((w, h, buf))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 32-bit top-down BMP of premultiplied BGRA pixels, to look at.
    fn save_bmp(path: &std::path::Path, w: u32, h: u32, px: &[u8]) {
        let mut f = Vec::new();
        let size = 54 + px.len() as u32;
        f.extend(b"BM");
        f.extend(size.to_le_bytes());
        f.extend([0u8; 4]);
        f.extend(54u32.to_le_bytes());
        f.extend(40u32.to_le_bytes());
        f.extend((w as i32).to_le_bytes());
        f.extend((-(h as i32)).to_le_bytes());
        f.extend(1u16.to_le_bytes());
        f.extend(32u16.to_le_bytes());
        f.extend([0u8; 24]);
        // On white, so it reads as on screen.
        f.extend(px.chunks_exact(4).flat_map(|p| {
            let on_white = |c: u8| (c as u32 + 255 - p[3] as u32).min(255) as u8;
            [on_white(p[0]), on_white(p[1]), on_white(p[2]), 255]
        }));
        std::fs::write(path, f).unwrap();
    }

    /// Every pin's and open window's icon at the dock's size and at the
    /// size it zooms to on hover: the zoom must be the same drawing.
    #[test]
    #[ignore]
    fn audit_icon_sizes_match() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        }
        let out = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(".tmp").join("icons");
        let _ = std::fs::create_dir_all(&out);
        let mut sources: Vec<String> = super::super::pins::import_windows_pins();
        for w in super::super::winwatch::enum_tasks() {
            if !sources.contains(&w.exe) {
                sources.push(w.exe.clone());
            }
        }
        let wic: IWICImagingFactory = unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).unwrap() };
        for src in &sources {
            let name: String = src.rsplit(['\\', '!']).next().unwrap_or_default().chars().filter(|c| c.is_alphanumeric()).collect();
            let (Ok(small), Ok(large)) = (icon_pixels(src, 24), icon_pixels(src, 48)) else {
                println!("?? {src}: no icon");
                continue;
            };
            save_bmp(&out.join(format!("{name}_24.bmp")), small.0, small.1, &small.2);
            save_bmp(&out.join(format!("{name}_48.bmp")), large.0, large.1, &large.2);
            let down = unsafe {
                let b = wic.CreateBitmapFromMemory(48, 48, &GUID_WICPixelFormat32bppPBGRA, 48 * 4, &large.2).unwrap();
                let sc = wic.CreateBitmapScaler().unwrap();
                sc.Initialize(&b, 24, 24, WICBitmapInterpolationModeHighQualityCubic).unwrap();
                let mut v = vec![0u8; 24 * 24 * 4];
                sc.CopyPixels(std::ptr::null(), 24 * 4, &mut v).unwrap();
                v
            };
            let diff = small.2.iter().zip(&down).map(|(a, b)| (*a as i32 - *b as i32).unsigned_abs()).sum::<u32>() as f32 / small.2.len() as f32;
            let shape = shape_distance(&small.2, &down);
            let zoom = zoom_pixels(src, 24, 48).unwrap();
            save_bmp(&out.join(format!("{name}_zoom.bmp")), zoom.0, zoom.1, &zoom.2);
            let zoom_down = resized(&wic, zoom, 24).unwrap();
            let after = shape_distance(&small.2, &zoom_down.2);
            println!("{} shape: shipped 48 px {shape:5.1}, zoom {after:5.1} (colour {diff:5.1}) {src}", if after > SAME_SHAPE { "!!" } else { "OK" });
        }
    }

    #[test]
    fn outlines_are_compared_by_their_alpha() {
        let px = |alphas: &[u8]| alphas.iter().flat_map(|a| [9, 9, 9, *a]).collect::<Vec<u8>>();
        assert_eq!(shape_distance(&px(&[255, 0, 255, 0]), &px(&[255, 0, 255, 0])), 0.0);
        assert_eq!(shape_distance(&px(&[255, 0, 255, 0]), &px(&[0, 255, 255, 0])), 127.5);
        assert!(shape_distance(&px(&[200, 0, 0, 0]), &px(&[210, 0, 0, 0])) <= SAME_SHAPE, "a little apart is the same drawing");
    }

    #[test]
    fn a_file_source_names_its_file_and_index() {
        assert_eq!(file_of(&file_icon_source(r"C:\Windows\explorer.exe", -3)), Some((-3, r"C:\Windows\explorer.exe")));
        assert_eq!(file_of(r"C:\x.exe"), None);
        assert_eq!(file_of("iconfile:x|a"), None);
    }

    #[test]
    fn a_window_source_names_its_window() {
        assert_eq!(window_of(&window_source(0x1234)), Some(0x1234));
        // A custom icon's source also says which icon, so a new one is drawn.
        assert_eq!(window_of(&custom_source(0x1234, 0x99)), Some(0x1234));
        assert_ne!(custom_source(0x1234, 0x99), custom_source(0x1234, 0x98));
        assert_eq!(window_of(r"C:\x.exe"), None);
        assert_eq!(window_of("window:x"), None);
    }

    #[test]
    fn the_same_icon_at_another_size_looks_alike_and_another_does_not() {
        let white = [255u8; 64];
        let near: Vec<u8> = white.iter().map(|v| v - 10).collect();
        let black = [0u8; 64];
        assert!(looks_alike(&white, &white));
        assert!(looks_alike(&white, &near), "resampled: a little off");
        assert!(!looks_alike(&white, &black), "another picture");
        assert!(!looks_alike(&white, &white[..32]), "another size");
        assert!(!looks_alike(&[], &[]), "nothing to compare");
    }

    #[test]
    fn a_program_with_no_icon_inside_is_told_apart() {
        let sys = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        assert!(has_icon(&format!(r"{sys}\explorer.exe")));
        assert!(!has_icon(&format!(r"{sys}\System32\kernel32.dll")));
        assert!(has_icon(""), "unknown: left to the shell");
    }

    #[test]
    fn a_missing_window_icon_is_asked_again_for_a_while() {
        assert!(retry_due(0, Duration::from_millis(WINDOW_RETRY_MS)));
        assert!(!retry_due(0, Duration::from_millis(WINDOW_RETRY_MS - 1)));
        assert!(!retry_due(WINDOW_TRIES, Duration::from_secs(60)), "then it gives up");
    }

    #[test]
    fn icons_use_the_stock_size_nearest_their_slot() {
        // A 20 DIP slot: 20 px at 100%, 24 px (not 25) at 125%, 32 at 150%.
        assert_eq!((native_icon_px(20.0, 1.0), native_icon_px(20.0, 1.25), native_icon_px(20.0, 1.5)), (20, 24, 32));
        assert_eq!((native_icon_px(20.0, 2.0), native_icon_px(16.0, 1.25)), (40, 20));
    }

    /// Live check (run with --ignored): icons come back exactly the size
    /// asked for, after our downscale.
    #[test]
    #[ignore]
    fn live_pin_icons_are_the_slot_size() {
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        for e in super::super::pins::import_windows_pins() {
            let (w, h, px) = icon_pixels(&e, 24).expect("icon");
            assert_eq!((w, h, px.len()), (24, 24, 24 * 24 * 4));
        }
    }

    /// Live check (run with --ignored): how many open windows count as
    /// showing an icon of their own (#63). Prints counts only.
    #[test]
    #[ignore]
    fn live_custom_window_icons_are_rare() {
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let all = super::super::winwatch::enum_tasks();
        let named = |w: &&super::super::tasks::TaskWindow| w.aumid.as_deref().is_some_and(|a| !super::super::tasks::is_web_app(a));
        let looked: Vec<_> = all.iter().filter(|w| has_icon(&w.exe) && !named(w)).collect();
        let custom = looked.iter().filter(|w| custom_window_icon(w.hwnd, &w.exe).is_some()).count();
        let web = looked.iter().filter(|w| w.aumid.as_deref().is_some_and(|a| a.contains("_crx_"))).count();
        println!("windows {} looked at {} custom {} web apps {}", all.len(), looked.len(), custom, web);
    }

    #[test]
    fn icons_with_plain_alpha_get_soft_edges() {
        // White at half strength, beside a solid red pixel.
        let straight = vec![255, 255, 255, 128, 0, 0, 255, 255];
        assert_eq!(premultiplied(straight), vec![128, 128, 128, 128, 0, 0, 255, 255]);
        // Already multiplied: left alone.
        let done = vec![128, 128, 128, 128, 0, 0, 255, 255];
        assert_eq!(premultiplied(done.clone()), done);
        // No alpha at all: a solid picture.
        assert_eq!(premultiplied(vec![9, 8, 7, 0, 0, 0, 0, 0]), vec![9, 8, 7, 255, 0, 0, 0, 255]);
        // An empty picture stays empty.
        assert_eq!(premultiplied(vec![0; 8]), vec![0; 8]);
    }

    /// Live check (run with --ignored): no pin's icon has a pixel brighter
    /// than its alpha (those show as a hard, jagged outline).
    #[test]
    #[ignore]
    fn live_pin_icons_have_soft_edges() {
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        for (i, e) in super::super::pins::import_windows_pins().iter().enumerate() {
            let (_, _, b) = icon_pixels(e, 24).expect("icon");
            let over = b.chunks_exact(4).filter(|p| p[0].max(p[1]).max(p[2]) > p[3]).count();
            assert_eq!(over, 0, "pin {i}");
        }
    }

    /// Live check on this PC (run with --ignored): how many of the pins'
    /// icons load, and how colourful they are. Counts only.
    #[test]
    #[ignore]
    fn live_pin_icons_load() {
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let pins = super::super::pins::import_windows_pins();
        for (i, e) in pins.iter().enumerate() {
            match icon_pixels(e, 30) {
                Ok((w, h, px)) => {
                    let opaque = px.chunks_exact(4).filter(|p| p[3] > 0x80).count();
                    let grey = px.chunks_exact(4).filter(|p| p[3] > 0x80 && p[0].abs_diff(p[1]) < 12 && p[1].abs_diff(p[2]) < 12).count();
                    println!("pin {i}: {w}x{h}, opaque {opaque}, grey {grey}");
                }
                Err(err) => println!("pin {i}: failed {:?}", err.code()),
            }
        }
    }
}

/// Whether the shell can still find an entry (an uninstalled app's pin
/// can't be found).
pub fn opens(entry: &str) -> bool {
    let item: Result<IShellItem> = unsafe { SHCreateItemFromParsingName(&HSTRING::from(entry), None) };
    item.is_ok()
}

/// An app's name as Start shows it.
pub fn shell_name(source: &str) -> Option<String> {
    unsafe {
        let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(source), None).ok()?;
        let p = item.GetDisplayName(SIGDN_NORMALDISPLAY).ok()?;
        let s = p.to_string().ok();
        windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
        s.filter(|s| !s.is_empty())
    }
}

/// Icons by app (group key) and size; a failed lookup is remembered too.
#[derive(Default)]
pub struct IconCache {
    /// With the sources it came from: other sources (a new custom icon)
    /// look it up again.
    map: HashMap<(String, i32), (Vec<String>, Option<ID2D1Bitmap1>)>,
    /// Apps whose window had no icon yet: when it was last asked, and how
    /// often before.
    waiting: HashMap<(String, i32), (Instant, u32)>,
}

impl IconCache {
    /// The icon for `key`, from the first of `sources` that has one.
    pub fn get(&mut self, dev: &RenderDevice, key: &str, sources: &[String], px: i32) -> Option<ID2D1Bitmap1> {
        let k = (key.to_string(), px);
        if let Some((was, v)) = self.map.get(&k)
            && was.as_slice() == sources
        {
            let again = self.waiting.get(&k).is_some_and(|&(at, tries)| retry_due(tries, at.elapsed()));
            if !again {
                return v.clone();
            }
        }
        let mut no_window_icon = false;
        let bmp = sources.iter().filter(|s| !s.is_empty()).find_map(|s| match window_of(s) {
            Some(h) => {
                let icon = window_icon(dev, h, px).ok();
                no_window_icon = icon.is_none();
                icon
            }
            None => match file_of(s) {
                Some((index, path)) => file_icon(dev, path, index, px).ok(),
                None => shell_icon(dev, s, px).ok(),
            },
        });
        if no_window_icon {
            let tries = self.waiting.get(&k).map_or(0, |&(_, t)| t + 1);
            self.waiting.insert(k.clone(), (Instant::now(), tries));
        } else {
            self.waiting.remove(&k);
        }
        self.map.insert(k, (sources.to_vec(), bmp.clone()));
        bmp
    }

    /// The icon for `key` at `large` px, for the dock's zoom: the drawing it
    /// has at `small` px (see `zoom_pixels`).
    pub fn get_zoom(&mut self, dev: &RenderDevice, key: &str, sources: &[String], small: i32, large: i32) -> Option<ID2D1Bitmap1> {
        let k = (format!("zoom:{key}"), large);
        if let Some((was, v)) = self.map.get(&k)
            && was.as_slice() == sources
        {
            return v.clone();
        }
        // Only the shell's icons come in sizes of their own; a window's
        // icon, the other kinds, are what `get` gives.
        let first = sources.iter().find(|s| !s.is_empty())?;
        if window_of(first).is_some() || file_of(first).is_some() {
            return self.get(dev, key, sources, large);
        }
        match zoom_pixels(first, small, large).and_then(|(w, h, px)| upload_pbgra(dev, w, h, &px)) {
            Ok(bmp) => {
                self.map.insert(k, (sources.to_vec(), Some(bmp.clone())));
                Some(bmp)
            }
            Err(_) => self.get(dev, key, sources, large),
        }
    }

    /// Forgets every icon (the device or the pins changed).
    pub fn clear(&mut self) {
        self.map.clear();
        self.waiting.clear();
    }
}
