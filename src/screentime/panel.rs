//! The Screen time tab: the week at the left, its apps at the right.

use std::collections::HashMap;
use std::ops::RangeInclusive;

use windows::Win32::Graphics::Direct2D::ID2D1Bitmap1;

use super::watch::Counter;
use super::{DAYS, Log, MINUTE, Used, time_text, week};
use crate::calendar::dates::{Day, distance};
use crate::clipboard::panel::{clear_confirmed, tick_ms};
use crate::config::{Rgba, data_dir};
use crate::events::AppEvent;
use crate::layout::RectF;
use crate::panels::{Ctx, Panel, PanelId};
use crate::render::image::exe_icon;
use crate::ui::hit::{Action, HitRegion};
use crate::ui::painter::{Align, Painter, TextStyle};
use crate::i18n::{tr, trf};

const LEFT_W: f32 = 206.0;
const GAP: f32 = 18.0;
const PILL_H: f32 = 26.0;
const ROW_H: f32 = 36.0;
const ICON: f32 = 20.0;
const LABEL_H: f32 = 16.0;
/// Beside each app's bar: how long it ran in the background.
const BEHIND_W: f32 = 138.0;
const BAR_W: f32 = 18.0;
/// Apps listed at most; the rest are seconds.
const MOST: usize = 30;
/// Shown again this often while open.
const TICK_MS: u32 = 5000;
const DANGER: Rgba = Rgba(0xFF, 0x6B, 0x62, 0xFF);

const GLYPH_APP: char = '\u{E7AC}';
const GLYPH_DELETE: char = '\u{E74D}';
const GLYPH_TIME: char = '\u{E823}';

#[derive(Clone, Debug, PartialEq)]
pub enum TimeAction {
    /// A day (its number).
    Day(i64),
    Today,
    Week,
    /// Forget everything; only the second click does it.
    Clear,
}

/// What is looked at.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Shown {
    #[default]
    Today,
    Day(i64),
    Week,
}

pub struct TimePanel {
    /// None only for pictures and tests.
    counter: Option<Counter>,
    log: Log,
    shown: Shown,
    icons: HashMap<String, Option<ID2D1Bitmap1>>,
    scroll: f32,
    clear_armed: Option<u64>,
}

fn faint(c: Rgba, a: u8) -> Rgba {
    Rgba(c.0, c.1, c.2, a)
}

impl TimePanel {
    /// It is counted from the start, whether the tab is opened or not.
    pub fn new() -> Self {
        TimePanel { counter: Some(Counter::start(data_dir().join("screentime.json"))), ..Self::bare() }
    }

    fn bare() -> Self {
        TimePanel { counter: None, log: Log::default(), shown: Shown::Today, icons: HashMap::new(), scroll: 0.0, clear_armed: None }
    }

    /// The days looked at.
    fn days(&self, today: i64) -> RangeInclusive<i64> {
        match self.shown {
            Shown::Today => today..=today,
            Shown::Day(d) => d..=d,
            Shown::Week => week(today),
        }
    }

    fn read(&mut self, ctx: &Ctx) {
        let Some(c) = &self.counter else { return };
        self.log = c.log();
        for Used { name, .. } in self.log.apps(week(Day::today().number())).iter().take(MOST) {
            if !self.icons.contains_key(name) {
                let icon = self.log.exe(name).and_then(|exe| exe_icon(ctx.dev, exe).ok());
                self.icons.insert(name.clone(), icon);
            }
        }
    }

    fn draw_head(&self, p: &mut Painter, r: RectF, today: i64, hits: &mut Vec<HitRegion>) {
        let theme = p.theme.clone();
        let mut x = r.x;
        let pills = [(tr("Today"), TimeAction::Today, self.shown == Shown::Today || self.shown == Shown::Day(today)), (tr("7 days"), TimeAction::Week, self.shown == Shown::Week)];
        for (label, action, on) in pills {
            let st = TextStyle { size: 12.0, weight: 600, color: if on { theme.text } else { theme.subtext }, align: Align::Center, ..TextStyle::default() };
            let b = RectF { x, w: p.text_width(label, &st).ceil() + 24.0, h: PILL_H, ..r };
            if on {
                p.round_rect(b, b.h / 2.0, faint(theme.text, 0x1F));
            }
            p.text(label, b, &st);
            hits.push(HitRegion { rect: b, action: Action::Time(action), drag: false });
            x += b.w + 4.0;
        }
        let end = r.x + r.w;
        let bin = if clear_confirmed(self.clear_armed, tick_ms()) {
            let st = TextStyle { size: 12.0, weight: 600, color: DANGER, align: Align::Center, ..TextStyle::default() };
            let w = (p.text_width(tr("Clear?"), &st).ceil() + 20.0).max(66.0);
            let b = RectF { x: end - w, w, h: PILL_H, ..r };
            p.round_rect(b, b.h / 2.0, faint(DANGER, 0x33));
            p.text(tr("Clear?"), b, &st);
            b
        } else {
            let b = RectF { x: end - 26.0, w: 26.0, h: PILL_H, ..r };
            p.icon(GLYPH_DELETE, b, 12.0, theme.subtext);
            b
        };
        hits.push(HitRegion { rect: bin, action: Action::Time(TimeAction::Clear), drag: false });
    }

    fn draw_total(&self, p: &mut Painter, r: RectF, today: i64) {
        let theme = p.theme.clone();
        let total = self.log.total(self.days(today));
        p.text(&time_text(total), RectF { h: 34.0, ..r }, &TextStyle { size: 25.0, weight: 600, color: theme.text, ..TextStyle::default() });
        let about = match self.shown {
            Shown::Week => trf("{} a day", &[&time_text(total / self.log.used_days(week(today)).max(1) as u64)]),
            Shown::Today => Day::from_number(today).text("dddd d MMMM"),
            Shown::Day(d) => format!("{}, {}", Day::from_number(d).text("dddd"), distance(Day::from_number(d), Day::from_number(today)).to_lowercase()),
        };
        p.text(&about, RectF { y: r.y + 33.0, h: 18.0, ..r }, &TextStyle { size: 12.0, color: theme.subtext, ..TextStyle::default() });
    }

    /// The last days as bars; a click shows one's apps.
    fn draw_days(&self, p: &mut Painter, r: RectF, today: i64, hits: &mut Vec<HitRegion>) {
        let theme = p.theme.clone();
        let days: Vec<(i64, u64)> = week(today).map(|d| (d, self.log.total(d..=d))).collect();
        let most = days.iter().map(|d| d.1).max().unwrap_or(0).max(1) as f32;
        let w = r.w / DAYS as f32;
        let room = r.h - LABEL_H - 4.0;
        for (i, (d, ms)) in days.into_iter().enumerate() {
            let cell = RectF { x: r.x + i as f32 * w, w, ..r };
            let on = self.days(today).contains(&d);
            let h = (ms as f32 / most * room).max(3.0);
            let bar = RectF { x: cell.x + (w - BAR_W) / 2.0, y: r.y + room - h, w: BAR_W, h };
            let color = if ms == 0 { faint(theme.text, 0x1C) } else if on { theme.accent } else { faint(theme.text, 0x40) };
            p.round_rect(bar, (BAR_W / 3.0).min(h / 2.0), color);
            let st = TextStyle { size: 11.0, weight: if on { 600 } else { 400 }, color: if on { theme.text } else { theme.subtext }, align: Align::Center, ..TextStyle::default() };
            p.text(&Day::from_number(d).text("ddd"), RectF { y: r.y + r.h - LABEL_H, h: LABEL_H, ..cell }, &st);
            hits.push(HitRegion { rect: cell, action: Action::Time(TimeAction::Day(d)), drag: false });
        }
    }

    fn draw_apps(&mut self, p: &mut Painter, r: RectF, today: i64) {
        let theme = p.theme.clone();
        let apps = self.log.apps(self.days(today));
        let Some(most) = apps.first().map(|a| a.front.max(1) as f32) else {
            let mid = r.y + r.h / 2.0;
            let st = TextStyle { size: 13.5, weight: 600, color: theme.text, align: Align::Center, ..TextStyle::default() };
            p.icon(GLYPH_TIME, RectF { y: mid - 44.0, h: 30.0, ..r }, 24.0, theme.subtext);
            p.text(tr("Nothing counted here yet"), RectF { y: mid - 6.0, h: 20.0, ..r }, &st);
            p.text(tr("It stays on your PC. Off in Settings, Tabs."), RectF { y: mid + 14.0, h: 18.0, ..r }, &TextStyle { size: 12.0, weight: 400, color: theme.subtext, ..st });
            return;
        };
        let shown = apps.len().min(MOST);
        let any_behind = apps.iter().any(|a| a.behind >= MINUTE);
        self.scroll = self.scroll.min(shown as f32 * ROW_H - r.h).max(0.0);
        crate::ui::scroll::report(r, self.scroll, shown as f32 * ROW_H, false, ROW_H);
        p.push_clip(r);
        for (i, Used { name, front, behind }) in apps.iter().take(shown).enumerate() {
            let row = RectF { y: r.y + i as f32 * ROW_H - self.scroll, h: ROW_H, ..r };
            if row.y + row.h <= r.y || row.y >= r.y + r.h {
                continue;
            }
            let icon = RectF { x: row.x, y: row.y + (ROW_H - ICON) / 2.0 - 1.0, w: ICON, h: ICON };
            match self.icons.get(name).and_then(Option::as_ref) {
                Some(b) => p.scaled_image(b, icon),
                None => p.icon(GLYPH_APP, icon, 16.0, theme.subtext),
            }
            let st = TextStyle { size: 12.5, color: theme.text, ..TextStyle::default() };
            let (x, words) = (row.x + ICON + 10.0, time_text(*front));
            let soft = TextStyle { size: 12.0, color: theme.subtext, align: Align::Right, ..st };
            let tw = p.text_width(&words, &soft).ceil() + 2.0;
            let line = RectF { x, y: row.y + 3.0, w: row.x + row.w - x, h: 18.0 };
            p.text(name, RectF { w: line.w - tw - 8.0, ..line }, &st);
            p.text(&words, RectF { x: line.x + line.w - tw, w: tw, ..line }, &soft);
            if *behind >= MINUTE {
                let st = TextStyle { size: 11.0, ..soft };
                p.text(&trf("+{} background", &[&time_text(*behind)]), RectF { x: line.x + line.w - BEHIND_W, y: row.y + 18.0, w: BEHIND_W, h: 15.0 }, &st);
            }
            let w = if any_behind { line.w - BEHIND_W - 8.0 } else { line.w };
            p.progress(RectF { x, y: row.y + 24.0, w, h: 3.0 }, *front as f32 / most, theme.accent);
        }
        p.pop_clip();
    }
}

impl Panel for TimePanel {
    fn id(&self) -> PanelId {
        PanelId::ScreenTime
    }

    fn on_open(&mut self, ctx: &mut Ctx) {
        self.read(ctx);
        self.shown = Shown::Today;
        self.scroll = 0.0;
    }

    fn on_close(&mut self, _ctx: &mut Ctx) {
        self.clear_armed = None;
    }

    fn draw(&mut self, p: &mut Painter, area: RectF, hits: &mut Vec<HitRegion>) {
        let today = Day::today().number();
        if let Some(c) = &self.counter {
            self.log = c.log();
        }
        self.clear_armed = self.clear_armed.filter(|t| clear_confirmed(Some(*t), tick_ms()));
        let left = RectF { w: LEFT_W, ..area };
        self.draw_head(p, left, today, hits);
        self.draw_total(p, RectF { x: left.x + 2.0, y: left.y + PILL_H + 8.0, w: left.w - 2.0, ..left }, today);
        let top = PILL_H + 8.0 + 58.0;
        self.draw_days(p, RectF { y: left.y + top, h: left.h - top, ..left }, today, hits);
        let x = area.x + LEFT_W + GAP;
        self.draw_apps(p, RectF { x, w: area.x + area.w - x, ..area }, today);
    }

    fn on_action(&mut self, a: &Action, ctx: &mut Ctx) -> bool {
        let Action::Time(a) = a else { return false };
        self.scroll = 0.0;
        match a {
            TimeAction::Today => self.shown = Shown::Today,
            TimeAction::Week => self.shown = Shown::Week,
            TimeAction::Day(d) if *d == Day::today().number() => self.shown = Shown::Today,
            TimeAction::Day(d) => self.shown = Shown::Day(*d),
            TimeAction::Clear if !clear_confirmed(self.clear_armed, tick_ms()) => self.clear_armed = Some(tick_ms()),
            TimeAction::Clear => {
                self.clear_armed = None;
                self.counter.iter().for_each(Counter::clear);
            }
        }
        self.read(ctx);
        true
    }

    fn on_event(&mut self, _e: &AppEvent, _ctx: &mut Ctx) -> bool {
        false
    }

    fn tick_ms(&self) -> Option<u32> {
        Some(if self.clear_armed.is_some() { 500 } else { TICK_MS })
    }

    fn smooth_wheel(&self) -> bool {
        true
    }

    fn set_scroll(&mut self, v: f32) {
        self.scroll = v;
    }

    fn on_wheel(&mut self, delta: i32) -> bool {
        self.scroll -= delta as f32 / 120.0 * ROW_H;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screentime::App;
    use crate::ui::painter::shot;

    #[test]
    fn a_day_the_week_or_today() {
        let mut t = TimePanel::bare();
        assert_eq!(t.days(100), 100..=100);
        t.shown = Shown::Day(97);
        assert_eq!(t.days(100), 97..=97);
        t.shown = Shown::Week;
        assert_eq!(t.days(100), 94..=100);
    }

    fn filled(p: &mut Painter) -> TimePanel {
        let mut t = TimePanel::bare();
        let today = Day::today().number();
        let apps = [
            ("Browser", '\u{E774}', Rgba(0x2B, 0x7C, 0xD3, 0xFF), 124),
            ("Code editor", '\u{E943}', Rgba(0x3A, 0x8F, 0xB7, 0xFF), 96),
            ("Chat", '\u{E8BD}', Rgba(0x58, 0x65, 0xF2, 0xFF), 41),
            ("Space Racer: Anniversary Edition Remastered", '\u{E7FC}', Rgba(0xD2, 0x5B, 0x3B, 0xFF), 35),
            ("Music", '\u{E8D6}', Rgba(0x1D, 0xA8, 0x5A, 0xFF), 18),
            ("Photos", '\u{EB9F}', Rgba(0xE0, 0x9A, 0x38, 0xFF), 7),
            ("Notepad", '\u{E70B}', Rgba(0x6C, 0x74, 0x80, 0xFF), 0),
        ];
        for (back, part) in [(6, 60), (5, 85), (4, 40), (3, 110), (2, 75), (1, 125), (0, 100)] {
            for (name, _, _, minutes) in apps {
                t.log.add(today - back, &App { name: name.into(), exe: String::new() }, minutes * 600 * part);
            }
        }
        for (name, minutes) in [("Chat", 185), ("Music", 142), ("Browser", 75), ("Code editor", 34)] {
            t.log.add_behind(today, name, minutes * 60_000);
        }
        for (name, glyph, c, _) in apps {
            let icon = shot::app_icon(p, 40, glyph, c);
            t.icons.insert(name.into(), Some(icon));
        }
        t
    }

    #[test]
    #[ignore = "a picture for the README"]
    fn picture_screentime() {
        shot::tab(PanelId::ScreenTime, |p, area, hits| filled(p).draw(p, area, hits));
    }

    /// Its other looks: empty at the small width, the week at the usual.
    #[test]
    #[ignore = "pictures to look at"]
    fn look_screentime() {
        let small = std::env::var("NP_WIDTH").is_ok_and(|w| w == "520");
        shot::tab(PanelId::ScreenTime, |p, area, hits| {
            let mut t = if small { TimePanel::bare() } else { filled(p) };
            t.shown = if small { Shown::Today } else { Shown::Week };
            t.draw(p, area, hits);
        });
    }
}
