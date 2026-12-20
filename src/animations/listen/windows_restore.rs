//! `windows-restore` listener: detects minimized windows returning and plays
//! the configured `windows-restore-<name>` animation (or mirrors minimize when
//! `"follow"`, or does nothing when `"windows"`).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{Dedup, dispatch, windows_minimize};
use crate::animations::engine::hooks::{give_back, mute};
use crate::animations::engine::overlay::HiddenWindow;
use crate::animations::engine::player::Job;
use crate::animations::registry::{Effect, Kind};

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

pub fn clear_dedup() {
    DEDUP.clear();
}

pub fn recently_restored(h: isize) -> bool {
    DEDUP.seen_recently(h)
}

pub fn forget_cached(h: isize) {
    windows_minimize::forget_cached(h);
}

fn current_effect() -> Option<&'static dyn Effect> {
    *EFFECT.lock().unwrap_or_else(|e| e.into_inner())
}

/// Called by the dock right before `ShowWindow(SW_RESTORE)` so the window is
/// muted and pre-hidden (`alpha = 0`) before it ever appears on screen.
pub fn on_command(h: isize) {
    if !is_active() || !DEDUP.mark(h) {
        return;
    }
    windows_minimize::clear_dedup();
    let Some(effect) = current_effect() else { return };
    mute(h);
    let hidden = HiddenWindow::hide(h);
    let snapshot = windows_minimize::take_cached(h);
    if !dispatch(Job::Entrance {
        hwnd: h,
        snapshot,
        hidden,
        kind: Kind::Restore,
        effect,
    }) {
        give_back(h);
    }
}

/// Called on `EVENT_SYSTEM_MINIMIZEEND` (e.g. restored from Windows' taskbar or Alt+Tab).
pub fn on_event_restore(h: isize) {
    crate::animations::state::observe_open(h, false);
    if !is_active() || !DEDUP.mark(h) {
        return;
    }
    windows_minimize::clear_dedup();
    let Some(effect) = current_effect() else { return };
    mute(h);
    let hidden = HiddenWindow::hide(h);
    let snapshot = windows_minimize::take_cached(h);
    if !dispatch(Job::Entrance {
        hwnd: h,
        snapshot,
        hidden,
        kind: Kind::Restore,
        effect,
    }) {
        give_back(h);
    }
}
