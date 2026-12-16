//! Reads a calendar file (iCalendar, RFC 5545) as served by Google Calendar,
//! Outlook or Todoist: its events between two times, repeating ones laid out
//! by `repeat`. Times come out in local minutes since 1970, as
//! reminders count them (see `remind::now`).

use std::collections::HashSet;
use std::sync::Arc;

use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, TimeZone, Utc};

use super::repeat::Rule;
use super::zone::Named;

/// The most times one repeating event is laid out.
const MOST_TIMES: usize = 1000;
/// The most events read from one file, and kept from it.
const MOST_EVENTS: usize = 20_000;
/// Years outside these are taken for "never" or a mistake, and left out.
const YEARS: std::ops::RangeInclusive<i32> = 1900..=2200;
/// The longest an event is taken to last (minutes): a year.
const LONGEST: i64 = 366 * DAY_MIN;
const DAY_MIN: i64 = 24 * 60;
/// The title of an event that has none (a "busy" block).
const NAMELESS: &str = k!("Busy");

/// One event, or one time of a repeating one.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub title: Arc<str>,
    /// Local minutes since 1970.
    pub start: i64,
    pub end: i64,
    /// All day long: `start` is the day's midnight.
    pub all_day: bool,
}

/// The events of `text` that touch `from..to` (local minutes), first ones
/// first; `None` when it is no calendar at all (a web page, say).
/// `local` turns an instant into local time.
pub fn read(text: &str, from: i64, to: i64, local: &dyn Fn(DateTime<Utc>) -> NaiveDateTime) -> Option<Vec<Event>> {
    let lines = unfold(text);
    if !lines.iter().any(|l| l.trim_start_matches('\u{feff}').eq_ignore_ascii_case("BEGIN:VCALENDAR")) {
        return None;
    }
    let raws = raw_events(&lines);
    // Times of repeating events moved elsewhere, by event.
    let moved: HashSet<(String, i64)> =
        raws.iter().filter(|r| !r.uid.is_empty()).filter_map(|r| Some((r.uid.clone(), r.recurrence_id?.local(local)?))).collect();
    let mut out: Vec<Event> = raws
        .iter()
        .filter(|r| !r.cancelled)
        .flat_map(|r| r.times(from, to, local).into_iter().filter(|e| r.recurrence_id.is_some() || !moved.contains(&(r.uid.clone(), e.start))))
        .filter(|e| e.start < to && e.end.max(e.start + 1) > from)
        .take(MOST_EVENTS)
        .collect();
    out.sort_by(|a, b| (a.start, &a.title).cmp(&(b.start, &b.title)));
    Some(out)
}

/// The calendar's own name, when it gives one.
pub fn name(text: &str) -> Option<String> {
    let lines = unfold(text);
    let p = lines.iter().filter_map(|l| Prop::of(l)).find(|p| p.name == "X-WR-CALNAME")?;
    Some(unescape(&p.value)).map(|n| n.trim().chars().take(NAME_MOST).collect::<String>()).filter(|n| !n.is_empty())
}

/// The longest a calendar's name is kept.
const NAME_MOST: usize = 40;

/// The lines, long ones joined again (a line going on starts with a space).
fn unfold(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        match (line.strip_prefix([' ', '\t']), out.last_mut()) {
            (Some(rest), Some(last)) => last.push_str(rest),
            _ => out.push(line.to_string()),
        }
    }
    out
}

/// One line: `NAME;PARAM=x:value`.
struct Prop {
    name: String,
    params: Vec<(String, String)>,
    value: String,
}

impl Prop {
    fn of(line: &str) -> Option<Prop> {
        // The value starts at the first colon outside quotes.
        let mut quoted = false;
        let (colon, _) = line.char_indices().find(|&(_, c)| {
            quoted ^= c == '"';
            c == ':' && !quoted
        })?;
        let mut head = line[..colon].split(';');
        let name = head.next()?.to_ascii_uppercase();
        let params = head.filter_map(|p| p.split_once('=')).map(|(k, v)| (k.to_ascii_uppercase(), v.trim_matches('"').to_string())).collect();
        Some(Prop { name, params, value: line[colon + 1..].to_string() })
    }

    fn param(&self, key: &str) -> Option<&str> {
        self.params.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    /// Its value as times (EXDATE may hold several).
    fn times(&self) -> Vec<When> {
        self.value.split(',').filter_map(|v| When::of(v, self)).collect()
    }
}

/// Where a time is told: in UTC, in a named zone, or as written (local).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Zone {
    Utc,
    Named(Named),
    Local,
}

/// A time as the file gives it.
#[derive(Clone, Copy, Debug)]
struct When {
    at: NaiveDateTime,
    zone: Zone,
    /// A whole day rather than a time.
    date: bool,
}

impl When {
    fn of(value: &str, p: &Prop) -> Option<When> {
        let v = value.trim();
        if p.param("VALUE").is_some_and(|t| t.eq_ignore_ascii_case("DATE")) || v.len() == 8 {
            let day = NaiveDate::parse_from_str(v, "%Y%m%d").ok().filter(|d| YEARS.contains(&d.year()))?;
            return Some(When { at: day.and_hms_opt(0, 0, 0)?, zone: Zone::Local, date: true });
        }
        let (v, utc) = v.strip_suffix(['Z', 'z']).map_or((v, false), |v| (v, true));
        let at = NaiveDateTime::parse_from_str(v, "%Y%m%dT%H%M%S").ok().filter(|t| YEARS.contains(&t.year()))?;
        let zone = if utc { Zone::Utc } else { p.param("TZID").map_or(Zone::Local, zone_named) };
        Some(When { at, zone, date: false })
    }

    /// Local minutes since 1970.
    fn local(self, local: &dyn Fn(DateTime<Utc>) -> NaiveDateTime) -> Option<i64> {
        let t = match self.zone {
            Zone::Local => self.at,
            Zone::Utc => local(Utc.from_utc_datetime(&self.at)),
            Zone::Named(z) => local(z.utc(self.at)?),
        };
        Some(t.and_utc().timestamp().div_euclid(60))
    }

    /// What the clocks of `zone` show then. A time as written stays as it is,
    /// and one in UTC does for an event that is told as written.
    fn on_clocks_of(self, zone: Zone) -> Option<NaiveDateTime> {
        let utc = match self.zone {
            Zone::Local => return Some(self.at),
            z if z == zone => return Some(self.at),
            Zone::Utc => self.at,
            Zone::Named(z) => z.utc(self.at)?.naive_utc(),
        };
        match zone {
            Zone::Named(z) => z.clock(utc),
            Zone::Utc | Zone::Local => Some(utc),
        }
    }
}

/// A zone by its IANA name, or by Windows' (Outlook writes those); an
/// unknown one is taken as local.
fn zone_named(name: &str) -> Zone {
    // Some write a path before the name: "/mozilla.org/20050126_1/Europe/Berlin".
    let tails = std::iter::once(name).chain(name.match_indices('/').map(|(i, _)| &name[i + 1..]));
    tails.filter(|t| !t.is_empty()).find_map(Named::iana).or_else(|| Named::windows(name)).map_or(Zone::Local, Zone::Named)
}

/// An event as written in the file.
struct Raw {
    uid: String,
    title: Arc<str>,
    start: When,
    end: Option<When>,
    /// Minutes, from DURATION.
    duration: Option<i64>,
    rule: Option<String>,
    skipped: Vec<When>,
    /// Which planned time of a repeating event this one replaces.
    recurrence_id: Option<When>,
    cancelled: bool,
}

/// The events of the file, alarms and time zones left out.
fn raw_events(lines: &[String]) -> Vec<Raw> {
    let mut out = Vec::new();
    let mut props: Option<Vec<Prop>> = None;
    let mut inner = 0;
    for line in lines {
        let upper = line.to_ascii_uppercase();
        match (upper.as_str(), &mut props) {
            ("BEGIN:VEVENT", _) => (props, inner) = (Some(Vec::new()), 0),
            ("END:VEVENT", Some(_)) => {
                out.extend(props.take().and_then(Raw::of));
                if out.len() >= MOST_EVENTS {
                    break;
                }
            }
            (l, Some(_)) if l.starts_with("BEGIN:") => inner += 1,
            (l, Some(_)) if l.starts_with("END:") => inner -= 1,
            (_, Some(list)) if inner == 0 => list.extend(Prop::of(line)),
            _ => {}
        }
    }
    out
}

impl Raw {
    fn of(props: Vec<Prop>) -> Option<Raw> {
        let find = |name: &str| props.iter().find(|p| p.name == name);
        let first = |name: &str| find(name).and_then(|p| p.times().into_iter().next());
        Some(Raw {
            uid: find("UID").map(|p| p.value.clone()).unwrap_or_default(),
            title: find("SUMMARY").map(|p| unescape(&p.value)).filter(|t| !t.trim().is_empty()).map(Arc::from).unwrap_or_else(|| crate::i18n::tr(NAMELESS).into()),
            start: first("DTSTART")?,
            end: first("DTEND"),
            duration: find("DURATION").and_then(|p| duration(&p.value)),
            rule: find("RRULE").map(|p| p.value.clone()),
            skipped: props.iter().filter(|p| p.name == "EXDATE").flat_map(Prop::times).collect(),
            recurrence_id: first("RECURRENCE-ID"),
            cancelled: find("STATUS").is_some_and(|p| p.value.trim().eq_ignore_ascii_case("CANCELLED")),
        })
    }

    /// How long each time lasts (minutes).
    fn length(&self, local: &dyn Fn(DateTime<Utc>) -> NaiveDateTime) -> i64 {
        let measured = self.end.and_then(|e| Some(e.local(local)? - self.start.local(local)?)).filter(|m| *m > 0);
        measured.or(self.duration).unwrap_or(if self.start.date { DAY_MIN } else { 0 }).min(LONGEST)
    }

    /// Its times that may touch `from..to`.
    fn times(&self, from: i64, to: i64, local: &dyn Fn(DateTime<Utc>) -> NaiveDateTime) -> Vec<Event> {
        let length = self.length(local);
        let event = |w: When| {
            let start = w.local(local)?;
            Some(Event { title: self.title.clone(), start, end: start.saturating_add(length), all_day: w.date })
        };
        let starts = self.rule.as_deref().filter(|_| self.recurrence_id.is_none()).and_then(|r| self.repeats(r, from - length, to));
        match starts {
            Some(list) => list.into_iter().filter_map(event).collect(),
            // Once (or a rule `repeat` can't follow).
            None => event(self.start).into_iter().collect(),
        }
    }

    /// The times a repeating event starts between `from` and `to`.
    fn repeats(&self, rule: &str, from: i64, to: i64) -> Option<Vec<When>> {
        let rule = Rule::of(rule)?;
        let zone = self.start.zone;
        let skipped: HashSet<NaiveDateTime> = self.skipped.iter().filter_map(|s| s.on_clocks_of(zone)).collect();
        let in_utc = |at: NaiveDateTime| match zone {
            Zone::Named(z) => z.utc(at).map(|t| t.naive_utc()),
            Zone::Utc | Zone::Local => Some(at),
        };
        // Wide of the window: local time is at most a day from UTC.
        let edge = |m: i64| Some(Utc.timestamp_opt(m * 60, 0).single()?.naive_utc());
        let times = rule.times(self.start.at, edge(from - DAY_MIN)?, edge(to + DAY_MIN)?, MOST_TIMES, &in_utc);
        Some(times.into_iter().filter(|at| !skipped.contains(at)).map(|at| When { at, zone, date: self.start.date }).collect())
    }
}

/// Minutes in a DURATION such as `PT1H30M` or `P1D`; `None` for one that
/// isn't, or is too long to count.
fn duration(v: &str) -> Option<i64> {
    let v = v.trim().strip_prefix('+').unwrap_or(v.trim()).strip_prefix('P')?;
    let (mut total, mut n, mut time) = (0i64, 0i64, false);
    for c in v.chars() {
        let unit = match c {
            '0'..='9' => {
                n = n.checked_mul(10)?.checked_add(i64::from(c as u8 - b'0'))?;
                continue;
            }
            'T' => {
                time = true;
                continue;
            }
            'W' => 7 * DAY_MIN,
            'D' => DAY_MIN,
            'H' => 60,
            'M' if time => 1,
            'S' => 0,
            _ => return None,
        };
        total = total.checked_add(n.checked_mul(unit)?)?;
        n = 0;
    }
    Some(total)
}

/// Text with its `\,`, `\;`, `\\` and line breaks undone (on one line).
fn unescape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        match (c, c == '\\') {
            (_, true) => match chars.next() {
                Some('n' | 'N') => out.push(' '),
                Some(other) => out.push(other),
                None => {}
            },
            (c, false) => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::dates::Day;

    const DAY: i64 = 24 * 60;

    fn utc_is_local(t: DateTime<Utc>) -> NaiveDateTime {
        t.naive_utc()
    }

    fn day(y: i32, m: u8, d: u8) -> i64 {
        Day { year: y, month: m, day: d }.number() * DAY
    }

    fn cal(events: &str) -> String {
        format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Test//EN\r\n{events}END:VCALENDAR\r\n")
    }

    fn all(text: &str) -> Vec<Event> {
        read(text, day(2026, 1, 1), day(2027, 12, 31), &utc_is_local).expect("a calendar")
    }

    #[test]
    fn a_web_page_is_no_calendar() {
        assert_eq!(read("<!DOCTYPE html><html>Sign in</html>", 0, DAY, &utc_is_local), None);
        assert_eq!(read("", 0, DAY, &utc_is_local), None);
        assert_eq!(read(&cal(""), 0, DAY, &utc_is_local), Some(vec![]));
    }

    #[test]
    fn the_calendar_says_its_name() {
        assert_eq!(name(&cal("X-WR-CALNAME:Work\r\n")).as_deref(), Some("Work"));
        assert_eq!(name(&cal("X-WR-CALNAME: \r\n")), None);
        assert_eq!(name(&cal("")), None);
    }

    #[test]
    fn a_meeting_comes_out_in_local_time() {
        let e = all(&cal("BEGIN:VEVENT\r\nUID:a\r\nSUMMARY:Stand-up\r\nDTSTART:20261210T093000Z\r\nDTEND:20261210T100000Z\r\nEND:VEVENT\r\n"));
        assert_eq!(e, vec![Event { title: "Stand-up".into(), start: day(2026, 12, 10) + 9 * 60 + 30, end: day(2026, 12, 10) + 10 * 60, all_day: false }]);
        // In India it is five and a half hours later.
        let ist = |t: DateTime<Utc>| t.naive_utc() + chrono::Duration::minutes(330);
        let e = read(&cal("BEGIN:VEVENT\r\nUID:a\r\nSUMMARY:x\r\nDTSTART:20261210T093000Z\r\nEND:VEVENT\r\n"), 0, day(2030, 1, 1), &ist).unwrap();
        assert_eq!(e[0].start, day(2026, 12, 10) + 15 * 60);
    }

    #[test]
    fn a_zoned_time_is_turned_into_local_time() {
        // 9:00 in New York in winter is 14:00 UTC.
        let e = all(&cal("BEGIN:VEVENT\r\nUID:a\r\nSUMMARY:x\r\nDTSTART;TZID=America/New_York:20261210T090000\r\nDTEND;TZID=America/New_York:20261210T093000\r\nEND:VEVENT\r\n"));
        assert_eq!((e[0].start, e[0].end), (day(2026, 12, 10) + 14 * 60, day(2026, 12, 10) + 14 * 60 + 30));
    }

    #[test]
    fn outlooks_windows_zone_names_are_understood() {
        // 9:00 in India is 3:30 UTC.
        let e = all(&cal("BEGIN:VEVENT\r\nUID:a\r\nSUMMARY:x\r\nDTSTART;TZID=India Standard Time:20261210T090000\r\nEND:VEVENT\r\n"));
        assert_eq!(e[0].start, day(2026, 12, 10) + 3 * 60 + 30);
    }

    #[test]
    fn a_time_without_a_zone_and_an_unknown_zone_stay_as_written() {
        let e = all(&cal("BEGIN:VEVENT\r\nUID:a\r\nSUMMARY:x\r\nDTSTART:20261210T090000\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:b\r\nSUMMARY:y\r\nDTSTART;TZID=Nowhere Standard Time:20261211T090000\r\nEND:VEVENT\r\n"));
        assert_eq!((e[0].start, e[1].start), (day(2026, 12, 10) + 9 * 60, day(2026, 12, 11) + 9 * 60));
    }

    #[test]
    fn an_all_day_event_takes_its_day() {
        let e = all(&cal("BEGIN:VEVENT\r\nUID:a\r\nSUMMARY:Holiday\r\nDTSTART;VALUE=DATE:20261225\r\nEND:VEVENT\r\n"));
        assert_eq!(e, vec![Event { title: "Holiday".into(), start: day(2026, 12, 25), end: day(2026, 12, 26), all_day: true }]);
        let two = all(&cal("BEGIN:VEVENT\r\nUID:a\r\nSUMMARY:Trip\r\nDTSTART;VALUE=DATE:20261224\r\nDTEND;VALUE=DATE:20261226\r\nEND:VEVENT\r\n"));
        assert_eq!((two[0].start, two[0].end), (day(2026, 12, 24), day(2026, 12, 26)));
    }

    #[test]
    fn a_weekly_event_repeats_without_its_skipped_week() {
        let e = all(&cal(
            "BEGIN:VEVENT\r\nUID:w\r\nSUMMARY:Gym\r\nDTSTART:20261201T180000Z\r\nDTEND:20261201T190000Z\r\nRRULE:FREQ=WEEKLY;COUNT=4\r\nEXDATE:20261208T180000Z\r\nEND:VEVENT\r\n",
        ));
        let starts: Vec<i64> = e.iter().map(|e| e.start).collect();
        assert_eq!(starts, [1, 15, 22].map(|d| day(2026, 12, d) + 18 * 60));
        assert!(e.iter().all(|e| e.end - e.start == 60 && e.title.as_ref() == "Gym"));
    }

    #[test]
    fn a_repeating_all_day_event_and_one_without_end_stay_in_the_window() {
        let birthday = all(&cal("BEGIN:VEVENT\r\nUID:b\r\nSUMMARY:Birthday\r\nDTSTART;VALUE=DATE:20200310\r\nRRULE:FREQ=YEARLY\r\nEND:VEVENT\r\n"));
        assert_eq!(birthday.iter().map(|e| e.start).collect::<Vec<_>>(), [day(2026, 3, 10), day(2027, 3, 10)]);
        assert!(birthday.iter().all(|e| e.all_day));
        let daily = all(&cal("BEGIN:VEVENT\r\nUID:d\r\nSUMMARY:x\r\nDTSTART:20261230T080000Z\r\nRRULE:FREQ=DAILY;UNTIL=20270102T080000Z\r\nEND:VEVENT\r\n"));
        assert_eq!(daily.len(), 4);
    }

    #[test]
    fn a_moved_time_of_a_repeating_event_replaces_the_planned_one() {
        let e = all(&cal(
            "BEGIN:VEVENT\r\nUID:m\r\nSUMMARY:Sync\r\nDTSTART:20261201T100000Z\r\nRRULE:FREQ=DAILY;COUNT=3\r\nEND:VEVENT\r\n\
             BEGIN:VEVENT\r\nUID:m\r\nRECURRENCE-ID:20261202T100000Z\r\nSUMMARY:Sync (moved)\r\nDTSTART:20261202T150000Z\r\nEND:VEVENT\r\n",
        ));
        let got: Vec<(i64, &str)> = e.iter().map(|e| (e.start, e.title.as_ref())).collect();
        assert_eq!(got, [(day(2026, 12, 1) + 600, "Sync"), (day(2026, 12, 2) + 900, "Sync (moved)"), (day(2026, 12, 3) + 600, "Sync")]);
    }

    #[test]
    fn cancelled_events_are_left_out_and_text_is_unescaped_and_unfolded() {
        let e = all(&cal(
            "BEGIN:VEVENT\r\nUID:c\r\nSTATUS:CANCELLED\r\nSUMMARY:Gone\r\nDTSTART:20261210T090000Z\r\nEND:VEVENT\r\n\
             BEGIN:VEVENT\r\nUID:t\r\nSUMMARY:Lunch\\, with Sam\\; then a ve\r\n ry long walk\r\nDTSTART:20261210T120000Z\r\nEND:VEVENT\r\n",
        ));
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].title.as_ref(), "Lunch, with Sam; then a very long walk");
    }

    #[test]
    fn a_long_title_is_kept_whole() {
        let long = "Quarterly planning, ".repeat(20);
        let e = all(&cal(&format!("BEGIN:VEVENT\r\nUID:l\r\nSUMMARY:{}\r\nDTSTART:20261210T120000Z\r\nEND:VEVENT\r\n", long.replace(',', "\\,"))));
        assert!(long.chars().count() > 200);
        assert_eq!(e[0].title.as_ref(), long);
    }

    #[test]
    fn a_duration_gives_the_end_and_a_nameless_event_has_a_title() {
        let e = all(&cal("BEGIN:VEVENT\r\nUID:a\r\nDTSTART:20261210T090000Z\r\nDURATION:PT1H30M\r\nEND:VEVENT\r\n"));
        assert_eq!((e[0].end - e[0].start, e[0].title.as_ref()), (90, "Busy"));
    }

    #[test]
    fn far_off_dates_and_huge_numbers_are_left_out_without_harm() {
        let ist = |t: DateTime<Utc>| t.naive_utc() + chrono::Duration::minutes(330);
        let odd = cal(
            "BEGIN:VEVENT\r\nUID:a\r\nSUMMARY:never ends\r\nDTSTART:99991231T235959Z\r\nEND:VEVENT\r\n\
             BEGIN:VEVENT\r\nUID:b\r\nSUMMARY:ancient\r\nDTSTART:00010101T000000Z\r\nEND:VEVENT\r\n\
             BEGIN:VEVENT\r\nUID:c\r\nSUMMARY:long\r\nDTSTART:20261210T090000Z\r\nDURATION:P99999999999999999W\r\nEND:VEVENT\r\n\
             BEGIN:VEVENT\r\nUID:d\r\nRECURRENCE-ID:99991231T235959Z\r\nSUMMARY:x\r\nDTSTART:20261211T090000Z\r\nEND:VEVENT\r\n",
        );
        let e = read(&odd, 0, day(2030, 1, 1), &ist).unwrap();
        let titles: Vec<&str> = e.iter().map(|e| e.title.as_ref()).collect();
        assert_eq!(titles, ["long", "x"]);
    }

    #[test]
    fn rules_more_often_than_daily_show_the_event_once() {
        let e = all(&cal("BEGIN:VEVENT\r\nUID:a\r\nSUMMARY:x\r\nDTSTART:20200101T090000Z\r\nRRULE:FREQ=MINUTELY\r\nEND:VEVENT\r\n"));
        assert!(e.is_empty(), "its one time was in 2020");
        let e = all(&cal("BEGIN:VEVENT\r\nUID:a\r\nSUMMARY:x\r\nDTSTART:20261210T090000Z\r\nRRULE:FREQ=HOURLY;COUNT=5\r\nEND:VEVENT\r\n"));
        assert_eq!(e.len(), 1);
    }

    #[test]
    fn events_without_an_id_are_not_taken_for_moved_ones() {
        let e = all(&cal(
            "BEGIN:VEVENT\r\nSUMMARY:mine\r\nDTSTART:20261210T090000Z\r\nEND:VEVENT\r\n\
             BEGIN:VEVENT\r\nRECURRENCE-ID:20261210T090000Z\r\nSUMMARY:moved\r\nDTSTART:20261210T150000Z\r\nEND:VEVENT\r\n",
        ));
        assert_eq!(e.len(), 2);
    }

    #[test]
    fn a_time_the_clock_skips_and_a_mozilla_zone_still_show() {
        // New York skipped 2:30 on 8 March 2026: it is 3:30 then, 7:30 UTC.
        let e = all(&cal("BEGIN:VEVENT\r\nUID:a\r\nSUMMARY:x\r\nDTSTART;TZID=America/New_York:20260308T023000\r\nEND:VEVENT\r\n"));
        assert_eq!(e[0].start, day(2026, 3, 8) + 7 * 60 + 30);
        let e = all(&cal("BEGIN:VEVENT\r\nUID:a\r\nSUMMARY:x\r\nDTSTART;TZID=/mozilla.org/20050126_1/America/New_York:20261210T090000\r\nEND:VEVENT\r\n"));
        assert_eq!(e[0].start, day(2026, 12, 10) + 14 * 60);
    }

    #[test]
    fn the_event_count_is_bounded_and_full_titles_are_kept() {
        let many: String = (0..MOST_EVENTS + 50)
            .map(|i| format!("BEGIN:VEVENT\r\nUID:{i}\r\nSUMMARY:x\r\nDTSTART:20261210T{:02}{:02}00Z\r\nEND:VEVENT\r\n", (i / 60) % 24, i % 60))
            .collect();
        assert_eq!(all(&cal(&many)).len(), MOST_EVENTS);
        // Thousands of daily repeats are cut short too.
        let daily: String = (0..30).map(|i| format!("BEGIN:VEVENT\r\nUID:{i}\r\nSUMMARY:x\r\nDTSTART:20260101T0900{:02}Z\r\nRRULE:FREQ=MINUTELY\r\nEND:VEVENT\r\n", i)).collect();
        assert!(all(&cal(&daily)).len() <= MOST_EVENTS);
        let long = all(&cal(&format!("BEGIN:VEVENT\r\nUID:a\r\nSUMMARY:{}\r\nDTSTART:20261210T090000Z\r\nEND:VEVENT\r\n", "y".repeat(5000))));
        assert_eq!(long[0].title.chars().count(), 5000);
    }

    #[test]
    fn a_broken_rule_still_shows_the_event_once() {
        let e = all(&cal("BEGIN:VEVENT\r\nUID:a\r\nSUMMARY:x\r\nDTSTART:20261210T090000Z\r\nRRULE:FREQ=SOMETIMES\r\nEND:VEVENT\r\n"));
        assert_eq!(e.len(), 1);
    }
}
