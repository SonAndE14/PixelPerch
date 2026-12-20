//! `windows-minimize` listener: detects minimizing app windows and plays the
//! configured `windows-minimize-<name>` animation (or does nothing when `"windows"`).
//!
//! Also caches minimized snapshots so `windows-restore` can start restoring
//! instantaneously on frame 0.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

use super::{Dedup, dispatch, windows_restore};
use crate::animations::engine::capture::{Snapshot, capture_window, is_app_window};
use crate::animations::engine::hooks::{give_back, mute, remember_pre, take_pre};
use crate::animations::engine::player::Job;
use crate::animations::registry::{Effect, Kind};
use crate::animations::state;

static ACTIVE: AtomicBool = AtomicBool::new(false);
static EFFECT: Mutex<Option<&'static dyn Effect>> = Mutex::new(None);
static DEDUP: Dedup = Dedup::new();
static MINIMIZED_CACHE: Mutex<Vec<(isize, Snapshot)>> = Mutex::new(Vec::new());

pub fn configure(effect: Option<&'static dyn Effect>) {
    *EFFECT.lock().unwrap_or_else(|e| e.into_inner()) = effect;
    let on = effect.is_some();
    ACTIVE.store(on, Ordering::Release);
    if !on {
        DEDUP.clear();
    }
}

pub fn is_active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

fn current_effect() -> Option<&'static dyn Effect> {
    *EFFECT.lock().unwrap_or_else(|e| e.into_inner())
}

fn cache_minimized(h: isize, snapshot: Snapshot) {
    state::mark_minimized(h, Some(snapshot.rect));
    if !windows_restore::is_active() {
        return;
    }
    let mut cache = MINIMIZED_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.retain(|(w, _)| *w != h);
    cache.push((h, snapshot));
    if cache.len() > 16 {
        cache.remove(0);
    }
}

pub fn cache_snapshot(h: isize, snapshot: Snapshot) {
    cache_minimized(h, snapshot);
}

pub fn take_cached(h: isize) -> Option<Snapshot> {
    let mut cache = MINIMIZED_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let i = cache.iter().position(|(w, _)| *w == h)?;
    Some(cache.remove(i).1)
}

pub fn forget_cached(h: isize) {
    MINIMIZED_CACHE.lock().unwrap_or_else(|e| e.into_inner()).retain(|(w, _)| *w != h);
}

/// Called by the dock right before `ShowWindow(SW_MINIMIZE)`.
pub fn on_command(h: isize) {
    let want_min = is_active();
    let want_restore = windows_restore::is_active();
    if (!want_min && !want_restore) || DEDUP.seen_recently(h) {
        return;
    }
    let hwnd = HWND(h as *mut _);
    if want_min {
        mute(h);
    }
    match capture_window(hwnd) {
        Some(snapshot) => {
            cache_minimized(h, snapshot.clone());
            if want_min {
                let Some(effect) = current_effect() else {
                    give_back(h);
                    return;
                };
                if !send_job(h, snapshot, effect) {
                    give_back(h);
                }
            }
        }
        None => {
            if want_min {
                give_back(h);
            }
        }
    }
}

/// Called when clicking on a taskbar/dock button (Windows' taskbar minimizes
/// the foreground window on mouse release).
pub fn on_taskbar_press() {
    remember_foreground(true);
}

/// Called on `Win+Down`: saves a snapshot in `PRE` and lets `EVENT_SYSTEM_MINIMIZESTART`
/// confirm it actually minimized (since `Win+Down` on a maximized window
/// un-maximizes instead of minimizing).
pub fn on_win_down() {
    remember_foreground(false);
}

/// Called on `Win+M`.
pub fn on_win_m() {
    remember_foreground(true);
}

fn remember_foreground(mute_now: bool) {
    if !is_active() && !windows_restore::is_active() {
        return;
    }
    unsafe {
        let front = GetForegroundWindow();
        if !front.is_invalid() && is_app_window(front) {
            let h = front.0 as isize;
            if let Some(snapshot) = capture_window(front) {
                if mute_now && is_active() {
                    mute(h);
                }
                remember_pre(h, snapshot, Some(Kind::Minimize));
            }
        }
    }
}

/// Called on mouse-up over a standard `HTMINBUTTON`.
pub fn trigger_with_snapshot(h: isize, snapshot: Snapshot) {
    cache_minimized(h, snapshot.clone());
    if !is_active() {
        give_back(h);
        return;
    }
    let Some(effect) = current_effect() else {
        give_back(h);
        return;
    };
    if !send_job(h, snapshot, effect) {
        give_back(h);
    }
}

/// Called on `EVENT_SYSTEM_MINIMIZESTART`.
pub fn on_event_minimize(h: isize) {
    let want_min = is_active();
    let want_restore = windows_restore::is_active();
    if (!want_min && !want_restore) || DEDUP.seen_recently(h) {
        return;
    }
    let hwnd = HWND(h as *mut _);
    let snap = if unsafe { is_app_window(hwnd) } {
        capture_window(hwnd)
    } else {
        take_pre(h).map(|(s, _)| s)
    };
    let Some(snapshot) = snap else { return };
    cache_minimized(h, snapshot.clone());
    if want_min {
        let Some(effect) = current_effect() else { return };
        mute(h);
        if !send_job(h, snapshot, effect) {
            give_back(h);
        }
    }
}

pub fn clear_dedup() {
    DEDUP.clear();
}

fn send_job(h: isize, snapshot: Snapshot, effect: &'static dyn Effect) -> bool {
    if !DEDUP.mark(h) {
        return false;
    }
    windows_restore::clear_dedup();
    dispatch(Job::Exit {
        hwnd: h,
        snapshot,
        kind: Kind::Minimize,
        effect,
    })
}
