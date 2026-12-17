//! Where an app's button is on screen, so dock-aimed animations know where to go.
//!
//! The PixelPerch dock publishes its buttons by window handle. When Windows' own
//! taskbar is active, we keep a live cached snapshot of its `Appid:` buttons
//! refreshed asynchronously on a dedicated worker thread using a filtered
//! `UIA_ButtonControlTypeId` query (~17 ms instead of ~200 ms) so animation
//! lookups never block a frame and never cause flicker.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, TreeScope_Descendants, UIA_ButtonControlTypeId, UIA_ControlTypePropertyId,
};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowExW, FindWindowW};
use windows::core::w;

use crate::layout::RectI;

/// PixelPerch dock buttons: window handle -> screen rect (physical px).
static DOCK: Mutex<Option<HashMap<isize, RectI>>> = Mutex::new(None);

/// Cached Windows taskbar buttons + last refresh timestamp.
static TASKBAR_CACHE: Mutex<CacheState> = Mutex::new(CacheState { buttons: Vec::new(), updated: None });
static REFRESH_REQ: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());
static WORKER_STARTED: AtomicBool = AtomicBool::new(false);

struct CacheState {
    buttons: Vec<Button>,
    updated: Option<Instant>,
}

/// Replaces the PixelPerch dock's buttons; an empty map forgets them.
pub fn set_dock(spots: HashMap<isize, RectI>) {
    *DOCK.lock().unwrap_or_else(|e| e.into_inner()) = (!spots.is_empty()).then_some(spots);
}

/// Forgets the PixelPerch dock's buttons.
pub fn clear_dock() {
    set_dock(HashMap::new());
}

/// The PixelPerch dock's button for `hwnd`, if it shows one.
pub fn dock_of(hwnd: isize) -> Option<RectI> {
    let dock = DOCK.lock().unwrap_or_else(|e| e.into_inner());
    dock.as_ref()?.get(&hwnd).copied()
}

/// Ensures the background taskbar-cache worker is running and requests an
/// immediate asynchronous refresh.
pub fn warm_up() {
    if !WORKER_STARTED.swap(true, Ordering::AcqRel) {
        let _ = std::thread::Builder::new().name("anim-spots".into()).spawn(refresh_worker);
    }
    request_refresh();
}

/// Schedules an asynchronous refresh of the Windows taskbar button cache.
pub fn request_refresh() {
    if !WORKER_STARTED.load(Ordering::Acquire) {
        return;
    }
    let (lock, cv) = &REFRESH_REQ;
    let mut dirty = lock.lock().unwrap_or_else(|e| e.into_inner());
    *dirty = true;
    cv.notify_one();
}

fn refresh_worker() {
    let mut last_scan = Instant::now() - Duration::from_secs(10);
    loop {
        {
            let (lock, cv) = &REFRESH_REQ;
            let mut dirty = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*dirty {
                dirty = cv.wait(dirty).unwrap_or_else(|e| e.into_inner());
            }
            *dirty = false;
        }
        // Small coalesce gap so bursty window events scan Explorer at most once
        // every ~80 ms.
        let since = last_scan.elapsed();
        if since < Duration::from_millis(80) {
            std::thread::sleep(Duration::from_millis(80) - since);
        }
        *REFRESH_REQ.0.lock().unwrap_or_else(|e| e.into_inner()) = false;

        let buttons = taskbar_buttons();
        last_scan = Instant::now();
        let mut cache = TASKBAR_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        cache.buttons = buttons;
        cache.updated = Some(last_scan);
    }
}

/// What an app is, as Windows' taskbar names it.
#[derive(Clone, Default)]
pub struct AppKey {
    pub aumid: Option<String>,
    pub exe: Option<String>,
    pub title: String,
}

impl AppKey {
    /// The window's app, read while it is still there.
    pub fn of(hwnd: isize) -> AppKey {
        crate::taskbar::winwatch::describe(HWND(hwnd as *mut _))
            .map(|w| AppKey { aumid: w.aumid, exe: Some(w.exe).filter(|e| !e.is_empty()), title: w.title })
            .unwrap_or_default()
    }

    fn ids(&self) -> Vec<&str> {
        self.aumid.iter().chain(self.exe.iter()).map(String::as_str).collect()
    }
}

/// A button on Windows' taskbar, as UI Automation shows it.
#[derive(Clone, Debug, PartialEq)]
struct Button {
    id: String,
    name: String,
    rect: RectI,
}

/// The icon inside a button: what the sheet lands on, centered in it.
pub fn icon_rect(button: RectI) -> RectI {
    let side = ((button.width().min(button.height())) as f32 * 0.58).round().max(8.0) as i32;
    let cx = (button.left + button.right) / 2;
    let cy = (button.top + button.bottom) / 2;
    RectI { left: cx - side / 2, top: cy - side / 2, right: cx - side / 2 + side, bottom: cy - side / 2 + side }
}

fn known_appid_aliases(stem: &str) -> &'static [&'static str] {
    match stem {
        "explorer" => &["Microsoft.Windows.Explorer"],
        "notepad" => &["Microsoft.WindowsNotepad"],
        "calculatorapp" | "calc" => &["Microsoft.WindowsCalculator"],
        "mspaint" => &["Microsoft.Paint"],
        "windowsterminal" | "wt" => &["Microsoft.WindowsTerminal"],
        "chrome" => &["Chrome"],
        "brave" => &["Brave"],
        "msedge" => &["MSEdge"],
        "firefox" => &["Mozilla.Firefox"],
        "code" => &["VisualStudioCode"],
        "antigravity" => &["com.google.antigravity"],
        "systemsettings" => &["windows.immersivecontrolpanel"],
        "snippingtool" => &["Microsoft.ScreenSketch"],
        _ => &[],
    }
}

/// The best of `buttons` for `app`, nearest `near` first among equals.
fn pick(buttons: &[Button], app: &AppKey, near: RectI) -> Option<RectI> {
    let ids = app.ids();
    let stem = app
        .exe
        .as_deref()
        .and_then(|e| std::path::Path::new(e).file_stem())
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let aliases = known_appid_aliases(&stem);
    let title = app.title.trim().to_lowercase();
    let tail_segments: Vec<&str> = title
        .split(['-', '—', '|'])
        .map(str::trim)
        .filter(|s| s.chars().count() >= 4)
        .collect();

    let named = |b: &Button| -> u8 {
        let Some(id) = b.id.strip_prefix("Appid: ") else { return 0 };
        let id_low = id.to_lowercase();

        // 1. Exact AUMID or full exe path match.
        if ids.iter().any(|a| id.eq_ignore_ascii_case(a)) {
            return 5;
        }
        // 2. Exe filename or known Windows shell AppID prefix/alias.
        if !stem.is_empty() {
            if aliases.iter().any(|al| id_low.contains(&al.to_lowercase())) {
                return 4;
            }
            if id_low.ends_with(&format!("\\{stem}.exe"))
                || id_low == stem
                || id_low.ends_with(&format!(".{stem}"))
            {
                return 4;
            }
        }
        // 3. Title prefix / trailing app-name segment match against taskbar label.
        let name = b.name.to_lowercase();
        let short = title.chars().take(12).collect::<String>();
        let clean_name = name.trim_end_matches(|c: char| !c.is_alphanumeric());
        if title.chars().count() >= 6 && (name.starts_with(&short) || (!clean_name.is_empty() && title.starts_with(clean_name))) {
            return 3;
        }
        for seg in &tail_segments {
            if name.starts_with(seg) {
                return 3;
            }
        }
        // 4. Exe stem substring match in either AutomationId or accessible Name.
        if stem.chars().count() >= 4 && (name.contains(&stem) || id_low.contains(&stem)) {
            return if name.starts_with(&stem) { 3 } else { 2 };
        }
        for seg in &tail_segments {
            if name.contains(seg) {
                return 1;
            }
        }
        0
    };

    let (cx, cy) = ((near.left + near.right) as f64 / 2.0, (near.top + near.bottom) as f64 / 2.0);
    buttons
        .iter()
        .map(|b| {
            let (bx, by) = ((b.rect.left + b.rect.right) as f64 / 2.0, (b.rect.top + b.rect.bottom) as f64 / 2.0);
            (named(b), ((bx - cx).powi(2) + (by - cy).powi(2)).sqrt(), b.rect)
        })
        .filter(|(kind, _, _)| *kind > 0)
        .max_by(|a, b| a.0.cmp(&b.0).then(b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal)))
        .map(|(_, _, rect)| rect)
}

/// Estimates where a brand-new unpinned app button lands on Windows' taskbar
/// (just after the rightmost `Appid:` button on the window's monitor).
fn new_button_slot(buttons: &[Button], near: RectI) -> Option<RectI> {
    let monitors = crate::monitors::enumerate();
    let cx = (near.left + near.right) / 2;
    let cy = (near.top + near.bottom) / 2;
    let mon = monitors
        .iter()
        .find(|m| m.rect.contains(cx, cy))
        .or_else(|| monitors.iter().find(|m| m.primary))
        .or_else(|| monitors.first())?;
    let on_mon: Vec<&Button> = buttons
        .iter()
        .filter(|b| {
            let bx = (b.rect.left + b.rect.right) / 2;
            let by = (b.rect.top + b.rect.bottom) / 2;
            mon.rect.contains(bx, by)
        })
        .collect();
    let last = on_mon.into_iter().max_by_key(|b| b.rect.right)?;
    let w = last.rect.width().max(32);
    let right = (last.rect.right + w).min(mon.rect.right - 8);
    Some(RectI { left: right - w, top: last.rect.top, right, bottom: last.rect.bottom })
}

thread_local! {
    static AUTOMATION: std::cell::RefCell<Option<IUIAutomation>> = const { std::cell::RefCell::new(None) };
}

fn automation() -> Option<IUIAutomation> {
    AUTOMATION.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                if let Ok(a) = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) {
                    *slot = Some(a);
                }
            }
        }
        slot.clone()
    })
}

fn taskbar_windows() -> Vec<HWND> {
    let mut bars = Vec::new();
    unsafe {
        if let Ok(h) = FindWindowW(w!("Shell_TrayWnd"), None)
            && !h.is_invalid()
        {
            bars.push(h);
        }
        let mut last: Option<HWND> = None;
        while let Ok(h) = FindWindowExW(None, last, w!("Shell_SecondaryTrayWnd"), None) {
            if h.is_invalid() {
                break;
            }
            bars.push(h);
            last = Some(h);
        }
    }
    bars
}

fn taskbar_buttons() -> Vec<Button> {
    let Some(automation) = automation() else { return Vec::new() };
    let button_val = VARIANT::from(UIA_ButtonControlTypeId.0);
    let cond = unsafe { automation.CreatePropertyCondition(UIA_ControlTypePropertyId, &button_val) }
        .or_else(|_| unsafe { automation.CreateTrueCondition() });
    let Ok(cond) = cond else { return Vec::new() };

    let mut out = Vec::new();
    for bar in taskbar_windows() {
        let Ok(root) = (unsafe { automation.ElementFromHandle(bar) }) else { continue };
        let Ok(elements) = (unsafe { root.FindAll(TreeScope_Descendants, &cond) }) else { continue };
        let count = unsafe { elements.Length() }.unwrap_or(0);
        for i in 0..count {
            let Ok(element) = (unsafe { elements.GetElement(i) }) else { continue };
            let Ok(id) = (unsafe { element.CurrentAutomationId() }) else { continue };
            let id = String::from_utf16_lossy(&id);
            if !id.starts_with("Appid: ") {
                continue;
            }
            let Ok(rect) = (unsafe { element.CurrentBoundingRectangle() }) else { continue };
            if rect.right <= rect.left || rect.bottom <= rect.top {
                continue;
            }
            let name = unsafe { element.CurrentName() }.map(|n| String::from_utf16_lossy(&n)).unwrap_or_default();
            out.push(Button { id, name, rect: RectI { left: rect.left, top: rect.top, right: rect.right, bottom: rect.bottom } });
        }
    }
    out
}

/// Non-blocking taskbar button lookup from cache (0 ms, never causes flicker).
/// Also schedules an async refresh so the cache stays current.
pub fn taskbar_of_cached(near: RectI, app: &AppKey, allow_slot_fallback: bool) -> Option<RectI> {
    let cache = TASKBAR_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let stale = cache.updated.is_none_or(|t| t.elapsed() > Duration::from_secs(2));
    let found = pick(&cache.buttons, app, near).or_else(|| allow_slot_fallback.then(|| new_button_slot(&cache.buttons, near)).flatten());
    drop(cache);
    if stale || found.is_none() {
        request_refresh();
    }
    found
}

/// Synchronous lookup that populates the cache if empty; used for `Open` /
/// `Restore` only when cache has never been filled yet.
pub fn taskbar_of_sync(near: RectI, app: &AppKey, allow_slot_fallback: bool) -> Option<RectI> {
    if let Some(hit) = taskbar_of_cached(near, app, false) {
        return Some(hit);
    }
    let buttons = taskbar_buttons();
    let now = Instant::now();
    let found = pick(&buttons, app, near).or_else(|| allow_slot_fallback.then(|| new_button_slot(&buttons, near)).flatten());
    let mut cache = TASKBAR_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.buttons = buttons;
    cache.updated = Some(now);
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn button(id: &str, name: &str, left: i32, top: i32) -> Button {
        Button { id: format!("Appid: {id}"), name: name.into(), rect: RectI { left, top, right: left + 44, bottom: top + 48 } }
    }

    fn key(aumid: Option<&str>, exe: Option<&str>, title: &str) -> AppKey {
        AppKey { aumid: aumid.map(String::from), exe: exe.map(String::from), title: title.into() }
    }

    #[test]
    fn the_dock_map_round_trips() {
        clear_dock();
        assert_eq!(dock_of(7), None);
        let rect = RectI { left: 10, top: 20, right: 54, bottom: 68 };
        set_dock(HashMap::from([(7, rect)]));
        assert_eq!(dock_of(7), Some(rect));
        assert_eq!(dock_of(8), None);
        clear_dock();
        assert_eq!(dock_of(7), None);
    }

    #[test]
    fn the_icon_sits_inside_its_button() {
        let b = RectI { left: 1000, top: 1032, right: 1044, bottom: 1080 };
        let icon = icon_rect(b);
        assert!(icon.left >= b.left && icon.right <= b.right && icon.top >= b.top && icon.bottom <= b.bottom);
        assert!(icon.width() >= 8 && icon.width() == icon.height());
        assert_eq!((icon.left + icon.right) / 2, (b.left + b.right) / 2);
        assert_eq!((icon.top + icon.bottom) / 2, (b.top + b.bottom) / 2);
    }

    #[test]
    fn a_button_is_found_by_app_id_first() {
        let near = RectI { left: 0, top: 0, right: 1920, bottom: 1080 };
        let buttons = [
            button("Chrome", "Google Chrome anclado", 100, 1032),
            button("Brave", "Brave Browser anclado", 200, 1032),
            button("D:\\apps\\ytm-rs.exe", "ytm-rs anclado", 300, 1032),
        ];
        assert_eq!(pick(&buttons, &key(Some("Brave"), None, ""), near), Some(buttons[1].rect));
        assert_eq!(pick(&buttons, &key(None, Some("d:\\APPS\\YTM-RS.EXE"), ""), near), Some(buttons[2].rect));
    }

    #[test]
    fn explorer_and_split_titles_match_their_taskbar_buttons() {
        let near = RectI { left: 0, top: 0, right: 1920, bottom: 1080 };
        let buttons = [
            button("Microsoft.Windows.Explorer", "Explorador de archivos - 1 ventana de ejecución anclado", 785, 1032),
            button("com.google.antigravity", "Antigravity - 1 ventana de ejecución", 1181, 1032),
        ];
        assert_eq!(
            pick(&buttons, &key(None, Some("C:\\Windows\\explorer.exe"), "PixelPerch"), near),
            Some(buttons[0].rect)
        );
        assert_eq!(
            pick(&buttons, &key(None, Some("C:\\Apps\\Antigravity.exe"), "PixelPerch - Antigravity"), near),
            Some(buttons[1].rect)
        );
    }

    #[test]
    fn the_nearest_button_wins_on_several_screens() {
        let left = button("Chrome", "Google Chrome", 10, 1032);
        let right = button("Chrome", "Google Chrome", 1930, 1032);
        let buttons = [left.clone(), right.clone()];
        let app = key(Some("Chrome"), None, "");
        assert_eq!(pick(&buttons, &app, RectI { left: 0, top: 0, right: 100, bottom: 100 }), Some(left.rect));
        assert_eq!(pick(&buttons, &app, RectI { left: 1800, top: 0, right: 1920, bottom: 100 }), Some(right.rect));
    }

    #[test]
    fn nothing_is_picked_without_a_match() {
        let near = RectI { left: 0, top: 0, right: 100, bottom: 100 };
        let buttons = [button("Chrome", "Google Chrome", 100, 1032)];
        assert_eq!(pick(&buttons, &key(None, Some("C:\\apps\\unknown.exe"), ""), near), None);
        assert_eq!(pick(&[], &key(Some("Chrome"), None, ""), near), None);
    }
}
