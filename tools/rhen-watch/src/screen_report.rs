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
        let mut cur = Stretch {
            start,
            end,
            exe: exe.clone(),
            title: None,
            idle: 0,
            texts: Vec::new(),
            note: None,
        };
        // Whether the stretch being built is one nothing may be read in.
        let mut withheld = false;
        for c in by_event.get(e.id.as_str()).into_iter().flatten() {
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
                    let next = Stretch {
                        start: at,
                        end,
                        exe: exe.clone(),
                        title: None,
                        idle: 0,
                        texts: Vec::new(),
                        note: None,
                    };
                    cur.end = at;
                    out.push(std::mem::replace(&mut cur, next));
                } else {
                    (cur.title, cur.note) = (None, None);
                    cur.texts.clear();
                }
                withheld = false;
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
        "Screen text kept {} times, unreadable {}, withheld {}{average}.",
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
            "{}-{} {:>7}  {}  {title}{idle}{note}",
            clock(s.start),
            clock(s.end),
            fmt_duration(s.end - s.start),
            s.exe
        );
        if options.text {
            // The latest look says most about what the stretch ended on; earlier ones are in the database.
            if let Some(text) = s.texts.last() {
                for line in text.lines().filter(|l| !l.trim().is_empty()).take(TEXT_LINES) {
                    let _ = writeln!(out, "        | {line}");
                }
            }
        }
    }
    if out.is_empty() {
        out.push_str("nothing recorded in that time\n");
    }
    Ok(out)
}
