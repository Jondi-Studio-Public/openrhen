//! What was in front, not only which program: window titles and the text on screen. Pure rules (when to look,
//! what to keep, what to withhold), so they are tested on any machine; the OS layer only reads.
//!
//! * Nothing is read unless the engine names a target: not while paused, locked, asleep, with the display off,
//!   or while a denylisted game is in front.
//! * Text is redacted before it becomes a row (see `redact`). Images are never kept.
//! * A private browser window or a skipped app (password managers by default) gets a `withheld` row instead.
//! * A window that cannot be read gets an `unreadable` row, which is not the same as an empty one.

use std::collections::HashSet;

use crate::model::{Ms, Op};

pub const KIND_TITLE: &str = "title";
pub const KIND_SCREEN: &str = "screen";
pub const KIND_UNREADABLE: &str = "unreadable";
pub const KIND_WITHHELD: &str = "withheld";

/// How long a new window or title is left to finish drawing before its first look; also skips quick flicks.
const SETTLE_MS: Ms = 2_000;
/// The shortest time between two looks at the screen.
const MIN_SHOT_GAP_MS: Ms = 5_000;
/// The shortest time between two title rows of one interval: some programs animate their title.
const MIN_TITLE_GAP_MS: Ms = 3_000;
/// A look that has not answered in this long is given up on.
const SHOT_TIMEOUT_MS: Ms = 60_000;
/// Screen text that shares at least this percentage of its lines with the last row kept adds nothing new.
const SAME_TEXT_PERCENT: usize = 90;
const MAX_TITLE_CHARS: usize = 500;
const MAX_SCREEN_CHARS: usize = 20_000;

/// The foreground interval content may be read for, as the engine sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    /// The id the foreground interval will have in `events`.
    pub event_id: String,
    pub exe: String,
    /// The OS window handle.
    pub window: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ShotRequest {
    pub seq: u64,
    pub window: usize,
    /// The picture last seen in this window: an identical one is not read again.
    pub last_hash: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Shot {
    Text {
        text: String,
        hash: u64,
    },
    Unchanged,
    Unreadable {
        reason: String,
    },
    /// The window was no longer in front (or was minimised); nothing was read.
    Gone,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ShotDone {
    pub seq: u64,
    pub shot: Shot,
    /// What the capture and the text recognition took.
    pub took_ms: i64,
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub title: bool,
    pub screen: bool,
    /// How often an unchanged window is looked at again; twice this while idle.
    pub interval_ms: Ms,
    /// Lower-cased executable names whose title and screen are never read.
    pub skip_apps: Vec<String>,
}

#[derive(Debug)]
struct Current {
    target: Target,
    title: Option<String>,
    title_at: Ms,
    shot_due: Ms,
    last_shot: Option<Ms>,
    hash: Option<u64>,
    lines: HashSet<String>,
    unreadable: bool,
    withheld: bool,
}

impl Current {
    fn new(target: Target, now: Ms) -> Self {
        Self {
            target,
            title: None,
            title_at: now,
            shot_due: now + SETTLE_MS,
            last_shot: None,
            hash: None,
            lines: HashSet::new(),
            unreadable: false,
            withheld: false,
        }
    }

    /// Look again soon, without breaking the minimum gap.
    fn look_soon(&mut self, now: Ms) {
        let earliest = self.last_shot.map_or(Ms::MIN, |t| t + MIN_SHOT_GAP_MS);
        self.shot_due = self.shot_due.min((now + SETTLE_MS).max(earliest));
    }
}

#[derive(Debug)]
struct InFlight {
    seq: u64,
    target: Target,
    at: Ms,
}

pub struct Collector {
    settings: Settings,
    current: Option<Current>,
    in_flight: Option<InFlight>,
    seq: u64,
    rows: u64,
}

/// Spinners and activity dots that programs put in front of a title and change many times a second.
fn is_decoration(c: char) -> bool {
    ('\u{2800}'..='\u{28FF}').contains(&c) || "✳✶✻✽✢●○◐◓◑◒⏳⌛*·".contains(c) || c.is_whitespace()
}

pub fn clean_title(raw: &str) -> String {
    let words: Vec<&str> = raw.trim_start_matches(is_decoration).split_whitespace().collect();
    // Control characters would reach the terminal `timeline` prints to.
    words.join(" ").chars().filter(|c| !c.is_control()).take(MAX_TITLE_CHARS).collect()
}

/// A browser window that says it is private. Chrome's incognito windows do not say so on Windows, so they
/// cannot be told apart.
pub fn is_private_window(title: &str) -> bool {
    ["InPrivate", "Private Browsing", "(Incognito)", "(Private)"]
        .iter()
        .any(|m| title.contains(m))
}

fn lines_of(text: &str) -> HashSet<String> {
    text.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect()
}

fn mostly_same(a: &HashSet<String>, b: &HashSet<String>) -> bool {
    let all = a.union(b).count();
    all > 0 && a.intersection(b).count() * 100 >= all * SAME_TEXT_PERCENT
}

impl Collector {
    pub fn new(settings: Settings) -> Self {
        Self {
            settings,
            current: None,
            in_flight: None,
            seq: 0,
            rows: 0,
        }
    }

    fn row(&mut self, ts: Ms, kind: &'static str, target: &Target, text: String, took_ms: Option<i64>) -> Op {
        self.rows += 1;
        Op::Content {
            id: format!("{}-{kind}-{ts:x}-{}", target.event_id, self.rows),
            event_id: target.event_id.clone(),
            ts,
            kind,
            exe: target.exe.clone(),
            text,
            took_ms,
        }
    }

    /// Called whenever the foreground may have changed and once a tick: `target` is what the engine allows to be
    /// read (`None`: nothing), `title` is that window's title if it is in front now.
    pub fn observe(&mut self, now: Ms, target: Option<&Target>, title: Option<&str>) -> Vec<Op> {
        let Some(target) = target else {
            self.current = None;
            return Vec::new();
        };
        match &mut self.current {
            Some(c) if c.target.event_id == target.event_id => {
                if c.target.window != target.window {
                    // Another window of the same program: its picture and privacy are its own.
                    c.target.window = target.window;
                    c.hash = None;
                    c.withheld = false;
                    c.unreadable = false;
                    c.look_soon(now);
                }
            }
            _ => self.current = Some(Current::new(target.clone(), now)),
        }
        let skipped = self.settings.skip_apps.iter().any(|a| a == &target.exe);
        let private = title.is_some_and(is_private_window);
        let Some(c) = self.current.as_mut() else { return Vec::new() };
        if skipped || private {
            if c.withheld {
                return Vec::new();
            }
            c.withheld = true;
            // What is in front afterwards is written afresh, even if it reads the same as what was there before.
            c.title = None;
            c.hash = None;
            c.lines.clear();
            let reason = if skipped { "skipped app" } else { "private window" };
            return vec![self.row(now, KIND_WITHHELD, target, reason.to_string(), None)];
        }
        let Some(title) = title else { return Vec::new() };
        // A normal title again (a browser that reuses the window): reading may resume.
        c.withheld = false;
        let clean = crate::redact::redact(&clean_title(title));
        if clean.is_empty() || c.title.as_ref() == Some(&clean) {
            return Vec::new();
        }
        if c.title.is_some() {
            if (0..MIN_TITLE_GAP_MS).contains(&(now - c.title_at)) {
                return Vec::new();
            }
            c.look_soon(now);
        }
        c.title = Some(clean.clone());
        c.title_at = now;
        if !self.settings.title {
            return Vec::new();
        }
        vec![self.row(now, KIND_TITLE, target, clean, None)]
    }

    /// The next look at the screen, when one is due. `in_front` says the target window is really in front now.
    pub fn shot_wanted(&mut self, now: Ms, in_front: bool, idle: bool) -> Option<ShotRequest> {
        if !self.settings.screen || !in_front {
            return None;
        }
        if let Some(f) = &self.in_flight {
            if (0..SHOT_TIMEOUT_MS).contains(&(now - f.at)) {
                return None;
            }
            self.in_flight = None;
        }
        let interval = self.settings.interval_ms * if idle { 2 } else { 1 };
        let c = self.current.as_mut()?;
        // A clock stepped back must not silence the screen until it catches up.
        if c.withheld || (now < c.shot_due && c.shot_due - now <= interval) {
            return None;
        }
        c.shot_due = now + interval;
        c.last_shot = Some(now);
        self.seq += 1;
        self.in_flight = Some(InFlight {
            seq: self.seq,
            target: c.target.clone(),
            at: now,
        });
        Some(ShotRequest {
            seq: self.seq,
            window: c.target.window,
            last_hash: c.hash,
        })
    }

    /// The OS layer could not take the request (still busy with an earlier one).
    pub fn shot_refused(&mut self, now: Ms) {
        self.in_flight = None;
        if let Some(c) = self.current.as_mut() {
            c.shot_due = now + MIN_SHOT_GAP_MS;
        }
    }

    /// A look came back. `allowed` is false while nothing may be recorded (paused, locked, a game in front), and
    /// the answer is then thrown away.
    pub fn shot_done(&mut self, done: ShotDone, allowed: bool) -> Vec<Op> {
        let Some(f) = self.in_flight.take_if(|f| f.seq == done.seq) else {
            return Vec::new();
        };
        if !allowed {
            return Vec::new();
        }
        let current = self.current.as_mut().filter(|c| c.target == f.target);
        // A window that turned private while it was being read.
        if current.as_ref().is_some_and(|c| c.withheld) {
            return Vec::new();
        }
        match done.shot {
            Shot::Unchanged => Vec::new(),
            Shot::Gone => {
                if let Some(c) = current {
                    c.shot_due = f.at + MIN_SHOT_GAP_MS;
                }
                Vec::new()
            }
            Shot::Unreadable { reason } => {
                if let Some(c) = current {
                    if c.unreadable {
                        return Vec::new();
                    }
                    c.unreadable = true;
                }
                vec![self.row(f.at, KIND_UNREADABLE, &f.target, reason, Some(done.took_ms))]
            }
            Shot::Text { text, hash } => {
                let text: String = crate::redact::redact(&text)
                    .chars()
                    .filter(|&c| c == '\n' || !c.is_control())
                    .take(MAX_SCREEN_CHARS)
                    .collect();
                let lines = lines_of(&text);
                if let Some(c) = current {
                    c.hash = Some(hash);
                    if mostly_same(&c.lines, &lines) {
                        return Vec::new();
                    }
                    c.lines = lines.clone();
                    c.unreadable = false;
                }
                if lines.is_empty() {
                    return vec![self.row(f.at, KIND_UNREADABLE, &f.target, "no text found".to_string(), Some(done.took_ms))];
                }
                vec![self.row(f.at, KIND_SCREEN, &f.target, text, Some(done.took_ms))]
            }
        }
    }
}
