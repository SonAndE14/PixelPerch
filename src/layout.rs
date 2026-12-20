//! Pure island geometry: where the island sits on a monitor and its size per state.

use crate::config::{IslandCfg, Shape};

/// Integer rectangle in physical pixels (screen coordinates). Right/bottom exclusive.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct RectI {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl RectI {
    pub fn width(&self) -> i32 {
        self.right - self.left
    }
    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }
    pub fn union(&self, o: &RectI) -> RectI {
        RectI {
            left: self.left.min(o.left),
            top: self.top.min(o.top),
            right: self.right.max(o.right),
            bottom: self.bottom.max(o.bottom),
        }
    }
}

/// Float rectangle in DIPs, relative to the island content. Used by UI and panels.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl RectF {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
    pub fn inset(&self, d: f32) -> RectF {
        RectF { x: self.x + d, y: self.y + d, w: (self.w - 2.0 * d).max(0.0), h: (self.h - 2.0 * d).max(0.0) }
    }
    /// A `px_w`×`px_h` bitmap at its own pixel size (at `scale`), centred
    /// in this rect and moved onto whole device pixels: drawn there, it
    /// maps 1:1, its pixels untouched.
    pub fn centred_pixels(&self, px_w: u32, px_h: u32, scale: f32) -> RectF {
        let (w, h) = (px_w as f32 / scale, px_h as f32 / scale);
        let snap = |v: f32| (v * scale).round() / scale;
        RectF { x: snap(self.x + (self.w - w) / 2.0), y: snap(self.y + (self.h - h) / 2.0), w, h }
    }
}

/// Which size the island is showing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SizeClass {
    /// A thin line at the very top edge (a maximized window is underneath).
    Slim,
    /// Closed with nothing going on: just the time and the day.
    Idle,
    Collapsed,
    /// Closed while music plays, wider for the song's title and artist.
    Music,
    /// A brief small popup: an icon with a level or one word.
    Level,
    /// A brief popup with two lines of text (a notification).
    Popup,
    Expanded,
}

impl SizeClass {
    pub const ALL: [SizeClass; 7] = [SizeClass::Slim, SizeClass::Idle, SizeClass::Collapsed, SizeClass::Music, SizeClass::Level, SizeClass::Popup, SizeClass::Expanded];

    pub fn is_popup(self) -> bool {
        matches!(self, SizeClass::Level | SizeClass::Popup)
    }
}

/// Popup sizes, never wider than the open island.
const LEVEL_SIZE: (f32, f32) = (230.0, 38.0);
const POPUP_SIZE: (f32, f32) = (380.0, 60.0);
/// The idle island's body, without shoulders.
const IDLE_WIDTH: f32 = 148.0;
const IDLE_HEIGHT: f32 = 30.0;
/// What the song's title and artist add to the closed island.
pub const MUSIC_TITLE_W: f32 = 150.0;
/// Open and narrower than this, the tabs' contents would overlap.
pub const OPEN_WIDTH_MIN: f32 = 520.0;
/// How thin and thick the thin line may be (DIP).
pub const SLIM_H_MIN: f32 = 2.0;
pub const SLIM_H_MAX: f32 = 12.0;

/// Island size in DIPs for a state.
pub fn island_size_dip(cfg: &IslandCfg, size: SizeClass) -> (f32, f32) {
    match size {
        SizeClass::Slim => (cfg.slim_w, cfg.slim_h.clamp(SLIM_H_MIN, SLIM_H_MAX)),
        SizeClass::Idle => {
            let scale = cfg.clock_scale();
            let shoulders = 2.0 * shoulder_dip(cfg, size);
            if scale <= 1.0 {
                ((IDLE_WIDTH + shoulders).min(cfg.collapsed_w), IDLE_HEIGHT.min(cfg.collapsed_h))
            } else {
                // Scaled idle clock (#62) is allowed to grow past the default collapsed size,
                // while staying within the open island's bounds.
                let w = (IDLE_WIDTH * scale + shoulders).min(cfg.expanded_w.max(OPEN_WIDTH_MIN));
                let h = (IDLE_HEIGHT * scale).min(cfg.expanded_h);
                (w, h)
            }
        }
        SizeClass::Collapsed => (cfg.collapsed_w, cfg.collapsed_h),
        SizeClass::Music => ((cfg.collapsed_w + MUSIC_TITLE_W).min(cfg.expanded_w.max(OPEN_WIDTH_MIN)), cfg.collapsed_h),
        SizeClass::Level | SizeClass::Popup => {
            let (w, h) = if size == SizeClass::Level { LEVEL_SIZE } else { POPUP_SIZE };
            ((w + 2.0 * shoulder_dip(cfg, size)).min(cfg.expanded_w), h)
        }
        SizeClass::Expanded => (cfg.expanded_w.max(OPEN_WIDTH_MIN), cfg.expanded_h),
    }
}

/// The island's screen rectangle: horizontally centred on the monitor, at the top.
pub fn island_rect(monitor: RectI, scale: f32, cfg: &IslandCfg, size: SizeClass) -> RectI {
    let (w_dip, h_dip) = island_size_dip(cfg, size);
    let w = (w_dip * scale).round() as i32;
    let h = (h_dip * scale).round() as i32;
    let top = match (cfg.shape, size) {
        (_, SizeClass::Slim) | (Shape::Hanging, _) => monitor.top,
        (Shape::Floating, _) => monitor.top + (cfg.top_offset * scale).round() as i32,
    };
    let left = monitor.left + (monitor.width() - w) / 2;
    RectI { left, top, right: left + w, bottom: top + h }
}

/// Where the island may sit on `screen`: below a bar along the top (Windows'
/// taskbar moved there, or our dock), which `work` (the screen's work area)
/// leaves out, and `clear` px more, so a dock growing under the pointer
/// can't cover it. Only the top changes, so the island stays centred (#18).
pub fn below_top_bar(screen: RectI, work: RectI, clear: i32) -> RectI {
    let held = work.top - screen.top;
    // A bar is a strip; more than a quarter of the screen is something else.
    if held > 0 && held <= screen.height() / 4 { RectI { top: work.top + clear, ..screen } } else { screen }
}

/// Gap kept below the closed island when it keeps room (DIP).
const RESERVE_GAP_DIP: f32 = 4.0;

/// The strip kept free at the top for the island (#28): the screen's width,
/// down to the closed island's bottom and a small gap.
pub fn reserved_strip(monitor: RectI, scale: f32, cfg: &IslandCfg) -> RectI {
    let closed = island_rect(monitor, scale, cfg, SizeClass::Collapsed);
    RectI { bottom: closed.bottom + (RESERVE_GAP_DIP * scale).round() as i32, ..monitor }
}

/// Where the island may sit. While it keeps room, the top of the work area
/// is its own strip, so the island stays at the top of the screen.
pub fn island_space(screen: RectI, work: Option<RectI>, clear: i32, keeping_room: bool) -> RectI {
    match work {
        Some(w) if !keeping_room => below_top_bar(screen, w, clear),
        _ => screen,
    }
}

/// The island's window: room for it at every size, so the window never
/// moves while the island grows or shrinks. (A moved window and the island's
/// new place inside it reach the screen a frame apart: the island jumped.)
/// Closed, the window lets clicks through; open, it is about the open island.
pub fn frame_rect(monitor: RectI, scale: f32, cfg: &IslandCfg) -> RectI {
    SizeClass::ALL.iter().map(|s| island_rect(monitor, scale, cfg, *s)).reduce(|a, b| a.union(&b)).unwrap_or_default()
}

/// Width of the curved "shoulders" where a hanging notch meets the top edge.
pub const SHOULDER_DIP: f32 = 12.0;

/// Shoulder width (DIPs) for a state: only a hanging notch has them, and not
/// as the slim line (too thin to carry a curve).
pub fn shoulder_dip(cfg: &IslandCfg, size: SizeClass) -> f32 {
    match (cfg.shape, size) {
        (Shape::Hanging, SizeClass::Slim) | (Shape::Floating, _) => 0.0,
        (Shape::Hanging, _) => SHOULDER_DIP,
    }
}

/// Corner radius in physical pixels, never more than half the island height.
pub fn corner_radius(cfg: &IslandCfg, size: SizeClass, scale: f32) -> f32 {
    let (_, h) = island_size_dip(cfg, size);
    let r = match size {
        SizeClass::Slim | SizeClass::Idle | SizeClass::Collapsed | SizeClass::Music => cfg.radius_collapsed,
        SizeClass::Level | SizeClass::Popup | SizeClass::Expanded => cfg.radius_expanded,
    };
    r.min(h / 2.0) * scale
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_island_starts_below_a_bar_at_the_top() {
        let screen = RectI { left: 0, top: 0, right: 1920, bottom: 1080 };
        // Windows' taskbar (or our dock) along the top holds 48 px.
        let work = RectI { top: 48, ..screen };
        // It stays `clear` px below, where a dock growing under the pointer can't cover it.
        assert_eq!(below_top_bar(screen, work, 5), RectI { top: 53, ..screen });
        // A bar at the bottom leaves the top alone.
        assert_eq!(below_top_bar(screen, RectI { bottom: 1032, ..screen }, 5), screen);
        // A work area that isn't a bar's (most of the screen) is ignored.
        assert_eq!(below_top_bar(screen, RectI { top: 600, ..screen }, 5), screen);
        // The island keeps the whole width: it stays centred on the screen.
        let left_bar = RectI { left: 60, top: 48, ..screen };
        assert_eq!(below_top_bar(screen, left_bar, 5), RectI { top: 53, ..screen });
    }
    use crate::config::{IslandCfg, Shape};

    #[test]
    fn the_thin_line_is_never_thinner_than_two_or_thicker_than_twelve() {
        let with = |slim_h| IslandCfg { slim_h, ..IslandCfg::default() };
        assert_eq!(island_size_dip(&with(0.5), SizeClass::Slim).1, 2.0);
        assert_eq!(island_size_dip(&with(3.0), SizeClass::Slim).1, 3.0);
        assert_eq!(island_size_dip(&with(40.0), SizeClass::Slim).1, 12.0);
    }

    #[test]
    fn the_window_has_room_for_the_island_at_every_size() {
        let monitor = RectI { left: -1920, top: 0, right: 0, bottom: 1080 };
        for shape in [Shape::Hanging, Shape::Floating] {
            let cfg = IslandCfg { shape, ..IslandCfg::default() };
            for scale in [1.0, 1.25, 1.5] {
                let frame = frame_rect(monitor, scale, &cfg);
                for size in SizeClass::ALL {
                    let r = island_rect(monitor, scale, &cfg, size);
                    assert_eq!(frame.union(&r), frame, "{shape:?} {scale} {size:?}");
                }
                let open = island_rect(monitor, scale, &cfg, SizeClass::Expanded);
                // No more than that: open, it catches the clicks on all of it.
                assert_eq!((frame.left, frame.right, frame.bottom), (open.left, open.right, open.bottom), "{shape:?} {scale}");
                assert_eq!(frame.top, monitor.top, "the slim line is at the very top");
            }
        }
    }

    #[test]
    fn a_bitmap_sits_centred_at_its_own_pixel_size_on_whole_pixels() {
        // A 24 px icon in a 20 DIP slot at 125%: 19.2 DIP, centred, snapped.
        let r = RectF { x: 108.0, y: 12.0, w: 20.0, h: 20.0 }.centred_pixels(24, 24, 1.25);
        assert_eq!(((r.w * 1.25).round(), (r.h * 1.25).round()), (24.0, 24.0));
        for v in [r.x, r.y] {
            let px = v * 1.25;
            assert!((px - px.round()).abs() < 1e-3, "{v} is {px} px");
        }
        // Its centre stays within half a pixel of the slot's.
        assert!(((r.x + r.w / 2.0) - 118.0).abs() <= 0.5 / 1.25 + 1e-4);
    }

    #[test]
    fn the_idle_island_is_never_larger_than_the_closed_one() {
        let floating = IslandCfg { shape: Shape::Floating, ..IslandCfg::default() };
        assert_eq!(island_size_dip(&floating, SizeClass::Idle), (148.0, 30.0));
        assert_eq!(island_size_dip(&IslandCfg::default(), SizeClass::Idle), (172.0, 30.0));
        let small = IslandCfg { collapsed_w: 140.0, collapsed_h: 26.0, ..floating };
        assert_eq!(island_size_dip(&small, SizeClass::Idle), (140.0, 26.0));
    }

    #[test]
    fn clock_size_scales_the_idle_island_and_clamps_out_of_range_values() {
        let base = IslandCfg { shape: Shape::Floating, ..IslandCfg::default() };
        // Default 100% and values below 100% clamp to 1.0 and keep default identity.
        assert_eq!(IslandCfg { clock_size: 50.0, ..base.clone() }.clock_scale(), 1.0);
        assert_eq!(island_size_dip(&IslandCfg { clock_size: 50.0, ..base.clone() }, SizeClass::Idle), (148.0, 30.0));
        // 125% and 150% grow past default collapsed_w/collapsed_h without clipping.
        let s125 = IslandCfg { clock_size: 125.0, ..base.clone() };
        assert_eq!(island_size_dip(&s125, SizeClass::Idle), (185.0, 37.5));
        assert!(island_size_dip(&s125, SizeClass::Idle).1 > s125.collapsed_h);
        let s150 = IslandCfg { clock_size: 150.0, ..base.clone() };
        assert_eq!(island_size_dip(&s150, SizeClass::Idle), (222.0, 45.0));
        assert!(island_size_dip(&s150, SizeClass::Idle).0 > s150.collapsed_w);
        assert!(island_size_dip(&s150, SizeClass::Idle).1 > s150.collapsed_h);
        // Values above 150% clamp to 1.5.
        assert_eq!(IslandCfg { clock_size: 250.0, ..base.clone() }.clock_scale(), 1.5);
        assert_eq!(island_size_dip(&IslandCfg { clock_size: 250.0, ..base }, SizeClass::Idle), (222.0, 45.0));
        // Hanging shape keeps both shoulders on top of the scaled body.
        let hang150 = IslandCfg { shape: Shape::Hanging, clock_size: 150.0, ..IslandCfg::default() };
        assert_eq!(island_size_dip(&hang150, SizeClass::Idle), (222.0 + 2.0 * SHOULDER_DIP, 45.0));
    }

    #[test]
    fn slim_hugs_top_edge_even_when_floating() {
        let m = RectI { left: 0, top: 0, right: 1920, bottom: 1080 };
        let cfg = IslandCfg::default();
        let r = island_rect(m, 1.25, &cfg, SizeClass::Slim);
        assert_eq!((r.width(), r.height(), r.top), (150, 8, 0));
        assert_eq!(corner_radius(&cfg, SizeClass::Slim, 1.25), 3.75);
    }

    #[test]
    fn the_kept_room_is_the_screen_wide_strip_down_to_the_closed_island_and_a_gap() {
        let m = RectI { left: -1920, top: 0, right: 0, bottom: 1080 };
        let cfg = IslandCfg { shape: Shape::Floating, ..Default::default() };
        let closed = island_rect(m, 1.5, &cfg, SizeClass::Collapsed);
        let strip = reserved_strip(m, 1.5, &cfg);
        assert_eq!((strip.left, strip.top, strip.right), (-1920, 0, 0));
        assert_eq!(strip.bottom, closed.bottom + 6, "4 DIP gap at 150%");
    }

    #[test]
    fn an_island_keeping_room_stays_at_the_top_of_its_own_strip() {
        let screen = RectI { left: 0, top: 0, right: 1920, bottom: 1080 };
        // The work area starts below the island's own strip.
        let work = RectI { top: 50, ..screen };
        assert_eq!(island_space(screen, Some(work), 6, true), screen);
        assert_eq!(island_space(screen, Some(work), 6, false), RectI { top: 56, ..screen }, "another bar: below it");
        assert_eq!(island_space(screen, None, 6, false), screen);
    }

    #[test]
    fn the_closed_island_with_a_song_title_is_wider_but_never_wider_than_open() {
        let cfg = IslandCfg::default();
        assert_eq!(island_size_dip(&cfg, SizeClass::Music), (cfg.collapsed_w + MUSIC_TITLE_W, cfg.collapsed_h));
        let narrow = IslandCfg { expanded_w: OPEN_WIDTH_MIN, collapsed_w: 500.0, ..cfg.clone() };
        assert_eq!(island_size_dip(&narrow, SizeClass::Music).0, OPEN_WIDTH_MIN);
        assert_eq!(corner_radius(&cfg, SizeClass::Music, 1.0), corner_radius(&cfg, SizeClass::Collapsed, 1.0));
    }

    #[test]
    fn collapsed_floating_is_centred_with_offset_at_150pct() {
        let m = RectI { left: 0, top: 0, right: 2560, bottom: 1600 };
        let cfg = IslandCfg { shape: Shape::Floating, ..Default::default() };
        let r = island_rect(m, 1.5, &cfg, SizeClass::Collapsed);
        assert_eq!((r.width(), r.height(), r.top), (300, 51, 12));
        assert_eq!(r.left, (2560 - 300) / 2);
    }

    #[test]
    fn hanging_touches_top_on_secondary_monitor() {
        let m = RectI { left: -1920, top: -200, right: 0, bottom: 880 };
        let cfg = IslandCfg { shape: Shape::Hanging, ..Default::default() };
        let r = island_rect(m, 1.0, &cfg, SizeClass::Expanded);
        assert_eq!(r.top, -200);
        assert_eq!(r.left, -1920 + (1920 - 560) / 2);
    }

    #[test]
    fn popups_are_smaller_than_the_open_island_and_a_level_smallest() {
        let cfg = IslandCfg { shape: Shape::Floating, ..IslandCfg::default() };
        assert_eq!(island_size_dip(&cfg, SizeClass::Level), (230.0, 38.0));
        assert_eq!(island_size_dip(&cfg, SizeClass::Popup), (380.0, 60.0));
        // A hanging notch's shoulders come on top.
        assert_eq!(island_size_dip(&IslandCfg::default(), SizeClass::Level).0, 254.0);
    }

    #[test]
    fn radius_scales_and_never_exceeds_half_height() {
        let cfg = IslandCfg::default();
        assert_eq!(corner_radius(&cfg, SizeClass::Collapsed, 2.0), 34.0);
        assert_eq!(corner_radius(&cfg, SizeClass::Popup, 1.0), 28.0);
        let tall = IslandCfg { radius_collapsed: 99.0, ..Default::default() };
        assert_eq!(corner_radius(&tall, SizeClass::Collapsed, 1.0), 17.0);
    }

    #[test]
    fn rect_union_and_contains() {
        let a = RectI { left: 0, top: 0, right: 10, bottom: 10 };
        let b = RectI { left: 5, top: -5, right: 20, bottom: 8 };
        assert_eq!(a.union(&b), RectI { left: 0, top: -5, right: 20, bottom: 10 });
        assert!(a.contains(0, 0) && !a.contains(10, 10));
        let f = RectF { x: 1.0, y: 1.0, w: 4.0, h: 4.0 };
        assert!(f.contains(1.0, 4.9) && !f.contains(5.0, 2.0));
        assert_eq!(f.inset(1.0), RectF { x: 2.0, y: 2.0, w: 2.0, h: 2.0 });
    }

    #[test]
    fn shoulders_only_on_a_hanging_notch_that_is_not_slim() {
        let hang = IslandCfg { shape: Shape::Hanging, ..Default::default() };
        let float = IslandCfg { shape: Shape::Floating, ..Default::default() };
        assert_eq!(shoulder_dip(&hang, SizeClass::Collapsed), SHOULDER_DIP);
        assert_eq!(shoulder_dip(&hang, SizeClass::Expanded), SHOULDER_DIP);
        assert_eq!(shoulder_dip(&hang, SizeClass::Slim), 0.0);
        assert_eq!(shoulder_dip(&float, SizeClass::Expanded), 0.0);
    }

    #[test]
    fn default_shape_is_the_hanging_notch() {
        assert_eq!(IslandCfg::default().shape, Shape::Hanging);
    }

    #[test]
    fn the_open_island_is_never_too_narrow_for_its_tabs() {
        let width = |w| island_size_dip(&IslandCfg { expanded_w: w, ..IslandCfg::default() }, SizeClass::Expanded).0;
        assert_eq!((width(440.0), width(560.0), width(800.0)), (OPEN_WIDTH_MIN, 560.0, 800.0));
    }
}
