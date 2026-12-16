//! The notes at the left, the open one at the right, ready to write in.

use std::path::PathBuf;

use windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY;

use super::{MOST, Note, tidied};
use crate::clipboard::panel::{clear_confirmed, now_unix_ms, relative_time, tick_ms};
use crate::config::{Rgba, data_dir};
use crate::events::AppEvent;
use crate::i18n::{tr, trf};
use crate::kept;
use crate::layout::RectF;
use crate::log;
use crate::panels::{Ctx, Panel, PanelId};
use crate::ui::hit::{Action, HitRegion};
use crate::ui::painter::{Align, Painter, TextStyle};
use crate::ui::textbox::TextBox;

const LIST_W: f32 = 158.0;
const GAP: f32 = 10.0;
const ROW_H: f32 = 30.0;
const ROW_GAP: f32 = 3.0;
const RADIUS: f32 = 14.0;
const PAD: f32 = 12.0;
const FOOT_H: f32 = 22.0;
const TEXT: f32 = 13.5;
const WHEEL_STEP: f32 = 33.0;
/// What was written is kept this long after at the latest.
const SAVE_MS: u64 = 1000;
const DANGER: Rgba = Rgba(0xFF, 0x6B, 0x62, 0xFF);

const GLYPH_NEW: char = '\u{E710}';
const GLYPH_DELETE: char = '\u{E74D}';

#[derive(Clone, Debug, PartialEq)]
pub enum NoteAction {
    New,
    Open(usize),
    /// The open one; only the second click does it.
    Delete,
}

#[derive(Default)]
pub struct NotesPanel {
    notes: Vec<Note>,
    open: usize,
    text: TextBox,
    /// Where they are kept, once read.
    file: Option<PathBuf>,
    /// Written in since it was saved.
    dirty: bool,
    saved_at: u64,
    delete_armed: Option<u64>,
    scroll: f32,
    /// The list as drawn last, to know what the wheel is over.
    list: RectF,
    over_list: bool,
}

fn faint(c: Rgba, a: u8) -> Rgba {
    Rgba(c.0, c.1, c.2, a)
}

impl NotesPanel {
    pub fn new() -> Self {
        Self::default()
    }

    fn load(&mut self, file: PathBuf) {
        self.notes = tidied(&kept::load::<Vec<Note>>(&file));
        self.file = Some(file);
        self.open_note(0);
    }

    /// There always is an open one: a blank one when there are none.
    fn open_note(&mut self, i: usize) {
        if self.notes.is_empty() {
            self.notes.push(Note { text: String::new(), at_ms: now_unix_ms() });
        }
        self.open = i.min(self.notes.len() - 1);
        self.text.set(&self.notes[self.open].text);
        self.delete_armed = None;
    }

    /// Takes what is in the text box over into the open note.
    fn written(&mut self) {
        let Some(n) = self.notes.get_mut(self.open) else { return };
        if n.text != self.text.text() {
            *n = Note { text: self.text.text().to_string(), at_ms: now_unix_ms() };
            self.dirty = true;
        }
    }

    fn save(&mut self, at_once: bool) {
        if !self.dirty || (!at_once && tick_ms().saturating_sub(self.saved_at) < SAVE_MS) {
            return;
        }
        let Some(file) = &self.file else { return };
        self.saved_at = tick_ms();
        match kept::save(file, &tidied(&self.notes)) {
            Ok(()) => self.dirty = false,
            Err(e) => log::debug(&format!("keeping the notes failed: {e}")),
        }
    }

    fn new_note(&mut self) {
        if self.notes.iter().filter(|n| !n.is_blank()).count() >= MOST {
            return;
        }
        self.notes.retain(|n| !n.is_blank());
        self.notes.insert(0, Note { text: String::new(), at_ms: now_unix_ms() });
        self.scroll = 0.0;
        self.open_note(0);
    }

    fn delete(&mut self) {
        if !clear_confirmed(self.delete_armed, tick_ms()) {
            self.delete_armed = Some(tick_ms());
            return;
        }
        self.notes.remove(self.open);
        self.dirty = true;
        self.open_note(self.open);
        self.save(true);
    }

    fn draw_list(&mut self, p: &mut Painter, r: RectF, hits: &mut Vec<HitRegion>) {
        let theme = p.theme.clone();
        let new = RectF { h: ROW_H, ..r };
        p.round_rect(new, ROW_H / 2.0, faint(theme.text, 0x1C));
        p.icon(GLYPH_NEW, RectF { x: new.x + 10.0, w: 16.0, ..new }, 11.0, theme.accent);
        let full = self.notes.iter().filter(|n| !n.is_blank()).count() >= MOST;
        p.text(if full { tr("No more fit") } else { tr("New note") }, RectF { x: new.x + 34.0, w: new.w - 40.0, ..new }, &TextStyle { size: 12.5, weight: 600, color: theme.text, ..TextStyle::default() });
        hits.push(HitRegion { rect: new, action: Action::Note(NoteAction::New), drag: false });

        let list = RectF { y: r.y + ROW_H + 6.0, h: r.h - ROW_H - 6.0, ..r };
        self.list = list;
        let all = self.notes.len() as f32 * (ROW_H + ROW_GAP) - ROW_GAP;
        self.scroll = self.scroll.min(all - list.h).max(0.0);
        crate::ui::scroll::report(list, self.scroll, all, false, WHEEL_STEP);
        p.push_clip(list);
        for (i, n) in self.notes.iter().enumerate() {
            let row = RectF { y: list.y + i as f32 * (ROW_H + ROW_GAP) - self.scroll, h: ROW_H, ..list };
            if row.y + row.h <= list.y || row.y >= list.y + list.h {
                continue;
            }
            let on = i == self.open;
            if on {
                p.round_rect(row, 9.0, faint(theme.text, 0x1C));
            }
            let color = if on { theme.text } else { theme.subtext };
            p.text(n.title(), RectF { x: row.x + 12.0, w: row.w - 20.0, ..row }, &TextStyle { size: 12.5, weight: if on { 600 } else { 400 }, color, ..TextStyle::default() });
            let top = row.y.max(list.y);
            let seen = RectF { y: top, h: (row.y + row.h).min(list.y + list.h) - top, ..row };
            hits.push(HitRegion { rect: seen, action: Action::Note(NoteAction::Open(i)), drag: false });
        }
        p.pop_clip();
    }

    fn draw_note(&mut self, p: &mut Painter, r: RectF, hits: &mut Vec<HitRegion>) {
        let theme = p.theme.clone();
        p.round_rect(r, RADIUS, faint(theme.text, if self.text.keys.active() { 0x1C } else { 0x12 }));
        let foot = RectF { x: r.x + PAD, y: r.y + r.h - FOOT_H - 6.0, w: r.w - 2.0 * PAD, h: FOOT_H };
        let area = RectF { x: r.x + PAD, y: r.y + PAD - 2.0, w: r.w - 2.0 * PAD, h: foot.y - r.y - PAD - 2.0 };
        self.text.draw(p, area, tr("Write something down…"), TEXT);
        let Some(n) = self.notes.get(self.open).filter(|n| !n.is_blank()) else { return };
        let small = TextStyle { size: 11.0, color: theme.subtext, ..TextStyle::default() };
        let now = now_unix_ms();
        let words = if now - n.at_ms < 60_000 { tr("Saved just now").to_string() } else { trf("Saved {} ago", &[&relative_time(now, n.at_ms)]) };
        p.text(if self.dirty { "…" } else { &words }, RectF { w: foot.w - 110.0, ..foot }, &small);
        let bin = if clear_confirmed(self.delete_armed, tick_ms()) {
            let b = RectF { x: foot.x + foot.w - 96.0, w: 100.0, ..foot };
            p.round_rect(b, b.h / 2.0, faint(DANGER, 0x33));
            p.text(tr("Delete it?"), b, &TextStyle { weight: 600, color: DANGER, align: Align::Center, ..small });
            b
        } else {
            let b = RectF { x: foot.x + foot.w - 20.0, w: 24.0, ..foot };
            p.icon(GLYPH_DELETE, b, 12.0, theme.subtext);
            b
        };
        hits.push(HitRegion { rect: bin, action: Action::Note(NoteAction::Delete), drag: false });
    }
}

impl Panel for NotesPanel {
    fn id(&self) -> PanelId {
        PanelId::Notes
    }

    fn on_open(&mut self, _ctx: &mut Ctx) {
        if self.file.is_none() {
            self.load(data_dir().join("notes.json"));
        }
    }

    fn on_close(&mut self, _ctx: &mut Ctx) {
        self.text.keys.release();
        self.written();
        self.save(true);
        // In order again next time, with the same one open.
        let same = self.notes.get(self.open).cloned();
        self.notes = tidied(&self.notes);
        self.open = same.and_then(|s| self.notes.iter().position(|n| *n == s)).unwrap_or(0);
        self.open_note(self.open);
        self.scroll = 0.0;
    }

    fn draw(&mut self, p: &mut Painter, area: RectF, hits: &mut Vec<HitRegion>) {
        self.save(false);
        self.delete_armed = self.delete_armed.filter(|t| clear_confirmed(Some(*t), tick_ms()));
        self.draw_list(p, RectF { w: LIST_W, ..area }, hits);
        self.draw_note(p, RectF { x: area.x + LIST_W + GAP, w: area.w - LIST_W - GAP, ..area }, hits);
    }

    fn on_action(&mut self, a: &Action, ctx: &mut Ctx) -> bool {
        let Action::Note(a) = a else { return false };
        self.written();
        match a {
            NoteAction::New => {
                self.new_note();
                self.text.keys.focus(ctx.hwnd);
            }
            NoteAction::Open(i) => self.open_note(*i),
            NoteAction::Delete => self.delete(),
        }
        true
    }

    fn on_event(&mut self, _e: &AppEvent, _ctx: &mut Ctx) -> bool {
        false
    }

    /// Only until what was written is kept, or the question is gone.
    fn tick_ms(&self) -> Option<u32> {
        (self.dirty || self.delete_armed.is_some()).then_some(500)
    }

    fn on_char(&mut self, c: char, ctx: &mut Ctx) -> bool {
        if !self.text.keys.active() {
            return false;
        }
        if c == '\u{1b}' {
            self.text.keys.release();
            return true;
        }
        self.text.on_char(c, ctx.hwnd);
        self.written();
        true
    }

    fn on_key(&mut self, key: VIRTUAL_KEY, _ctx: &mut Ctx) -> bool {
        let meant = self.text.keys.active() && self.text.on_key(key);
        self.written();
        meant
    }

    fn on_press(&mut self, x: f32, y: f32, ctx: &mut Ctx) -> bool {
        if !self.text.press(x, y) {
            return false;
        }
        self.text.keys.focus(ctx.hwnd);
        true
    }

    fn on_press_move(&mut self, x: f32, y: f32) {
        self.text.drag(x, y);
    }

    fn on_hover(&mut self, x: f32, y: f32) {
        self.over_list = self.list.contains(x, y);
    }

    fn holds_open(&self) -> bool {
        self.text.keys.has_keyboard()
    }

    fn smooth_wheel(&self) -> bool {
        true
    }

    fn set_scroll(&mut self, v: f32) {
        self.scroll = v;
    }

    fn on_wheel(&mut self, delta: i32) -> bool {
        if self.over_list {
            self.scroll -= delta as f32 / 120.0 * WHEEL_STEP;
        } else {
            self.text.on_wheel(delta);
        }
        true
    }
}

impl Drop for NotesPanel {
    fn drop(&mut self) {
        self.written();
        self.save(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::HWND;

    fn panel(name: &str) -> NotesPanel {
        let mut n = NotesPanel::new();
        n.load(kept::test_file(name));
        n
    }

    fn write(n: &mut NotesPanel, s: &str) {
        s.chars().for_each(|c| n.text.on_char(c, HWND::default()));
        n.written();
    }

    fn titles(n: &NotesPanel) -> Vec<&str> {
        n.notes.iter().map(Note::title).collect()
    }

    #[test]
    fn what_is_written_is_there_again_next_time() {
        let mut n = panel("notes-again");
        write(&mut n, "Milk");
        n.new_note();
        write(&mut n, "Call\nthe bank");
        drop(n);
        let n = panel("notes-again");
        assert_eq!(titles(&n).len(), 2);
        assert!(titles(&n).contains(&"Call") && titles(&n).contains(&"Milk"));
        std::fs::remove_file(kept::test_file("notes-again")).unwrap();
    }

    #[test]
    fn new_ones_dont_pile_up_while_blank() {
        let mut n = panel("notes-blank");
        n.new_note();
        n.new_note();
        assert_eq!(n.notes.len(), 1);
        write(&mut n, "a");
        n.new_note();
        assert_eq!((n.notes.len(), n.open), (2, 0));
        n.dirty = false;
    }

    #[test]
    fn deleting_asks_first_and_opens_the_next() {
        let mut n = panel("notes-delete");
        write(&mut n, "a");
        n.new_note();
        write(&mut n, "b");
        n.delete();
        assert_eq!(n.notes.len(), 2);
        n.delete();
        assert_eq!((titles(&n), n.text.text()), (vec!["a"], "a"));
        n.delete();
        n.delete();
        assert_eq!((n.notes.len(), n.text.text()), (1, ""));
        std::fs::remove_file(kept::test_file("notes-delete")).unwrap();
    }

    #[test]
    #[ignore = "a picture for the README"]
    fn picture_notes() {
        let ago = |text: &str, m: i64| Note { text: text.into(), at_ms: now_unix_ms() - m * 60_000 };
        let mut n = NotesPanel::new();
        n.notes = vec![
            ago("Trip to the hills\n\nTickets: coach B, seats 14 and 15\nTake: torch, rain jacket, charger\n\nAsk Mira about the guest house", 2),
            ago("Shopping", 90),
            ago("Books to read", 60 * 26),
            ago("Wi-Fi at the café is slow before noon", 60 * 50),
        ];
        n.open_note(0);
        crate::ui::painter::shot::tab(PanelId::Notes, |p, area, hits| n.draw(p, area, hits));
    }
}
