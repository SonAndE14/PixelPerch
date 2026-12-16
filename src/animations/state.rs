//! Persistent per-app window state (`data/window-states.json`) and live
//! snapshot cache.
//!
//! Each app is tracked independently by its canonical id (AUMID or executable
//! name) with:
//! - its current lifecycle state (`open`, `minimized`, or `closed`)
//! - its last on-screen window rectangle (`left`, `top`, `right`, `bottom`)
//!
//! Because Windows remembers each app's window size and position across
//! closes and reboots, keeping the same per-app record in JSON lets:
//! - `windows-close` animate natural closes (`File -> Exit`, `Ctrl+W`, custom
//!   titlebar X buttons, etc.) using the cached live snapshot even after the
//!   OS window has already disappeared, while marking the app `closed`
//! - `windows-open` and `windows-restore` know each app's exact size/position
//!   from the very first frame, even across PC restarts.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, IsIconic};
use windows::core::BOOL;

use super::engine::capture::{Snapshot, capture_window, corner_radius, is_open_candidate, window_rect};
use super::engine::spots::AppKey;
use crate::config::data_dir;
use crate::kept;
use crate::layout::RectI;

const MAX_LIVE_SNAPSHOTS: usize = 24;
const SAVE_DEBOUNCE: Duration = Duration::from_millis(1200);

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AppState {
    #[default]
    Closed,
    Open,
    Minimized,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppRecord {
    pub state: AppState,
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    #[serde(default)]
    pub radius: f32,
    #[serde(default)]
    pub updated_ms: u64,
}

impl AppRecord {
    pub fn rect(&self) -> RectI {
        RectI { left: self.left, top: self.top, right: self.right, bottom: self.bottom }
    }
}

#[derive(Default)]
struct Store {
    loaded: bool,
    dirty: bool,
    last_save: Option<Instant>,
    apps: BTreeMap<String, AppRecord>,
    hwnd_app: HashMap<isize, String>,
    live_snaps: HashMap<isize, Snapshot>,
    live_order: Vec<isize>,
}

static STORE: OnceLock<Mutex<Store>> = OnceLock::new();
static SAVING: AtomicBool = AtomicBool::new(false);

fn store() -> &'static Mutex<Store> {
    STORE.get_or_init(|| Mutex::new(Store::default()))
}

fn state_file() -> PathBuf {
    data_dir().join("window-states.json")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Canonical identifier for an app across sessions and reboots.
pub fn canonical_id(app: &AppKey) -> Option<String> {
    if let Some(aumid) = app.aumid.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(aumid.to_string());
    }
    if let Some(exe) = app.exe.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let name = std::path::Path::new(exe)
            .file_name()
            .map(|s| s.to_string_lossy().to_lowercase())
            .unwrap_or_else(|| exe.to_lowercase());
        if !name.is_empty() {
            return Some(name);
        }
    }
    None
}

fn ensure_loaded(s: &mut Store) {
    if s.loaded {
        return;
    }
    s.apps = kept::load(&state_file());
    s.loaded = true;
}

/// Loads `data/window-states.json`, reconciles it with currently running
/// desktop windows (marking absent apps `Closed` while keeping their rects),
/// and primes the live cache.
pub fn sync_existing() {
    unsafe extern "system" fn collect(hwnd: HWND, lp: LPARAM) -> BOOL {
        let out = unsafe { &mut *(lp.0 as *mut Vec<(isize, bool)>) };
        if unsafe { is_open_candidate(hwnd) } {
            let iconic = unsafe { IsIconic(hwnd).as_bool() };
            out.push((hwnd.0 as isize, iconic));
        }
        BOOL(1)
    }

    let mut running: Vec<(isize, bool)> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM(&raw mut running as isize));
    }

    let mut open_ids = Vec::new();
    let mut updates = Vec::new();
    for (h, iconic) in running {
        let hwnd = HWND(h as *mut _);
        let app = AppKey::of(h);
        let Some(id) = canonical_id(&app) else { continue };
        open_ids.push((h, id.clone()));
        if !iconic && let Some(rect) = unsafe { window_rect(hwnd) } {
            let radius = unsafe { corner_radius(hwnd) };
            updates.push((h, id, AppState::Open, rect, radius));
        } else {
            updates.push((h, id, AppState::Minimized, RectI::default(), 0.0));
        }
    }

    {
        let mut s = store().lock().unwrap_or_else(|e| e.into_inner());
        ensure_loaded(&mut s);
        s.hwnd_app.clear();
        for (h, id) in &open_ids {
            s.hwnd_app.insert(*h, id.clone());
        }
        // Any previously open app not present on desktop right now is Closed,
        // preserving its remembered window geometry.
        let mut any_closed = false;
        for (id, rec) in s.apps.iter_mut() {
            if !open_ids.iter().any(|(_, oid)| oid == id) && rec.state != AppState::Closed {
                rec.state = AppState::Closed;
                any_closed = true;
            }
        }
        if any_closed {
            s.dirty = true;
        }
        let ts = now_ms();
        for (_h, id, st, rect, radius) in updates {
            if rect.width() >= 32 && rect.height() >= 32 {
                s.apps.insert(
                    id,
                    AppRecord {
                        state: st,
                        left: rect.left,
                        top: rect.top,
                        right: rect.right,
                        bottom: rect.bottom,
                        radius,
                        updated_ms: ts,
                    },
                );
                s.dirty = true;
            } else if let Some(rec) = s.apps.get_mut(&id) {
                rec.state = st;
                rec.updated_ms = ts;
                s.dirty = true;
            }
        }
    }
    maybe_flush(false);
}

/// Records an active/visible window's geometry, state (`Open`), and optional
/// fresh pixel snapshot.
pub fn observe_open(hwnd_raw: isize, capture_pixels: bool) {
    let hwnd = HWND(hwnd_raw as *mut _);
    if unsafe { !is_open_candidate(hwnd) } {
        return;
    }
    let rect = match unsafe { window_rect(hwnd) } {
        Some(r) if r.width() >= 32 && r.height() >= 32 => r,
        _ => return,
    };
    let radius = unsafe { corner_radius(hwnd) };
    let snap = if capture_pixels { capture_window(hwnd) } else { None };
    let app_key = snap.as_ref().map(|s| s.app.clone()).unwrap_or_else(|| AppKey::of(hwnd_raw));
    let id = canonical_id(&app_key);

    {
        let mut s = store().lock().unwrap_or_else(|e| e.into_inner());
        ensure_loaded(&mut s);
        if let Some(id) = id {
            s.hwnd_app.insert(hwnd_raw, id.clone());
            s.apps.insert(
                id,
                AppRecord {
                    state: AppState::Open,
                    left: rect.left,
                    top: rect.top,
                    right: rect.right,
                    bottom: rect.bottom,
                    radius,
                    updated_ms: now_ms(),
                },
            );
            s.dirty = true;
        }
        if let Some(snap) = snap {
            insert_live_snapshot(&mut s, hwnd_raw, snap);
        }
    }
    maybe_flush(false);
}

/// Updates the geometry for a window after move/resize.
pub fn observe_geometry(hwnd_raw: isize) {
    observe_open(hwnd_raw, true);
}

/// Refreshes the in-memory live snapshot of `hwnd_raw` if it's a tracked app
/// window (cheaply called on foreground or mouse-down).
pub fn refresh_live_snapshot(hwnd_raw: isize) {
    let hwnd = HWND(hwnd_raw as *mut _);
    if unsafe { !is_open_candidate(hwnd) } {
        return;
    }
    if let Some(snap) = capture_window(hwnd) {
        let mut s = store().lock().unwrap_or_else(|e| e.into_inner());
        ensure_loaded(&mut s);
        if let Some(id) = canonical_id(&snap.app) {
            s.hwnd_app.insert(hwnd_raw, id.clone());
            s.apps.insert(
                id,
                AppRecord {
                    state: AppState::Open,
                    left: snap.rect.left,
                    top: snap.rect.top,
                    right: snap.rect.right,
                    bottom: snap.rect.bottom,
                    radius: snap.radius,
                    updated_ms: now_ms(),
                },
            );
            s.dirty = true;
        }
        insert_live_snapshot(&mut s, hwnd_raw, snap);
    }
}

fn insert_live_snapshot(s: &mut Store, hwnd_raw: isize, snap: Snapshot) {
    s.live_order.retain(|&w| w != hwnd_raw);
    s.live_order.push(hwnd_raw);
    s.live_snaps.insert(hwnd_raw, snap);
    while s.live_order.len() > MAX_LIVE_SNAPSHOTS {
        let oldest = s.live_order.remove(0);
        s.live_snaps.remove(&oldest);
    }
}

/// Marks `hwnd_raw` as `Minimized` while keeping its last non-iconic rect.
pub fn mark_minimized(hwnd_raw: isize, rect: Option<RectI>) {
    let mut s = store().lock().unwrap_or_else(|e| e.into_inner());
    ensure_loaded(&mut s);
    let id = s.hwnd_app.get(&hwnd_raw).cloned().or_else(|| canonical_id(&AppKey::of(hwnd_raw)));
    if let Some(id) = id {
        s.hwnd_app.insert(hwnd_raw, id.clone());
        let ts = now_ms();
        match (s.apps.get_mut(&id), rect) {
            (Some(rec), Some(r)) if r.width() >= 32 && r.height() >= 32 => {
                rec.state = AppState::Minimized;
                rec.left = r.left;
                rec.top = r.top;
                rec.right = r.right;
                rec.bottom = r.bottom;
                rec.updated_ms = ts;
            }
            (Some(rec), _) => {
                rec.state = AppState::Minimized;
                rec.updated_ms = ts;
            }
            (None, Some(r)) if r.width() >= 32 && r.height() >= 32 => {
                s.apps.insert(
                    id,
                    AppRecord {
                        state: AppState::Minimized,
                        left: r.left,
                        top: r.top,
                        right: r.right,
                        bottom: r.bottom,
                        radius: 8.0,
                        updated_ms: ts,
                    },
                );
            }
            (None, _) => {}
        }
        s.dirty = true;
    }
    drop(s);
    maybe_flush(false);
}

/// Marks `hwnd_raw` as `Closed` (preserving its remembered window size &
/// position) and returns its last live snapshot if one was cached.
pub fn mark_closed_and_take_snapshot(hwnd_raw: isize) -> Option<Snapshot> {
    let snap = {
        let mut s = store().lock().unwrap_or_else(|e| e.into_inner());
        ensure_loaded(&mut s);
        s.live_order.retain(|&w| w != hwnd_raw);
        let snap = s.live_snaps.remove(&hwnd_raw);
        let id = s
            .hwnd_app
            .remove(&hwnd_raw)
            .or_else(|| snap.as_ref().and_then(|sn| canonical_id(&sn.app)))
            .or_else(|| canonical_id(&AppKey::of(hwnd_raw)));
        if let Some(id) = id {
            let ts = now_ms();
            if let Some(rec) = s.apps.get_mut(&id) {
                rec.state = AppState::Closed;
                rec.updated_ms = ts;
                if let Some(ref sn) = snap
                    && sn.rect.width() >= 32
                    && sn.rect.height() >= 32
                {
                    rec.left = sn.rect.left;
                    rec.top = sn.rect.top;
                    rec.right = sn.rect.right;
                    rec.bottom = sn.rect.bottom;
                    rec.radius = sn.radius;
                }
                s.dirty = true;
            } else if let Some(ref sn) = snap
                && sn.rect.width() >= 32
                && sn.rect.height() >= 32
            {
                s.apps.insert(
                    id,
                    AppRecord {
                        state: AppState::Closed,
                        left: sn.rect.left,
                        top: sn.rect.top,
                        right: sn.rect.right,
                        bottom: sn.rect.bottom,
                        radius: sn.radius,
                        updated_ms: ts,
                    },
                );
                s.dirty = true;
            }
        }
        snap
    };
    maybe_flush(false);
    snap
}

/// Returns the remembered window rectangle for `hwnd_raw` (from JSON), if any.
pub fn remembered_rect_for_hwnd(hwnd_raw: isize) -> Option<RectI> {
    let id = {
        let s = store().lock().unwrap_or_else(|e| e.into_inner());
        s.hwnd_app.get(&hwnd_raw).cloned()
    }
    .or_else(|| canonical_id(&AppKey::of(hwnd_raw)))?;

    let mut s = store().lock().unwrap_or_else(|e| e.into_inner());
    ensure_loaded(&mut s);
    s.apps.get(&id).map(AppRecord::rect).filter(|r| r.width() >= 32 && r.height() >= 32)
}

/// Whether `hwnd_raw` is currently tracked as an open/minimized app window.
pub fn is_tracked(hwnd_raw: isize) -> bool {
    let s = store().lock().unwrap_or_else(|e| e.into_inner());
    s.hwnd_app.contains_key(&hwnd_raw)
}

/// Flushes pending state changes to `data/window-states.json` on a background
/// thread (debounced unless `force` is true).
pub fn maybe_flush(force: bool) {
    let snapshot_map = {
        let mut s = store().lock().unwrap_or_else(|e| e.into_inner());
        if !s.dirty {
            return;
        }
        if !force && s.last_save.is_some_and(|t| t.elapsed() < SAVE_DEBOUNCE) {
            return;
        }
        s.dirty = false;
        s.last_save = Some(Instant::now());
        s.apps.clone()
    };

    if force {
        let _ = kept::save(&state_file(), &snapshot_map);
        return;
    }

    if SAVING.swap(true, Ordering::AcqRel) {
        return;
    }
    crate::net::spawn("anim-state-save", move || {
        let _ = kept::save(&state_file(), &snapshot_map);
        SAVING.store(false, Ordering::Release);
    });
}

/// Synchronous flush on shutdown.
pub fn flush_sync() {
    maybe_flush(true);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_id_prefers_aumid_and_falls_back_to_lowercase_exe_name() {
        let a = AppKey {
            aumid: Some("Microsoft.WindowsNotepad_8wekyb3d8bbwe!App".into()),
            exe: Some("C:\\Windows\\notepad.exe".into()),
            title: "Notepad".into(),
        };
        assert_eq!(canonical_id(&a).as_deref(), Some("Microsoft.WindowsNotepad_8wekyb3d8bbwe!App"));

        let b = AppKey {
            aumid: None,
            exe: Some("C:\\Program Files\\Google\\Chrome\\Application\\Chrome.EXE".into()),
            title: "Chrome".into(),
        };
        assert_eq!(canonical_id(&b).as_deref(), Some("chrome.exe"));
        assert_eq!(canonical_id(&AppKey::default()), None);
    }

    #[test]
    fn window_states_round_trip_through_kept_json() {
        let file = kept::test_file("window-states");
        let mut map = BTreeMap::new();
        map.insert(
            "notepad.exe".to_string(),
            AppRecord {
                state: AppState::Closed,
                left: 120,
                top: 80,
                right: 920,
                bottom: 680,
                radius: 8.0,
                updated_ms: 42,
            },
        );
        kept::save(&file, &map).unwrap();
        let loaded: BTreeMap<String, AppRecord> = kept::load(&file);
        assert_eq!(loaded, map);
        let _ = std::fs::remove_file(&file);
    }
}
