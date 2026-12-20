//! Dedicated animation render thread: receives lifecycle jobs, avoids
//! flicker with immediate pre-covering on exit and `HiddenWindow` on entrance,
//! coalesces rapid multiclicks, and reverses mid-flight animations smoothly.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dwm::{DwmFlush, DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindow, IsWindowVisible};

use super::capture::{Snapshot, capture_print_window, window_rect};
use super::hooks::give_back;
use super::overlay::{HiddenWindow, Overlay};
use super::spring::{self, Spring};
use crate::animations::effects::raster::{Mip, build_mips, copy_rest};
use crate::animations::registry::{Effect, FrameCtx, Kind};
use crate::layout::RectI;
use crate::log;

const EXIT_WAIT_MS: u64 = 240;
const ENTRANCE_PAINT_WAIT_MS: u64 = 550;

static GONE_SIGNAL: (Mutex<(isize, u64)>, Condvar) = (Mutex::new((0, 0)), Condvar::new());
static JOB_SEQ: AtomicU64 = AtomicU64::new(0);

/// Wakes `wait_gone` early when `hwnd` actually hides, closes, or minimizes.
pub fn notify_gone(hwnd: isize) {
    let (lock, cv) = &GONE_SIGNAL;
    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
    g.0 = hwnd;
    g.1 = g.1.wrapping_add(1);
    cv.notify_all();
}

pub enum Job {
    Exit {
        hwnd: isize,
        snapshot: Snapshot,
        kind: Kind,
        effect: &'static dyn Effect,
    },
    Entrance {
        hwnd: isize,
        snapshot: Option<Snapshot>,
        hidden: Option<HiddenWindow>,
        kind: Kind,
        effect: &'static dyn Effect,
    },
    Stop,
}

impl Job {
    fn hwnd(&self) -> isize {
        match self {
            Job::Exit { hwnd, .. } | Job::Entrance { hwnd, .. } => *hwnd,
            Job::Stop => 0,
        }
    }

    fn release(self) {
        match self {
            Job::Exit { hwnd, .. } => give_back(hwnd),
            Job::Entrance { hwnd, hidden, .. } => {
                drop(hidden);
                give_back(hwnd);
            }
            Job::Stop => {}
        }
    }
}

pub struct Player {
    tx: mpsc::Sender<Job>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Player {
    pub fn start(stop: Arc<AtomicBool>) -> Result<Player, String> {
        let (tx, rx) = mpsc::channel::<Job>();
        let stop_render = stop.clone();
        let handle = std::thread::Builder::new()
            .name("anim-render".into())
            .spawn(move || render_loop(rx, stop_render))
            .map_err(|e| format!("animation render thread: {e}"))?;
        Ok(Player { tx, stop, handle: Some(handle) })
    }

    pub fn send(&self, job: Job) -> bool {
        JOB_SEQ.fetch_add(1, Ordering::Release);
        notify_gone(0);
        self.tx.send(job).is_ok()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        notify_gone(0);
        let _ = self.tx.send(Job::Stop);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Whether the window has vanished, hidden, cloaked, or become iconic.
pub fn window_gone(h: isize) -> bool {
    let hwnd = HWND(h as *mut _);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return true;
        }
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&raw mut cloaked).cast(), size_of::<u32>() as u32);
        cloaked != 0
    }
}

fn wait_gone(h: isize, stop: &AtomicBool, seq_at_start: u64) -> bool {
    let start = Instant::now();
    loop {
        if stop.load(Ordering::Relaxed) || JOB_SEQ.load(Ordering::Acquire) != seq_at_start {
            return false;
        }
        if window_gone(h) {
            return true;
        }
        let elapsed = start.elapsed().as_millis() as u64;
        if elapsed >= EXIT_WAIT_MS {
            return false;
        }
        let wait_ms = (EXIT_WAIT_MS - elapsed).min(14);
        let (lock, cv) = &GONE_SIGNAL;
        let g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let _ = cv.wait_timeout(g, Duration::from_millis(wait_ms));
    }
}

/// Active animation snapshot kept so an interrupted animation can reverse
/// mid-flight on rapid multiclick without snapping or recapturing.
struct ActiveAnim {
    hwnd: isize,
    kind: Kind,
    q: f32,
    snapshot: Snapshot,
    mips: Vec<Mip>,
    target: RectI,
}

/// Drains `rx` to the newest queued job while safely releasing intermediate ones
/// (preserving `HiddenWindow` if a newer job for the same `hwnd` also needs it).
fn coalesce_latest(first: Job, rx: &mpsc::Receiver<Job>) -> Job {
    let mut latest = first;
    for next in rx.try_iter() {
        if matches!(next, Job::Stop) {
            latest.release();
            return Job::Stop;
        }
        let same_hwnd = next.hwnd() != 0 && next.hwnd() == latest.hwnd();
        if same_hwnd {
            // Transfer cached snapshot / hidden handle when collapsing rapid
            // clicks on the same window.
            latest = match (latest, next) {
                (Job::Entrance { hidden: old_h, snapshot: old_s, .. }, Job::Entrance { hwnd, snapshot, hidden, kind, effect }) => {
                    Job::Entrance { hwnd, snapshot: snapshot.or(old_s), hidden: hidden.or(old_h), kind, effect }
                }
                (old, new_job) => {
                    // Do not un-mute the same hwnd while a new job for it is starting.
                    if let Job::Entrance { hidden, .. } = old {
                        drop(hidden);
                    }
                    new_job
                }
            };
        } else {
            latest.release();
            latest = next;
        }
    }
    latest
}

enum PlayOutcome {
    Finished,
    Interrupted(f32),
}

fn render_loop(rx: mpsc::Receiver<Job>, stop: Arc<AtomicBool>) {
    // Pre-create the overlay window once so the very first animation has zero
    // window-creation latency.
    let mut overlay: Option<Overlay> = Overlay::new().inspect_err(|e| log::debug(e)).ok();
    let mut buf: Vec<u8> = Vec::new();
    let mut active: Option<ActiveAnim> = None;

    while let Ok(first) = rx.recv() {
        let job = coalesce_latest(first, &rx);
        let seq = JOB_SEQ.load(Ordering::Acquire);
        match job {
            Job::Stop => break,
            Job::Exit { hwnd, snapshot, kind, effect } => {
                // Check if we interrupted an active animation for this same window.
                let resume = active
                    .take()
                    .filter(|a| a.hwnd == hwnd && a.kind.is_entrance() && a.q > 0.02 && a.q < 0.96);

                let (snap, target, mips, start_val) = if let Some(prev) = resume {
                    crate::animations::listen::windows_minimize::cache_snapshot(hwnd, prev.snapshot.clone());
                    (prev.snapshot, prev.target, prev.mips, prev.q)
                } else {
                    let target = snapshot.target_fast();
                    // Pre-cover Minimize immediately with frame q=0.0 BEFORE waiting
                    // for Windows to minimize underneath, eliminating all flicker.
                    if kind == Kind::Minimize
                        && let Some(win) = overlay_for(&mut overlay)
                    {
                        let r0 = copy_rest(snapshot.rect, snapshot.w, snapshot.h, &snapshot.px, &mut buf);
                        if r0.width() > 0 && r0.height() > 0 {
                            win.draw(r0, &buf);
                            win.show(false);
                        }
                    }
                    let gone = wait_gone(hwnd, &stop, seq);
                    if !gone {
                        if JOB_SEQ.load(Ordering::Acquire) == seq {
                            if let Some(win) = overlay.as_mut() {
                                win.hide();
                            }
                            give_back(hwnd);
                        }
                        continue;
                    }
                    let mips = build_mips(snapshot.w, snapshot.h, &snapshot.px);
                    (snapshot, target, mips, 0.0)
                };

                let Some(win) = overlay_for(&mut overlay) else {
                    give_back(hwnd);
                    continue;
                };
                match play(win, &snap, &mips, target, &stop, seq, false, effect, kind, start_val, &mut buf) {
                    PlayOutcome::Finished => {
                        win.hide();
                        give_back(hwnd);
                    }
                    PlayOutcome::Interrupted(q_now) => {
                        // Keep overlay visible and stash snapshot so an immediate
                        // reverse click reverses smoothly from `q_now`.
                        active = Some(ActiveAnim { hwnd, kind, q: q_now, snapshot: snap, mips, target });
                    }
                }
            }
            Job::Entrance { hwnd, snapshot, hidden, kind, effect } => {
                let resume = active
                    .take()
                    .filter(|a| a.hwnd == hwnd && !a.kind.is_entrance() && a.q > 0.02 && a.q < 0.96);

                let (snap, target, mips, start_val) = if let Some(prev) = resume {
                    (prev.snapshot, prev.target, prev.mips, 1.0 - prev.q)
                } else if let Some(snap) = resolve_entrance_snapshot(hwnd, kind, snapshot, &stop, seq) {
                    let target = snap.target_entrance();
                    let mips = build_mips(snap.w, snap.h, &snap.px);
                    (snap, target, mips, 0.0)
                } else {
                    if let Some(win) = overlay.as_mut() {
                        win.hide();
                    }
                    drop(hidden);
                    give_back(hwnd);
                    continue;
                };

                let behind = hidden.is_none();
                let Some(win) = overlay_for(&mut overlay) else {
                    drop(hidden);
                    give_back(hwnd);
                    continue;
                };
                match play(win, &snap, &mips, target, &stop, seq, behind, effect, kind, start_val, &mut buf) {
                    PlayOutcome::Finished => {
                        drop(hidden);
                        if !behind {
                            unsafe {
                                let _ = DwmFlush();
                            }
                        }
                        win.hide();
                        give_back(hwnd);
                    }
                    PlayOutcome::Interrupted(q_now) => {
                        drop(hidden);
                        active = Some(ActiveAnim { hwnd, kind, q: q_now, snapshot: snap, mips, target });
                    }
                }
            }
        }
    }
    if let Some(win) = overlay.as_mut() {
        win.hide();
    }
}

fn resolve_entrance_snapshot(
    hwnd: isize,
    kind: Kind,
    cached: Option<Snapshot>,
    stop: &AtomicBool,
    seq: u64,
) -> Option<Snapshot> {
    let w = HWND(hwnd as *mut _);
    if kind == Kind::Restore {
        let start = Instant::now();
        // Wait for SW_RESTORE / Windows to un-iconify and move the window back
        // onto the desktop from its parked (-32000, -32000) coordinates.
        loop {
            let iconic = unsafe { !IsWindow(Some(w)).as_bool() || IsIconic(w).as_bool() };
            let on_screen = unsafe { window_rect(w) }.is_some_and(|r| r.width() >= 32 && r.height() >= 32);
            if !iconic && on_screen {
                break;
            }
            if stop.load(Ordering::Relaxed)
                || JOB_SEQ.load(Ordering::Acquire) != seq
                || start.elapsed().as_millis() as u64 >= 260
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(8));
        }
        if let Some(mut snap) = cached {
            if let Some(r) = unsafe { window_rect(w) }
                .filter(|r| r.width() >= 32 && r.height() >= 32)
                .or_else(|| crate::animations::state::remembered_rect_for_hwnd(hwnd))
            {
                snap.rect = r;
            }
            return Some(snap);
        }
    }

    let start = Instant::now();
    loop {
        if stop.load(Ordering::Relaxed) || JOB_SEQ.load(Ordering::Acquire) != seq {
            return None;
        }
        if unsafe { !IsWindow(Some(w)).as_bool() || !IsWindowVisible(w).as_bool() || IsIconic(w).as_bool() } {
            return None;
        }
        if let Some(snap) = capture_print_window(w) {
            return Some(snap);
        }
        if start.elapsed().as_millis() as u64 >= ENTRANCE_PAINT_WAIT_MS {
            return None;
        }
        std::thread::sleep(Duration::from_millis(12));
    }
}

fn overlay_for(overlay: &mut Option<Overlay>) -> Option<&mut Overlay> {
    if overlay.is_none() {
        match Overlay::new() {
            Ok(o) => *overlay = Some(o),
            Err(e) => {
                log::debug(&e);
                return None;
            }
        }
    }
    overlay.as_mut()
}

#[allow(clippy::too_many_arguments)]
fn play(
    overlay: &mut Overlay,
    snap: &Snapshot,
    mips: &[Mip],
    target: RectI,
    stop: &AtomicBool,
    seq: u64,
    behind: bool,
    effect: &'static dyn Effect,
    kind: Kind,
    start_val: f32,
    buf: &mut Vec<u8>,
) -> PlayOutcome {
    let started = Instant::now();
    let mut last = started;
    let pace = spring::pace();
    let mut spr = Spring::from_value(kind, start_val);
    let max_ms = ((effect.max_ms(kind) as f32) * pace).round().max(150.0) as u64;
    let ctx = FrameCtx {
        kind,
        window: snap.rect,
        target,
        w: snap.w,
        h: snap.h,
        px: &snap.px,
        mips,
        radius: snap.radius,
    };
    let entrance = kind.is_entrance();
    let mut shown = false;
    let mut last_q = if entrance { 1.0 - start_val } else { start_val };

    loop {
        if stop.load(Ordering::Relaxed) {
            return PlayOutcome::Finished;
        }
        if JOB_SEQ.load(Ordering::Acquire) != seq {
            return PlayOutcome::Interrupted(last_q);
        }
        let now = Instant::now();
        if now.duration_since(started).as_millis() as u64 > max_ms {
            break;
        }
        spr.step_paced(now.duration_since(last).as_secs_f32(), pace);
        last = now;
        let q = if entrance {
            (1.0 - spr.value()).clamp(0.0, 1.0)
        } else {
            spr.value().clamp(0.0, 1.0)
        };
        last_q = q;

        let rect = effect.frame(&ctx, q, buf);
        if rect.width() <= 0 || rect.height() <= 0 || buf.is_empty() {
            break;
        }
        overlay.draw(rect, buf);
        if !shown {
            overlay.show(behind);
            shown = true;
        }
        if spr.done() {
            break;
        }
        if unsafe { DwmFlush() }.is_err() {
            std::thread::sleep(Duration::from_millis(16));
        }
    }
    PlayOutcome::Finished
}
