//! `windows-open` listener: mutes and hides newly created top-level windows
//! before `ShowWindow` reveals them, captures their first painted frame via
//! `PrintWindow`, and plays the configured `windows-open-<name>` animation
//! (or stays idle when `"windows"`).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GA_ROOT, GWL_EXSTYLE, GWL_STYLE, GetAncestor, GetClassNameW, GetWindowLongPtrW, IsWindow,
    WS_CHILD, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
};
use windows::core::BOOL;

use super::{Dedup, dispatch, windows_restore};
use crate::animations::engine::capture::{is_ignored_class, is_open_candidate};
use crate::animations::engine::hooks::{give_back, mute};
use crate::animations::engine::overlay::HiddenWindow;
use crate::animations::engine::player::Job;
use crate::animations::engine::spots;
use crate::animations::registry::{Effect, Kind};

static ACTIVE: AtomicBool = AtomicBool::new(false);
static EFFECT: Mutex<Option<&'static dyn Effect>> = Mutex::new(None);
static DEDUP: Dedup = Dedup::new();
static KNOWN: Mutex<Vec<isize>> = Mutex::new(Vec::new());
static PENDING: Mutex<Vec<PendingOpen>> = Mutex::new(Vec::new());

struct PendingOpen {
    hwnd: isize,
    hidden: Option<HiddenWindow>,
    at: Instant,
}

const PENDING_TTL: Duration = Duration::from_millis(2000);

pub fn configure(effect: Option<&'static dyn Effect>) {
    let was_active = ACTIVE.load(Ordering::Acquire);
    *EFFECT.lock().unwrap_or_else(|e| e.into_inner()) = effect;
    let now_active = effect.is_some();
    ACTIVE.store(now_active, Ordering::Release);
    if now_active && !was_active {
        seed_existing_windows();
    } else if !now_active {
        KNOWN.lock().unwrap_or_else(|e| e.into_inner()).clear();
        release_all_pending();
        DEDUP.clear();
    }
}

pub fn is_active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

fn current_effect() -> Option<&'static dyn Effect> {
    *EFFECT.lock().unwrap_or_else(|e| e.into_inner())
}

fn release_all_pending() {
    let drained: Vec<PendingOpen> = {
        let mut p = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *p)
    };
    for item in drained {
        drop(item.hidden);
        give_back(item.hwnd);
    }
}

/// Drops any pending-hide entries whose `SHOW` event never arrived, ensuring
/// background helper windows are never left hidden or muted.
pub fn sweep_stale() {
    if !is_active() {
        return;
    }
    let expired: Vec<PendingOpen> = {
        let mut p = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        let mut keep = Vec::with_capacity(p.len());
        let mut stale = Vec::new();
        for item in p.drain(..) {
            if item.at.elapsed() > PENDING_TTL {
                stale.push(item);
            } else {
                keep.push(item);
            }
        }
        *p = keep;
        stale
    };
    for item in expired {
        drop(item.hidden);
        give_back(item.hwnd);
    }
}

fn seed_existing_windows() {
    unsafe extern "system" fn collect(hwnd: HWND, lp: LPARAM) -> BOOL {
        let out = unsafe { &mut *(lp.0 as *mut Vec<isize>) };
        if unsafe { is_open_candidate(hwnd) } {
            out.push(hwnd.0 as isize);
        }
        BOOL(1)
    }
    let mut existing = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM(&raw mut existing as isize));
    }
    *KNOWN.lock().unwrap_or_else(|e| e.into_inner()) = existing;
}

pub fn mark_known(h: isize) {
    if !is_active() {
        return;
    }
    let _ = remember_known(h);
}

fn remember_known(h: isize) -> bool {
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    if known.contains(&h) {
        return false;
    }
    known.push(h);
    if known.len() > 256 {
        known.remove(0);
    }
    true
}

fn is_create_candidate(hwnd: HWND) -> bool {
    unsafe {
        if hwnd.is_invalid() || !IsWindow(Some(hwnd)).as_bool() || GetAncestor(hwnd, GA_ROOT) != hwnd {
            return false;
        }
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        if (style & WS_CHILD.0) != 0 {
            return false;
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if (ex & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0)) != 0 {
            return false;
        }
        let mut name = [0u16; 64];
        let n = GetClassNameW(hwnd, &mut name).max(0) as usize;
        let class = String::from_utf16_lossy(&name[..n]);
        !is_ignored_class(&class)
    }
}

fn take_pending(h: isize) -> Option<PendingOpen> {
    let mut p = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    let i = p.iter().position(|item| item.hwnd == h)?;
    Some(p.remove(i))
}

/// Called on `EVENT_OBJECT_CREATE`: mutes DWM's open transition and sets
/// `LWA_ALPHA = 0` before `ShowWindow` can ever flash the new window.
pub fn on_create(h: isize) {
    if !is_active() {
        return;
    }
    sweep_stale();
    let hwnd = HWND(h as *mut _);
    if !is_create_candidate(hwnd) {
        return;
    }
    mute(h);
    let hidden = HiddenWindow::hide(h);
    spots::request_refresh();
    let mut p = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    p.retain(|item| item.hwnd != h);
    p.push(PendingOpen { hwnd: h, hidden, at: Instant::now() });
}

/// Called on `EVENT_OBJECT_SHOW`, `EVENT_OBJECT_UNCLOAKED`, or `EVENT_SYSTEM_FOREGROUND`.
pub fn on_show(h: isize) {
    if !is_active() || DEDUP.seen_recently(h) || windows_restore::recently_restored(h) {
        if let Some(p) = take_pending(h) {
            drop(p.hidden);
            give_back(h);
        }
        return;
    }
    let Some(effect) = current_effect() else { return };
    let hwnd = HWND(h as *mut _);

    // If the window is still cloaked during UWP/WinUI3 startup, keep our
    // pending hide active and wait for `EVENT_OBJECT_UNCLOAKED`.
    let mut cloaked = 0u32;
    unsafe {
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&raw mut cloaked).cast(), size_of::<u32>() as u32);
    }
    if cloaked != 0 {
        return;
    }

    if unsafe { !is_open_candidate(hwnd) } {
        // Not a real app window (e.g. a small popup/menu): reveal immediately.
        if let Some(p) = take_pending(h) {
            drop(p.hidden);
            give_back(h);
        }
        return;
    }

    if !remember_known(h) || !DEDUP.mark(h) {
        if let Some(p) = take_pending(h) {
            drop(p.hidden);
            give_back(h);
        }
        return;
    }

    let hidden = match take_pending(h) {
        Some(p) => {
            if let Some(ref hw) = p.hidden {
                hw.ensure_hidden();
            }
            p.hidden.or_else(|| HiddenWindow::hide(h))
        }
        None => {
            mute(h);
            HiddenWindow::hide(h)
        }
    };
    spots::request_refresh();
    crate::animations::state::observe_open(h, false);

    if !dispatch(Job::Entrance {
        hwnd: h,
        snapshot: None,
        hidden,
        kind: Kind::Open,
        effect,
    }) {
        give_back(h);
    }
}

/// Forgets `h` when hidden so single-instance/tray apps animate on re-open.
pub fn on_hide(h: isize) {
    KNOWN.lock().unwrap_or_else(|e| e.into_inner()).retain(|&w| w != h);
}

/// Forgets `h` once destroyed so a recycled handle isn't permanently ignored.
pub fn on_destroy(h: isize) {
    KNOWN.lock().unwrap_or_else(|e| e.into_inner()).retain(|&w| w != h);
    if let Some(p) = take_pending(h) {
        drop(p.hidden);
        give_back(h);
    }
}
