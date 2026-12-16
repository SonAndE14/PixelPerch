//! The Todo tab: a line to write a task in, and the tasks under it. Done
//! ones fold away under "3 done".

use std::path::PathBuf;

use super::{MOST, Todo, ordered, overdue, parse};
use crate::calendar::remind::{self, when_text};
use crate::clipboard::panel::now_unix_ms;
use crate::config::{Rgba, data_dir};
use crate::events::AppEvent;
use crate::i18n::{tr, trf};
use crate::kept;
use crate::layout::RectF;
use crate::log;
use crate::panels::{Ctx, Panel, PanelId};
use crate::ui::field::Field;
use crate::ui::hit::{Action, HitRegion};
use crate::ui::painter::{Align, Painter, TextStyle};

const WRITE_H: f32 = 32.0;
const GAP: f32 = 8.0;
const ROW_H: f32 = 28.0;
const ROW_GAP: f32 = 2.0;
const BOX_W: f32 = 30.0;
const REMOVE_W: f32 = 26.0;
const DUE_W: f32 = 150.0;
const WHEEL_STEP: f32 = 30.0;
const DANGER: Rgba = Rgba(0xFF, 0x6B, 0x62, 0xFF);

const GLYPH_ADD: char = '\u{E710}';
const GLYPH_OPEN: char = '\u{E739}';
const GLYPH_TICKED: char = '\u{E73A}';
const GLYPH_REMOVE: char = '\u{E711}';
const GLYPH_FOLDED: char = '\u{E76C}';
const GLYPH_UNFOLDED: char = '\u{E70D}';

#[derive(Clone, Debug, PartialEq)]
pub enum TodoAction {
    /// Type a new one.
    Write,
    /// Tick a task off, or open it again (its place in the list).
    Toggle(usize),
    Remove(usize),
    /// Fold or unfold the done ones.
    ShowDone,
    ClearDone,
}

#[derive(Default)]
pub struct TodoPanel {
    /// Always in the order shown (`ordered`), so a row's number is its place.
    items: Vec<Todo>,
    /// Where they are kept, once read.
    file: Option<PathBuf>,
    field: Field,
    show_done: bool,
    scroll: f32,
    /// The list as drawn last, to know what the wheel is over.
    list: RectF,
    over_list: bool,
}

fn faint(c: Rgba, a: u8) -> Rgba {
    Rgba(c.0, c.1, c.2, a)
}

impl TodoPanel {
    pub fn new() -> Self {
        Self::default()
    }

    fn load(&mut self, file: PathBuf) {
        self.items = ordered(&kept::load::<Vec<Todo>>(&file));
        self.file = Some(file);
    }

    fn changed(&mut self) {
        self.items = ordered(&self.items);
        let Some(file) = &self.file else { return };
        if let Err(e) = kept::save(file, &self.items) {
            log::debug(&format!("keeping the tasks failed: {e}"));
        }
    }

    /// False when nothing was typed, or no more fit.
    fn add(&mut self, text: &str, now: i64) -> bool {
        let Some((text, due)) = parse(text, now).filter(|_| self.items.len() < MOST) else { return false };
        // The newest wins ties, also when added within the same millisecond.
        let added_ms = (now_unix_ms() as u64).max(self.items.iter().map(|t| t.added_ms + 1).max().unwrap_or(0));
        self.items.push(Todo { text, due, done: false, added_ms });
        self.changed();
        true
    }

    fn toggle(&mut self, i: usize) {
        let Some(t) = self.items.get_mut(i) else { return };
        t.done = !t.done;
        self.changed();
    }

    fn remove(&mut self, i: usize) {
        if i < self.items.len() {
            self.items.remove(i);
            self.changed();
        }
    }

    fn clear_done(&mut self) {
        self.items.retain(|t| !t.done);
        self.show_done = false;
        self.changed();
    }

    fn open_count(&self) -> usize {
        self.items.iter().filter(|t| !t.done).count()
    }

    fn draw_write(&self, p: &mut Painter, r: RectF, now: i64, hits: &mut Vec<HitRegion>) {
        let theme = p.theme.clone();
        p.round_rect(r, r.h / 2.0, faint(theme.text, if self.field.active() { 0x2A } else { 0x17 }));
        p.icon(GLYPH_ADD, RectF { x: r.x + 10.0, w: 14.0, ..r }, 10.0, theme.accent);
        // While typing, the day that is understood shows at the end.
        let when = parse(&self.field.text, now).and_then(|(_, due)| due).filter(|_| self.field.active()).map(|at| format!("{}  ·  Enter", when_text(at, now)));
        let st = TextStyle { size: 11.5, color: theme.subtext, align: Align::Right, ..TextStyle::default() };
        let when_w = when.as_ref().map_or(0.0, |w| p.text_width(w, &st).ceil() + 12.0);
        self.field.draw(p, RectF { x: r.x + 31.0, w: r.w - 43.0 - when_w, ..r }, tr("Add a task, e.g. Pay rent friday"), 12.5);
        if let Some(w) = &when {
            p.text(w, RectF { x: r.x + r.w - 14.0 - when_w, w: when_w, ..r }, &st);
        }
        hits.push(HitRegion { rect: r, action: Action::Todo(TodoAction::Write), drag: false });
    }

    fn draw_task(&self, p: &mut Painter, row: RectF, seen: RectF, i: usize, now: i64, hits: &mut Vec<HitRegion>) {
        let theme = p.theme.clone();
        let t = &self.items[i];
        let tick = RectF { w: BOX_W, ..row };
        p.icon(if t.done { GLYPH_TICKED } else { GLYPH_OPEN }, tick, 14.0, if t.done { theme.accent } else { theme.text });
        let remove = RectF { x: row.x + row.w - REMOVE_W, w: REMOVE_W, ..row };
        p.icon(GLYPH_REMOVE, remove, 10.0, theme.subtext);
        let late = overdue(t, now);
        let due = t.due.filter(|_| !t.done).map(|at| when_text(at, now));
        let due_st = TextStyle { size: 11.5, color: if late { DANGER } else { theme.subtext }, align: Align::Right, ..TextStyle::default() };
        let due_w = due.as_ref().map_or(0.0, |d| (p.text_width(d, &due_st).ceil() + 8.0).min(DUE_W));
        let text_x = row.x + BOX_W + 4.0;
        let text_w = remove.x - text_x - due_w - 6.0;
        let st = TextStyle { size: 13.0, color: if t.done { theme.subtext } else { theme.text }, ..TextStyle::default() };
        p.text(&t.text, RectF { x: text_x, w: text_w, ..row }, &st);
        if let Some(d) = &due {
            p.text(d, RectF { x: remove.x - due_w - 4.0, w: due_w, ..row }, &due_st);
        }
        // The text and the box both tick; only the parts on view are clickable.
        let clip = |r: RectF| RectF { y: seen.y, h: seen.h, ..r };
        hits.push(HitRegion { rect: clip(RectF { w: remove.x - row.x, ..row }), action: Action::Todo(TodoAction::Toggle(i)), drag: false });
        hits.push(HitRegion { rect: clip(remove), action: Action::Todo(TodoAction::Remove(i)), drag: false });
    }

    fn draw_done_line(&self, p: &mut Painter, row: RectF, seen: RectF, hits: &mut Vec<HitRegion>) {
        let theme = p.theme.clone();
        let done = self.items.len() - self.open_count();
        p.icon(if self.show_done { GLYPH_UNFOLDED } else { GLYPH_FOLDED }, RectF { w: BOX_W, ..row }, 10.0, theme.subtext);
        let st = TextStyle { size: 12.0, weight: 600, color: theme.subtext, ..TextStyle::default() };
        p.text(&trf("{} done", &[&done]), RectF { x: row.x + BOX_W + 4.0, w: row.w - BOX_W - 90.0, ..row }, &st);
        let fold = RectF { y: seen.y, h: seen.h, w: row.w - 80.0, ..row };
        hits.push(HitRegion { rect: fold, action: Action::Todo(TodoAction::ShowDone), drag: false });
        if self.show_done {
            let b = RectF { x: row.x + row.w - 70.0, y: row.y + 3.0, w: 66.0, h: row.h - 6.0 };
            p.round_rect(b, b.h / 2.0, faint(theme.text, 0x1C));
            p.text(tr("Clear"), b, &TextStyle { size: 11.5, weight: 600, color: theme.text, align: Align::Center, ..TextStyle::default() });
            hits.push(HitRegion { rect: RectF { y: seen.y.max(b.y), h: b.h.min(seen.h), ..b }, action: Action::Todo(TodoAction::ClearDone), drag: false });
        }
    }

    fn draw_list(&mut self, p: &mut Painter, list: RectF, now: i64, hits: &mut Vec<HitRegion>) {
        let theme = p.theme.clone();
        self.list = list;
        if self.items.is_empty() {
            let st = TextStyle { size: 12.5, color: theme.subtext, align: Align::Center, ..TextStyle::default() };
            p.text(tr("Nothing to do"), RectF { h: ROW_H, ..list }, &st);
            return;
        }
        let open = self.open_count();
        let done = self.items.len() - open;
        // The open tasks, the "done" line, and the done tasks while unfolded.
        let rows: Vec<Option<usize>> = (0..open).map(Some).chain((done > 0).then_some(None)).chain((open..self.items.len()).filter(|_| self.show_done).map(Some)).collect();
        let all = rows.len() as f32 * (ROW_H + ROW_GAP) - ROW_GAP;
        self.scroll = self.scroll.min(all - list.h).max(0.0);
        crate::ui::scroll::report(list, self.scroll, all, false, WHEEL_STEP);
        p.push_clip(list);
        for (k, what) in rows.iter().enumerate() {
            let row = RectF { y: list.y + k as f32 * (ROW_H + ROW_GAP) - self.scroll, h: ROW_H, ..list };
            if row.y + row.h <= list.y || row.y >= list.y + list.h {
                continue;
            }
            let top = row.y.max(list.y);
            let seen = RectF { y: top, h: (row.y + row.h).min(list.y + list.h) - top, ..row };
            match what {
                Some(i) => self.draw_task(p, row, seen, *i, now, hits),
                None => self.draw_done_line(p, row, seen, hits),
            }
        }
        p.pop_clip();
    }
}

impl Panel for TodoPanel {
    fn id(&self) -> PanelId {
        PanelId::Todo
    }

    fn on_open(&mut self, _ctx: &mut Ctx) {
        if self.file.is_none() {
            self.load(data_dir().join("todos.json"));
        }
    }

    fn on_close(&mut self, _ctx: &mut Ctx) {
        self.field.release();
        self.scroll = 0.0;
    }

    fn draw(&mut self, p: &mut Painter, area: RectF, hits: &mut Vec<HitRegion>) {
        let now = remind::now();
        self.draw_write(p, RectF { h: WRITE_H, ..area }, now, hits);
        let list = RectF { y: area.y + WRITE_H + GAP, h: area.h - WRITE_H - GAP, ..area };
        self.draw_list(p, list, now, hits);
    }

    fn on_action(&mut self, a: &Action, ctx: &mut Ctx) -> bool {
        let Action::Todo(a) = a else { return false };
        match a {
            TodoAction::Write => self.field.focus(ctx.hwnd),
            TodoAction::Toggle(i) => self.toggle(*i),
            TodoAction::Remove(i) => self.remove(*i),
            TodoAction::ShowDone => self.show_done = !self.show_done,
            TodoAction::ClearDone => self.clear_done(),
        }
        true
    }

    fn on_event(&mut self, _e: &AppEvent, _ctx: &mut Ctx) -> bool {
        false
    }

    fn on_char(&mut self, c: char, _ctx: &mut Ctx) -> bool {
        if !self.field.active() {
            return false;
        }
        match c {
            '\r' => {
                let text = self.field.text.clone();
                if self.add(&text, remind::now()) {
                    self.field.text.clear();
                }
            }
            '\u{1b}' if self.field.text.is_empty() => self.field.release(),
            c => self.field.type_char(c),
        }
        true
    }

    fn on_hover(&mut self, x: f32, y: f32) {
        self.over_list = self.list.contains(x, y);
    }

    fn holds_open(&self) -> bool {
        self.field.has_keyboard()
    }

    fn smooth_wheel(&self) -> bool {
        true
    }

    fn set_scroll(&mut self, v: f32) {
        self.scroll = v;
    }

    fn on_wheel(&mut self, delta: i32) -> bool {
        if !self.over_list {
            return false;
        }
        self.scroll -= delta as f32 / 120.0 * WHEEL_STEP;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::words::DAY_MIN;

    /// A Monday, 14:05, in minutes of local time.
    const NOW: i64 = 20_794 * DAY_MIN + 14 * 60 + 5;

    fn panel(name: &str) -> TodoPanel {
        let mut t = TodoPanel::new();
        t.load(kept::test_file(name));
        t
    }

    fn texts(t: &TodoPanel) -> Vec<(&str, bool)> {
        t.items.iter().map(|i| (i.text.as_str(), i.done)).collect()
    }

    #[test]
    fn what_is_added_is_there_next_time() {
        let mut t = panel("todo-again");
        assert!(t.add("buy milk", NOW));
        assert!(t.add("pay rent friday", NOW));
        assert!(!t.add("   ", NOW));
        drop(t);
        let t = panel("todo-again");
        assert_eq!(texts(&t), [("Pay rent", false), ("buy milk", false)]);
        std::fs::remove_file(kept::test_file("todo-again")).unwrap();
    }

    #[test]
    fn ticking_moves_a_task_to_done_and_back() {
        let mut t = panel("todo-tick");
        t.add("a", NOW);
        t.add("b", NOW);
        // "b" is the newest, so it is first.
        t.toggle(0);
        assert_eq!(texts(&t), [("a", false), ("b", true)]);
        t.toggle(1);
        assert_eq!(texts(&t), [("b", false), ("a", false)]);
        t.toggle(9);
        assert_eq!(t.items.len(), 2);
        std::fs::remove_file(kept::test_file("todo-tick")).unwrap();
    }

    #[test]
    fn clearing_removes_only_done_tasks() {
        let mut t = panel("todo-clear");
        for s in ["a", "b", "c"] {
            t.add(s, NOW);
        }
        t.toggle(0);
        t.toggle(0);
        t.clear_done();
        assert_eq!(texts(&t), [("a", false)]);
        t.remove(0);
        t.remove(0);
        assert!(t.items.is_empty());
        std::fs::remove_file(kept::test_file("todo-clear")).unwrap();
    }

    #[test]
    fn no_more_than_the_most_are_taken() {
        let mut t = TodoPanel::new();
        t.items = (0..MOST).map(|i| Todo { text: i.to_string(), due: None, done: false, added_ms: 0 }).collect();
        assert!(!t.add("one too many", NOW));
    }

    #[test]
    #[ignore = "a picture for the README"]
    fn picture_todo() {
        let now = remind::now();
        let mut t = TodoPanel::new();
        let ms = now_unix_ms() as u64;
        t.items = ordered(&[
            Todo { text: "Pay rent".into(), due: Some(now + 3 * DAY_MIN), done: false, added_ms: ms },
            Todo { text: "Call the dentist".into(), due: Some(now - 60), done: false, added_ms: ms },
            Todo { text: "Buy a birthday present for Mira".into(), due: None, done: false, added_ms: ms },
            Todo { text: "Water the plants".into(), due: None, done: true, added_ms: ms },
            Todo { text: "Send the report".into(), due: None, done: true, added_ms: ms },
        ]);
        crate::ui::painter::shot::tab(PanelId::Todo, |p, area, hits| t.draw(p, area, hits));
    }
}
