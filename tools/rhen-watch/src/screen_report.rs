//! What was in front at a given time, from the foreground intervals and the titles and screen text read in
//! them. Pure; the `report` section and the `timeline` command are drawn from here.

use std::collections::HashMap;
use std::fmt::Write;

use crate::content::{KIND_SCREEN, KIND_TITLE, KIND_UNREADABLE, KIND_WITHHELD};
use crate::model::{Ms, SRC_FOREGROUND, SRC_IDLE};
use crate::report::{fmt_clock, fmt_duration};
use crate::store::{ContentRow, EventRow, Store};
use crate::tz::TzOffset;

/// Titles listed in a day's report.
const TOP_TITLES: usize = 20;
/// A stretch shorter than this is left out of the timeline unless asked for: switching past a window.
const SHORT_MS: Ms = 5_000;
/// Screen text lines shown under a stretch.
const TEXT_LINES: usize = 12;

/// One window title (or program, when no title was read) in front without a break.
#[derive(Debug, Clone, PartialEq)]
pub struct Stretch {
    pub start: Ms,
    pub end: Ms,
    pub exe: String,
    pub title: Option<String>,
    /// How much of it had no input.
    pub idle: Ms,
    /// The screen texts read during it, oldest first.
    pub texts: Vec<String>,
    /// Why nothing was read, when it was not.
    pub note: Option<String>,
    /// The monitor it was on; empty when it was not known.
    pub monitor: String,
    /// What was seen on the other monitors during it.
    pub others: Vec<Other>,
}

/// A window seen on a monitor that was not the active one.
#[derive(Debug, Clone, PartialEq)]
pub struct Other {
    pub monitor: String,
    pub exe: String,
    pub title: Option<String>,
    /// The screen texts read during the stretch, oldest first.
    pub texts: Vec<String>,
    pub note: Option<String>,
}

impl Stretch {
    fn new(start: Ms, end: Ms, exe: String) -> Self {
        Self {
            start,
            end,
            exe,
            title: None,
            idle: 0,
            texts: Vec::new(),
            note: None,
            monitor: String::new(),
            others: Vec::new(),
        }
    }

    /// Add a row from another monitor: one entry for each program on each monitor, the latest title winning.
    fn saw(&mut self, c: &ContentRow) {
        let found = self.others.iter().position(|o| o.monitor == c.monitor && o.exe == c.exe);
        let i = found.unwrap_or_else(|| {
            self.others.push(Other {
                monitor: c.monitor.clone(),
                exe: c.exe.clone(),
                title: None,
                texts: Vec::new(),
                note: None,
            });
            self.others.len() - 1
        });
        let other = &mut self.others[i];
        match c.kind.as_str() {
            KIND_TITLE => (other.title, other.note) = (Some(c.text.clone()), None),
            KIND_SCREEN => other.texts.push(c.text.clone()),
            KIND_WITHHELD => {
                (other.title, other.note) = (None, Some(c.text.clone()));
                other.texts.clear();
            }
            KIND_UNREADABLE => other.note = Some(c.text.clone()),
            _ => {}
        }
    }
}

/// The program of a foreground row, in the words the timeline uses.
fn program(e: &EventRow) -> String {
    match e.kind.as_str() {
        "suppressed" => "(a game; not recorded)".to_string(),
        "unknown" => "(unknown program)".to_string(),
        _ => e
            .attrs
            .get("exe")
            .and_then(|v| v.as_str())
            .unwrap_or("(unknown program)")
            .to_string(),
    }
}

/// Cut the foreground intervals inside `[from, to)` at each title change. `events` are rows overlapping the
/// window (open ones too, cut at `open_until`); `content` is oldest first.
pub fn stretches(events: &[EventRow], content: &[ContentRow], from: Ms, to: Ms, open_until: Ms) -> Vec<Stretch> {
    let mut by_event: HashMap<&str, Vec<&ContentRow>> = HashMap::new();
    for c in content {
        by_event.entry(c.event_id.as_str()).or_default().push(c);
    }
    let end_of = |e: &EventRow| e.ts_end.unwrap_or(open_until);
    let idle: Vec<(Ms, Ms)> = events
        .iter()
        .filter(|e| e.source == SRC_IDLE)
        .map(|e| (e.ts_start, end_of(e)))
        .collect();
    let mut front: Vec<&EventRow> = events.iter().filter(|e| e.source == SRC_FOREGROUND).collect();
    front.sort_by_key(|e| e.ts_start);
    let mut out: Vec<Stretch> = Vec::new();
    for e in front {
        let (start, end) = (e.ts_start.max(from), end_of(e).min(to));
        if end <= start {
            continue;
        }
        let exe = program(e);
        let mut cur = Stretch::new(start, end, exe.clone());
        let first = out.len();
        // Whether the stretch being built is one nothing may be read in.
        let mut withheld = false;
        let rows = by_event.get(e.id.as_str()).map(Vec::as_slice).unwrap_or_default();
        for c in rows.iter().filter(|c| c.active) {
            let at = c.ts.clamp(start, end);
            let kind = c.kind.as_str();
            // A new title, a window that may not be read, and the first thing read after one each begin a stretch.
            let begins = match kind {
                KIND_TITLE => cur.title.is_some() || withheld,
                KIND_WITHHELD => true,
                _ => withheld,
            };
            if begins {
                if at > cur.start {
                    let mut next = Stretch::new(at, end, exe.clone());
                    next.monitor.clone_from(&cur.monitor);
                    cur.end = at;
                    out.push(std::mem::replace(&mut cur, next));
                } else {
                    (cur.title, cur.note) = (None, None);
                    cur.texts.clear();
                }
                withheld = false;
            }
            if !c.monitor.is_empty() {
                cur.monitor.clone_from(&c.monitor);
            }
            match kind {
                KIND_TITLE => cur.title = Some(c.text.clone()),
                KIND_SCREEN => cur.texts.push(c.text.clone()),
                KIND_WITHHELD => {
                    withheld = true;
                    cur.note = Some(c.text.clone());
                }
                KIND_UNREADABLE => cur.note = Some(c.text.clone()),
                _ => {}
            }
        }
        out.push(cur);
        // The other monitors split nothing: each row joins the stretch it was read in.
        for c in rows.iter().filter(|c| !c.active) {
            let at = c.ts.clamp(start, end);
            if let Some(s) = out[first..].iter_mut().rev().find(|s| s.start <= at) {
                s.saw(c);
            }
        }
    }
    for s in &mut out {
        s.idle = idle.iter().map(|&(a, b)| (b.min(s.end) - a.max(s.start)).max(0)).sum();
    }
    out
}

/// The day report's section; empty when no title or screen text was read that day.
pub fn section(events: &[EventRow], content: &[ContentRow], from: Ms, to: Ms, open_until: Ms) -> String {
    if content.is_empty() {
        return String::new();
    }
    let mut totals: HashMap<(String, String), (Ms, Ms)> = HashMap::new();
    // Only the active window counts as time in front.
    for s in stretches(events, content, from, to, open_until) {
        if let Some(title) = s.title {
            let t = totals.entry((s.exe, title)).or_default();
            t.0 += s.end - s.start;
            t.1 += s.idle;
        }
    }
    let mut out = String::from("\nWindow titles, longest in front first (`rhen-watch timeline` shows when):\n");
    let mut rows: Vec<_> = totals.into_iter().collect();
    rows.sort_by(|a, b| (b.1.0, &a.0).cmp(&(a.1.0, &b.0)));
    if rows.is_empty() {
        out.push_str("  none read\n");
    }
    for ((exe, title), (total, idle)) in rows.iter().take(TOP_TITLES) {
        let idle = if *idle > 0 {
            format!(" ({} idle)", fmt_duration(*idle))
        } else {
            String::new()
        };
        let _ = writeln!(out, "  {:>8}{idle}  {exe}  {title}", fmt_duration(*total));
    }
    let count = |kind: &str| content.iter().filter(|c| c.kind == kind).count();
    let elsewhere = content.iter().filter(|c| c.kind == KIND_SCREEN && !c.active).count();
    let reads: Vec<i64> = content.iter().filter_map(|c| c.took_ms).collect();
    let average = if reads.is_empty() {
        String::new()
    } else {
        format!(
            "; reading a window took {} ms on average",
            reads.iter().sum::<i64>() / reads.len() as i64
        )
    };
    let _ = writeln!(
        out,
        "Screen text kept {} times ({elsewhere} on other monitors), unreadable {}, withheld {}{average}.",
        count(KIND_SCREEN),
        count(KIND_UNREADABLE),
        count(KIND_WITHHELD)
    );
    out
}

#[derive(Debug, Clone, Copy, Default)]
pub struct TimelineOptions {
    /// Show the screen text under each stretch.
    pub text: bool,
    /// Keep stretches of under five seconds.
    pub all: bool,
}

/// `[active on DISPLAY2] ` and the like; nothing when the monitor is not known.
fn on(monitor: &str, role: &str) -> String {
    if monitor.is_empty() {
        String::new()
    } else {
        format!("[{role}{monitor}] ")
    }
}

/// The latest look says most about what a stretch ended on; earlier ones are in the database.
fn show_text(out: &mut String, text: Option<&String>) {
    for line in text
        .iter()
        .flat_map(|t| t.lines())
        .filter(|l| !l.trim().is_empty())
        .take(TEXT_LINES)
    {
        let _ = writeln!(out, "        | {line}");
    }
}

/// "What was I doing": one line per stretch in `[from, to)`.
pub fn timeline(store: &Store, tz: &TzOffset, from: Ms, to: Ms, open_until: Ms, options: TimelineOptions) -> Result<String, String> {
    // An interval in front at `from` may have had its title read long before.
    const LOOK_BACK: Ms = 86_400_000;
    let say = |e: rusqlite::Error| e.to_string();
    let mut events = store.events_between(from, to).map_err(say)?;
    events.extend(store.open_rows().into_iter().filter(|e| e.ts_start < to));
    let content = store.content_between(from - LOOK_BACK, to).map_err(say)?;
    let clock = |ts: Ms| fmt_clock(ts, tz.offset_at(ts));
    let mut out = String::new();
    for s in stretches(&events, &content, from, to, open_until) {
        if !options.all && s.end - s.start < SHORT_MS {
            continue;
        }
        let idle = if s.idle * 2 > s.end - s.start { "  [mostly idle]" } else { "" };
        let title = s.title.as_deref().unwrap_or("");
        let note = s.note.as_deref().map(|n| format!("  [{n}]")).unwrap_or_default();
        let _ = writeln!(
            out,
            "{}-{} {:>7}  {}{}  {title}{idle}{note}",
            clock(s.start),
            clock(s.end),
            fmt_duration(s.end - s.start),
            on(&s.monitor, "active on "),
            s.exe
        );
        if options.text {
            show_text(&mut out, s.texts.last());
        }
        for o in &s.others {
            let title = o.title.as_deref().unwrap_or("");
            let note = o.note.as_deref().map(|n| format!("  [{n}]")).unwrap_or_default();
            let _ = writeln!(out, "          not active: {}{}  {title}{note}", on(&o.monitor, ""), o.exe);
            if options.text {
                show_text(&mut out, o.texts.last());
            }
        }
    }
    if out.is_empty() {
        out.push_str("nothing recorded in that time\n");
    }
    Ok(out)
}
