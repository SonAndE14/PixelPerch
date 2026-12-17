//! Independent per-event window listeners.
//!
//! Each module listens solely for its own window lifecycle event
//! (`windows-open`, `windows-close`, `windows-minimize`, `windows-restore`),
//! looks up the selected animation from `registry`, and stays completely idle
//! when no animation is assigned (`"windows"`).

pub mod windows_close;
pub mod windows_minimize;
pub mod windows_open;
pub mod windows_restore;

use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::engine::player::{Job, Player};

const SAME_WINDOW_MS: u64 = 260;

static PLAYER: Mutex<Option<std::sync::Arc<Player>>> = Mutex::new(None);

pub fn set_player(player: Option<std::sync::Arc<Player>>) {
    *PLAYER.lock().unwrap_or_else(|e| e.into_inner()) = player;
}

pub fn dispatch(job: Job) -> bool {
    let p = PLAYER.lock().unwrap_or_else(|e| e.into_inner()).clone();
    match p {
        Some(player) => player.send(job),
        None => false,
    }
}

/// Small per-listener deduplication helper so a double notice (e.g. click +
/// WinEvent) only animates once.
pub struct Dedup {
    last: Mutex<Option<(isize, Instant)>>,
}

impl Dedup {
    pub const fn new() -> Dedup {
        Dedup { last: Mutex::new(None) }
    }

    pub fn seen_recently(&self, hwnd: isize) -> bool {
        let g = self.last.lock().unwrap_or_else(|e| e.into_inner());
        g.is_some_and(|(w, at)| w == hwnd && at.elapsed() < Duration::from_millis(SAME_WINDOW_MS))
    }

    pub fn mark(&self, hwnd: isize) -> bool {
        let now = Instant::now();
        let mut g = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((w, at)) = *g
            && w == hwnd
            && now.duration_since(at) < Duration::from_millis(SAME_WINDOW_MS)
        {
            return false;
        }
        *g = Some((hwnd, now));
        true
    }

    pub fn clear(&self) {
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}
