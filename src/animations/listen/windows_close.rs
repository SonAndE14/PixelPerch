//! `windows-close` listener: detects closing app windows and plays the
//! configured `windows-close-<name>` animation (or does nothing when `"windows"`).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

use super::{Dedup, dispatch};
use crate::animations::engine::capture::{Snapshot, capture_window, is_app_window};
use crate::animations::engine::hooks::{give_back, mute, take_pre};
use crate::animations::engine::player::Job;
use crate::animations::registry::{Effect, Kind};
use crate::animations::state;

static ACTIVE: AtomicBool = AtomicBool::new(false);
static EFFECT: Mutex<Option<&'static dyn Effect>> = Mutex::new(None);
static DEDUP: Dedup = Dedup::new();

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

/// Called by the dock right before posting `WM_CLOSE` to `h`.
pub fn on_command(h: isize) {
    if !is_active() || DEDUP.seen_recently(h) {
        return;
    }
    let Some(effect) = current_effect() else { return };
    let hwnd = HWND(h as *mut _);
    mute(h);
    let cap = capture_window(hwnd).or_else(|| state::mark_closed_and_take_snapshot(h));
    match cap {
        Some(snapshot) => {
            let _ = state::mark_closed_and_take_snapshot(h);
            if !send_job(h, snapshot, effect) {
                give_back(h);
            }
        }
        None => give_back(h),
    }
}

/// Called on `Alt+F4` from the keyboard hook.
pub fn on_alt_f4() {
    if !is_active() {
        return;
    }
    let Some(effect) = current_effect() else { return };
    unsafe {
        let front = GetForegroundWindow();
        if !front.is_invalid() && is_app_window(front) {
            let h = front.0 as isize;
            if !DEDUP.seen_recently(h) {
                mute(h);
                let cap = capture_window(front).or_else(|| state::mark_closed_and_take_snapshot(h));
                match cap {
                    Some(snapshot) => {
                        let _ = state::mark_closed_and_take_snapshot(h);
                        if !send_job(h, snapshot, effect) {
                            give_back(h);
                        }
                    }
                    None => give_back(h),
                }
            }
        }
    }
}

/// Called on mouse-up over a standard `HTCLOSE` titlebar button.
pub fn trigger_with_snapshot(h: isize, snapshot: Snapshot) {
    let _ = state::mark_closed_and_take_snapshot(h);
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

/// Called on `EVENT_OBJECT_DESTROY`, `EVENT_OBJECT_HIDE`, or `EVENT_OBJECT_CLOAKED`.
pub fn on_event_hide_or_destroy(h: isize) {
    let tracked = state::is_tracked(h);
    let cached_snap = state::mark_closed_and_take_snapshot(h);
    if !is_active() || DEDUP.seen_recently(h) {
        return;
    }
    let Some(effect) = current_effect() else { return };
    if let Some((snapshot, hint)) = take_pre(h) {
        if hint != Some(Kind::Minimize) && !send_job(h, snapshot, effect) {
            give_back(h);
        }
        return;
    }
    if tracked
        && let Some(snapshot) = cached_snap
        && !send_job(h, snapshot, effect)
    {
        give_back(h);
    }
}

fn send_job(h: isize, snapshot: Snapshot, effect: &'static dyn Effect) -> bool {
    if !DEDUP.mark(h) {
        return false;
    }
    dispatch(Job::Exit {
        hwnd: h,
        snapshot,
        kind: Kind::Close,
        effect,
    })
}
