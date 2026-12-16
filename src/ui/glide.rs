//! How a scroll moves: a position that glides to where the wheel wants it, and
//! a beat that follows the display while it does.
//!
//! The glide is a critically damped spring. It starts gently, never passes its
//! target (so it lands softly on the first and last row instead of stopping
//! dead), and keeps its speed when another notch arrives in the middle of a
//! move. Time, not the number of frames, decides how far it goes, so it moves
//! the same at 60 and at 144 Hz.
//!
//! The beat (`Frames`) is a thread that waits for the display's next frame
//! (`DwmFlush`) and tells the UI thread. It exists only while something glides.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// How stiff the spring is (per second). The glide is over in about 6.6 / this
/// many seconds: 0.22 s here, quick enough not to feel slow.
const OMEGA: f32 = 30.0;
/// A notch of the wheel goes this much further than a tab's own step says
/// (not for pages, which go one at a time).
pub const BOOST: f32 = 1.2;
/// Closer than this (DIP) with less speed than `REST_SPEED` (DIP/s), it stops.
const REST_DIST: f32 = 0.05;
const REST_SPEED: f32 = 4.0;
/// A frame that took longer than this (s) counts as this long: after a stall the
/// glide goes on from where it was, it doesn't jump.
const MAX_DT: f32 = 0.05;
/// Pages: no more than a page per this long (ms) right after the first one (a
/// flick of a free-spinning wheel sends a burst of notches), and quicker when
/// the turning goes on. A pause this long (ms) ends the turning.
const FLICK_MS: u64 = 220;
const KEEP_ON_MS: u64 = 140;
const FAST_MS: u64 = 90;
const TURN_PAUSE_MS: u64 = 250;

/// Milliseconds since the first call (a clock for `wheel_pages`).
pub fn now_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// What a click asks of the glide.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Request {
    /// Take the scroll this much further, gliding.
    By(f32),
    /// The tab moved the scroll itself: drop what was gliding.
    Stop,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Glide {
    /// Where it is going, and where it is now (DIP along the scroll axis).
    target: f32,
    pos: f32,
    speed: f32,
    /// Wheel turned but not yet a whole page (a touchpad sends small pieces).
    part: f32,
    /// When (ms) the last page was taken, when the wheel last turned, and how
    /// many pages the turning that goes on has taken.
    last_page: u64,
    last_turn: u64,
    run: u32,
}

impl Glide {
    pub fn pos(&self) -> f32 {
        self.pos
    }

    /// Still on its way.
    pub fn moving(&self) -> bool {
        (self.pos - self.target).abs() > REST_DIST || self.speed.abs() > REST_SPEED
    }

    /// Sits at `at`, going nowhere (the tab put it there, or the bar was dragged).
    pub fn jump(&mut self, at: f32) {
        *self = Self { target: at, pos: at, speed: 0.0, part: 0.0, ..*self };
    }

    /// A turn of the wheel: `delta` is 120 for a notch away from the user (back
    /// towards the start), `step` how far a notch goes, `max` how far there is.
    pub fn wheel(&mut self, delta: i32, step: f32, max: f32) {
        // Turning back: what was still ahead in the other way is dropped.
        if (self.target - self.pos) * -(delta as f32) < 0.0 {
            self.target = self.pos;
        }
        self.target = (self.target - delta as f32 / 120.0 * step).clamp(0.0, max.max(0.0));
    }

    /// A turn of the wheel over pages of `page` each, at `now` (ms): the glide
    /// always ends on a page. One flick of the wheel is one page; only a turn
    /// that goes on takes more, and quicker the longer it goes on.
    pub fn wheel_pages(&mut self, delta: i32, page: f32, max: f32, now: u64) {
        if page <= 0.0 {
            return;
        }
        let turn = -(delta as f32) / 120.0;
        if turn * self.part < 0.0 {
            self.part = 0.0;
        }
        if now.saturating_sub(self.last_turn) > TURN_PAUSE_MS {
            self.run = 0;
        }
        self.last_turn = now;
        // What came too soon after the last page is part of the same flick.
        let gap = match self.run {
            0 => 0,
            1 => FLICK_MS,
            2 | 3 => KEEP_ON_MS,
            _ => FAST_MS,
        };
        if now.saturating_sub(self.last_page) < gap {
            return;
        }
        self.part += turn;
        if self.part.abs() >= 1.0 {
            let one = self.part.signum();
            self.part = 0.0;
            let from = (self.target / page).round() * page;
            self.target = (from + one * page).clamp(0.0, max.max(0.0));
            self.last_page = now;
            self.run += 1;
        }
    }

    /// Takes the target `by` further (a button, not the wheel).
    pub fn shift(&mut self, by: f32, max: f32) {
        self.target = (self.target + by).clamp(0.0, max.max(0.0));
    }

    /// The scrolled thing got shorter (or longer): the target stays inside it.
    pub fn limit(&mut self, max: f32) {
        self.target = self.target.clamp(0.0, max.max(0.0));
        self.pos = self.pos.clamp(0.0, max.max(0.0));
    }

    /// Moves on by `dt` seconds; the new position.
    pub fn step(&mut self, dt: f32) -> f32 {
        let dt = dt.clamp(0.0, MAX_DT);
        let e = (-OMEGA * dt).exp();
        let from = self.pos - self.target;
        let carry = (self.speed + OMEGA * from) * dt;
        self.pos = self.target + (from + carry) * e;
        self.speed = (self.speed - OMEGA * carry) * e;
        if !self.moving() {
            self.pos = self.target;
            self.speed = 0.0;
        }
        self.pos
    }
}

/// A beat, one message per display frame, for as long as it lives.
pub struct Frames {
    stop: Arc<AtomicBool>,
    /// The UI thread has dealt with the last message: the next may come. A slow
    /// frame is never followed by a pile of them.
    ready: Arc<AtomicBool>,
}

impl Frames {
    /// Posts `msg` to `hwnd` each frame.
    pub fn start(hwnd: isize, msg: u32) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicBool::new(true));
        let (s, r) = (stop.clone(), ready.clone());
        let _ = std::thread::Builder::new().name("frames".into()).spawn(move || {
            use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
            use windows::Win32::Graphics::Dwm::DwmFlush;
            use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
            while !s.load(Ordering::Relaxed) {
                // Waits for the next frame; where Windows can't say, a 60 Hz guess.
                if unsafe { DwmFlush() }.is_err() {
                    std::thread::sleep(std::time::Duration::from_millis(16));
                }
                if s.load(Ordering::Relaxed) {
                    break;
                }
                if r.swap(false, Ordering::AcqRel) {
                    let _ = unsafe { PostMessageW(Some(HWND(hwnd as *mut _)), msg, WPARAM(0), LPARAM(0)) };
                }
            }
        });
        Self { stop, ready }
    }

    /// The frame was dealt with: the next one may be posted.
    pub fn done(&self) {
        self.ready.store(true, Ordering::Release);
    }
}

impl Drop for Frames {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs it for `secs` at `fps`; the positions it passes.
    fn run(g: &mut Glide, secs: f32, fps: f32) -> Vec<f32> {
        (0..(secs * fps) as usize).map(|_| g.step(1.0 / fps)).collect()
    }

    #[test]
    fn a_notch_moves_a_step_and_stops_there() {
        let mut g = Glide::default();
        g.wheel(-120, 48.0, 500.0);
        run(&mut g, 1.0, 60.0);
        assert!(!g.moving());
        assert_eq!(g.pos(), 48.0);
    }

    #[test]
    fn it_never_passes_where_it_is_going() {
        let mut g = Glide::default();
        g.wheel(-360, 48.0, 500.0);
        let path = run(&mut g, 1.0, 60.0);
        assert!(path.iter().all(|p| *p <= 144.0 + 0.001), "{path:?}");
        assert!(path.windows(2).all(|w| w[1] >= w[0]), "it only moves one way");
    }

    #[test]
    fn it_starts_gently_and_lands_softly() {
        let mut g = Glide::default();
        g.wheel(-120, 100.0, 500.0);
        let path = run(&mut g, 0.6, 120.0);
        let moves: Vec<f32> = std::iter::once(path[0]).chain(path.windows(2).map(|w| w[1] - w[0])).collect();
        // Slow at first, quickest early on, slow again at the end.
        let peak = moves.iter().cloned().fold(0.0, f32::max);
        assert!(moves[0] < peak * 0.5, "starts at {} of {peak}", moves[0]);
        assert!(*moves.last().unwrap() < peak * 0.1);
    }

    #[test]
    fn it_lands_at_the_end_and_not_past_it() {
        let mut g = Glide::default();
        g.wheel(-1200, 48.0, 100.0);
        assert_eq!(g.target, 100.0);
        let path = run(&mut g, 1.0, 60.0);
        assert!(path.iter().all(|p| *p <= 100.0));
        assert_eq!(g.pos(), 100.0);
        // Wheeling further changes nothing.
        g.wheel(-120, 48.0, 100.0);
        assert!(!g.moving());
        // And back from the end towards the start.
        g.wheel(120, 48.0, 100.0);
        run(&mut g, 1.0, 60.0);
        assert_eq!(g.pos(), 52.0);
    }

    #[test]
    fn another_notch_in_the_middle_keeps_the_speed() {
        let mut g = Glide::default();
        g.wheel(-120, 100.0, 1000.0);
        run(&mut g, 0.1, 60.0);
        let (at, speed) = (g.pos(), g.speed);
        g.wheel(-120, 100.0, 1000.0);
        assert_eq!((g.pos(), g.speed), (at, speed), "nothing jumps");
        run(&mut g, 1.0, 60.0);
        assert_eq!(g.pos(), 200.0);
    }

    #[test]
    fn turning_back_does_not_finish_the_way_it_was_going() {
        let mut g = Glide::default();
        g.wheel(-600, 50.0, 1000.0);
        run(&mut g, 0.08, 60.0);
        let at = g.pos();
        g.wheel(120, 50.0, 1000.0);
        assert_eq!(g.target, at - 50.0);
        let path = run(&mut g, 1.0, 60.0);
        // It slows, turns, and settles one step before where it was.
        assert!(path.iter().cloned().fold(0.0, f32::max) < at + 40.0);
        assert!((g.pos() - (at - 50.0)).abs() < 0.1);
    }

    #[test]
    fn the_frame_rate_does_not_change_where_it_goes() {
        let end = |fps: f32| {
            let mut g = Glide::default();
            g.wheel(-120, 100.0, 1000.0);
            run(&mut g, 0.2, fps);
            g.pos()
        };
        assert!((end(60.0) - end(120.0)).abs() < 0.01, "{} {}", end(60.0), end(120.0));
    }

    #[test]
    fn a_long_stall_does_not_throw_it_forward() {
        let mut g = Glide::default();
        g.wheel(-120, 100.0, 1000.0);
        let at = g.step(2.0);
        assert!(at <= 100.0 && at > 0.0);
    }

    #[test]
    fn a_shorter_list_pulls_it_back_inside() {
        let mut g = Glide::default();
        g.jump(300.0);
        g.limit(120.0);
        assert_eq!(g.pos(), 120.0);
        g.wheel(-120, 50.0, 120.0);
        assert_eq!(g.target, 120.0);
    }

    #[test]
    fn a_button_takes_the_target_one_page_on_each_press() {
        let mut g = Glide::default();
        g.shift(100.0, 1000.0);
        run(&mut g, 0.05, 60.0);
        g.shift(100.0, 1000.0);
        run(&mut g, 1.0, 60.0);
        assert_eq!(g.pos(), 200.0);
        g.shift(-900.0, 1000.0);
        run(&mut g, 1.0, 60.0);
        assert_eq!(g.pos(), 0.0);
    }

    #[test]
    fn a_flick_is_one_page_whatever_the_number_of_notches() {
        let mut g = Glide::default();
        g.jump(300.0);
        // Eight notches in 120 ms: one page.
        for i in 0..8 {
            g.wheel_pages(-120, 100.0, 1000.0, 1000 + i * 15);
        }
        assert_eq!(g.target, 400.0);
        // A deliberate turn later is the next page, and one back the one before.
        g.wheel_pages(-120, 100.0, 1000.0, 1600);
        assert_eq!(g.target, 500.0);
        g.wheel_pages(120, 100.0, 1000.0, 2200);
        assert_eq!(g.target, 400.0);
    }

    #[test]
    fn pieces_of_a_notch_add_up_to_a_page() {
        let mut g = Glide::default();
        g.jump(300.0);
        for i in 0..3 {
            g.wheel_pages(-40, 100.0, 1000.0, 1000 + i * 10);
        }
        assert_eq!(g.target, 400.0);
        g.wheel_pages(-60, 100.0, 1000.0, 2000);
        assert_eq!(g.target, 400.0);
        g.wheel_pages(-60, 100.0, 1000.0, 2010);
        assert_eq!(g.target, 500.0);
    }

    #[test]
    fn turning_on_and_on_goes_faster_but_only_so_fast() {
        let mut g = Glide::default();
        g.jump(0.0);
        // A notch every 10 ms for two seconds.
        for i in 0..200 {
            g.wheel_pages(-120, 100.0, 100_000.0, 1000 + i * 10);
        }
        let pages = g.target / 100.0;
        assert!((10.0..=20.0).contains(&pages), "{pages} pages in two seconds");
        run(&mut g, 1.0, 60.0);
        assert_eq!(g.pos(), g.target);
    }

    #[test]
    fn pages_stop_at_the_ends() {
        let mut g = Glide::default();
        g.jump(900.0);
        g.wheel_pages(-120, 100.0, 1000.0, 1000);
        g.wheel_pages(-120, 100.0, 1000.0, 2000);
        assert_eq!(g.target, 1000.0);
        g.jump(0.0);
        g.wheel_pages(120, 100.0, 1000.0, 3000);
        assert_eq!(g.target, 0.0);
    }

    #[test]
    fn jumping_stops_it_dead() {
        let mut g = Glide::default();
        g.wheel(-120, 100.0, 1000.0);
        run(&mut g, 0.05, 60.0);
        g.jump(40.0);
        assert!(!g.moving());
        assert_eq!(g.pos(), 40.0);
    }
}
