//! What a scrolling tab tells the island about itself, so the island can show
//! a scrollbar and let it be dragged, whatever the tab is.
//!
//! A tab calls `report` while it draws, right where it limits its offset.
//! The island takes it afterwards (`take`) and moves a thin bar, a
//! compositor layer, to match. Nothing here draws.

use std::cell::Cell;

use crate::layout::RectF;

/// How thick the bar is (DIP), and how far it sits from the edge.
pub const THICK: f32 = 3.0;
const EDGE: f32 = 3.0;
const MIN_THUMB: f32 = 24.0;
/// Extra room around the bar that still catches the pointer.
const GRAB: f32 = 6.0;

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct ScrollInfo {
    /// The part of the tab that scrolls.
    pub view: RectF,
    /// How far it is scrolled, and how long all of it is, along its way.
    pub offset: f32,
    pub content: f32,
    /// Scrolls sideways (a strip of cards), not up and down.
    pub horizontal: bool,
    /// How far a notch of the wheel goes.
    pub step: f32,
    /// Shows a bar. Pages that have dots of their own don't.
    pub bar: bool,
}

thread_local! {
    static LAST: Cell<Option<ScrollInfo>> = const { Cell::new(None) };
}

/// A tab says how it is scrolled (called while drawing).
pub fn report(view: RectF, offset: f32, content: f32, horizontal: bool, step: f32) {
    LAST.with(|c| c.set(Some(ScrollInfo { view, offset, content, horizontal, step, bar: true })));
}

/// As `report`, for pages one under the other (a notch is a page): the wheel
/// glides between them, but there is no bar.
pub fn report_paged(view: RectF, offset: f32, content: f32, page: f32) {
    LAST.with(|c| c.set(Some(ScrollInfo { view, offset, content, horizontal: false, step: page, bar: false })));
}

/// What the last drawing reported; forgets it, so a tab that does not scroll
/// reports nothing next time.
pub fn take() -> Option<ScrollInfo> {
    LAST.with(|c| c.take())
}

impl ScrollInfo {
    fn len(&self) -> f32 {
        if self.horizontal { self.view.w } else { self.view.h }
    }

    /// How far it can scroll.
    pub fn max(&self) -> f32 {
        (self.content - self.len()).max(0.0)
    }

    /// The track the thumb runs along: its start and length on the scroll axis.
    fn track(&self) -> (f32, f32) {
        let (start, len) = if self.horizontal { (self.view.x, self.view.w) } else { (self.view.y, self.view.h) };
        (start + EDGE, (len - 2.0 * EDGE).max(1.0))
    }

    /// The thumb's length and where it starts, on the scroll axis.
    fn thumb_span(&self) -> (f32, f32) {
        let (start, track) = self.track();
        let len = (track * self.len() / self.content.max(1.0)).clamp(MIN_THUMB.min(track), track);
        let at = if self.max() > 0.0 { start + (track - len) * (self.offset / self.max()).clamp(0.0, 1.0) } else { start };
        (at, len)
    }

    /// The thumb, or none when everything fits.
    pub fn thumb(&self) -> Option<RectF> {
        if !self.bar || self.max() <= 0.5 {
            return None;
        }
        let (at, len) = self.thumb_span();
        Some(if self.horizontal {
            RectF { x: at, y: self.view.y + self.view.h - EDGE - THICK, w: len, h: THICK }
        } else {
            RectF { x: self.view.x + self.view.w - EDGE - THICK, y: at, w: THICK, h: len }
        })
    }

    /// The pointer is on the thumb, with a little room to spare.
    pub fn grabs(&self, x: f32, y: f32) -> bool {
        self.thumb().is_some_and(|t| RectF { x: t.x - GRAB, y: t.y - GRAB, w: t.w + 2.0 * GRAB, h: t.h + 2.0 * GRAB }.contains(x, y))
    }

    /// Where the pointer is, along the scroll axis.
    pub fn along(&self, x: f32, y: f32) -> f32 {
        if self.horizontal { x } else { y }
    }

    /// Where the thumb starts, on the scroll axis (for grabbing it).
    pub fn thumb_start(&self) -> f32 {
        self.thumb_span().0
    }

    /// The offset that puts the thumb's start at `at`.
    pub fn offset_for(&self, at: f32) -> f32 {
        let (start, track) = self.track();
        let (_, len) = self.thumb_span();
        let room = (track - len).max(1.0);
        ((at - start) / room).clamp(0.0, 1.0) * self.max()
    }

    /// The pointer is over the scrolling part.
    pub fn over(&self, x: f32, y: f32) -> bool {
        self.view.contains(x, y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(offset: f32) -> ScrollInfo {
        ScrollInfo { view: RectF { x: 10.0, y: 50.0, w: 300.0, h: 100.0 }, offset, content: 400.0, horizontal: false, step: 48.0, bar: true }
    }

    #[test]
    fn a_list_that_fits_has_no_thumb() {
        assert!(ScrollInfo { content: 90.0, ..info(0.0) }.thumb().is_none());
    }

    #[test]
    fn the_thumb_runs_from_the_top_to_the_bottom_of_the_track() {
        let (top, end) = (info(0.0).thumb().unwrap(), info(300.0).thumb().unwrap());
        assert!(top.y < end.y && (top.h - end.h).abs() < 0.01);
        assert!((top.y - 53.0).abs() < 0.01);
        assert!((end.y + end.h - 147.0).abs() < 0.01);
        assert_eq!(top.x, 10.0 + 300.0 - 3.0 - THICK);
    }

    #[test]
    fn dragging_the_thumb_maps_back_to_the_offset() {
        let i = info(120.0);
        let back = i.offset_for(i.thumb_start());
        assert!((back - 120.0).abs() < 0.01, "{back}");
        assert_eq!(i.offset_for(-100.0), 0.0);
        assert_eq!(i.offset_for(1000.0), 300.0);
    }

    #[test]
    fn a_strip_scrolls_along_its_bottom() {
        let t = ScrollInfo { horizontal: true, ..info(0.0) }.thumb().unwrap();
        assert!(t.w > t.h && (t.y + t.h - (150.0 - 3.0)).abs() < 0.01);
    }

    #[test]
    fn the_pointer_near_the_thumb_grabs_it() {
        let t = info(0.0).thumb().unwrap();
        assert!(info(0.0).grabs(t.x + 1.0, t.y + 5.0));
        assert!(info(0.0).grabs(t.x - 4.0, t.y + 5.0));
        assert!(!info(0.0).grabs(t.x - 40.0, t.y + 5.0));
    }

    #[test]
    fn pages_have_no_bar_but_still_scroll() {
        report_paged(RectF { x: 0.0, y: 0.0, w: 100.0, h: 80.0 }, 0.0, 160.0, 80.0);
        let i = take().unwrap();
        assert!(i.thumb().is_none() && i.max() == 80.0 && i.step == 80.0);
    }

    #[test]
    fn a_report_is_taken_once() {
        report(RectF::default(), 1.0, 2.0, false, 48.0);
        assert!(take().is_some());
        assert!(take().is_none());
    }
}
