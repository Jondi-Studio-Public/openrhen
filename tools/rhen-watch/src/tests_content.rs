//! Window titles and screen text: what is read, what is never read, what is taken out, and how it is shown.
//! Every title, text and secret here is made up.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use crate::categories::Catalogue;
use crate::config::Config;
use crate::content::{
    Collector, KIND_SCREEN, KIND_TITLE, KIND_UNREADABLE, KIND_WITHHELD, Settings, Shot, ShotDone, ShotRequest, Target, clean_title,
    is_private_window,
};
use crate::engine::{Engine, Fg, PowerEvt, SessionEvt};
use crate::model::{Ms, Op};
use crate::redact::redact;
use crate::runner::{Control, Raw, Runner, Sys};
use crate::screen_report::{TimelineOptions, timeline};
use crate::store::{ContentRow, Store};
use crate::tz::TzOffset;

// ---- redaction ----

/// Secret-shaped strings are put together here so that no scanner mistakes the source for a leak.
fn made_up(prefix: &str) -> String {
    format!("{prefix}{}", "a1B2c3D4".repeat(5))
}

#[test]
fn secrets_are_taken_out() {
    let key_block = format!("-----BEGIN {0} KEY-----\nMIIfakefakefake\n-----END {0} KEY-----", "PRIVATE");
    let out = redact(&format!("before\n{key_block}\nafter"));
    assert_eq!(out, "before\n[redacted private key]\nafter");
    for secret in [made_up("ghp_"), made_up("sk-"), made_up("xoxb-")] {
        let out = redact(&format!("export {secret} done"));
        assert!(!out.contains(&secret), "{out}");
        assert!(out.ends_with("done"), "{out}");
    }
    for (input, gone) in [
        ("Authorization: Bearer abcdef123456abcdef".to_string(), "abcdef123456"),
        ("password: hunter2please".to_string(), "hunter2please"),
        ("MY_API_TOKEN=plainvalue".to_string(), "plainvalue"),
        ("Your verification code is 481923".to_string(), "481923"),
        ("card 4111 1111 1111 1111 exp".to_string(), "4111 1111"),
        (format!("sum {}", "0f".repeat(20)), "0f0f0f"),
        (format!("value {}", "Qz7".repeat(10)), "Qz7Qz7"),
    ] {
        let out = redact(&input);
        assert!(!out.contains(gone), "{input} -> {out}");
        assert!(out.contains("redacted"), "{input} -> {out}");
    }
}

#[test]
fn web_addresses_lose_their_queries_fragments_and_sign_ins() {
    assert_eq!(
        redact("open https://sam:pw@example.com/a/b?session=abc#frag now"),
        "open https://example.com/a/b now"
    );
    assert_eq!(redact("example.com/search?q=private+thing"), "example.com/search");
    assert_eq!(redact("example.com/docs/page"), "example.com/docs/page");
}

#[test]
fn ordinary_text_is_left_alone() {
    for text in [
        "Chapter 12: how to pin a version - notes.md - Editor",
        "Order 1234567890123 shipped on 2026-11-30 at 14:05",
        "What is the token ring? Is this a question",
        "src/very_long_module_name_without_digits_in_it.rs",
        "Fortress Builder - Level 3",
    ] {
        assert_eq!(redact(text), text);
    }
}

#[test]
fn titles_lose_spinners_and_private_windows_are_spotted() {
    assert_eq!(clean_title("\u{2807} Building   the thing "), "Building the thing");
    assert_eq!(clean_title("✳ Task"), "Task");
    assert_eq!(clean_title("a\u{1b}[2Jb\u{7}"), "a[2Jb");
    assert!(is_private_window("New tab - InPrivate - Microsoft Edge"));
    assert!(is_private_window("Example — Mozilla Firefox Private Browsing"));
    assert!(!is_private_window("Private equity explained - Browser"));
}

// ---- the collector's rules ----

fn settings() -> Settings {
    Settings {
        title: true,
        screen: true,
        interval_ms: 30_000,
        skip_apps: vec!["keepass.exe".into()],
    }
}

fn target(event: &str, exe: &str, window: usize) -> Target {
    Target {
        event_id: event.into(),
        exe: exe.into(),
        window,
    }
}

fn kinds(ops: &[Op]) -> Vec<(&str, &str)> {
    ops.iter()
        .filter_map(|o| match o {
            Op::Content { kind, text, .. } => Some((*kind, text.as_str())),
            _ => None,
        })
        .collect()
}

fn text(seq: u64, text: &str, hash: u64) -> ShotDone {
    ShotDone {
        seq,
        shot: Shot::Text { text: text.into(), hash },
        took_ms: 100,
    }
}

#[test]
fn a_title_is_written_when_it_changes_and_not_for_every_frame_of_a_spinner() {
    let mut c = Collector::new(settings());
    let t = target("e1", "code.exe", 7);
    assert_eq!(kinds(&c.observe(0, Some(&t), Some("one"))), [(KIND_TITLE, "one")]);
    assert!(
        c.observe(1_000, Some(&t), Some("\u{2807} one")).is_empty(),
        "only the spinner changed"
    );
    assert!(c.observe(2_000, Some(&t), Some("two")).is_empty(), "too soon after the last one");
    assert_eq!(kinds(&c.observe(3_000, Some(&t), Some("two"))), [(KIND_TITLE, "two")]);
}

#[test]
fn the_screen_is_looked_at_after_it_settles_and_then_at_the_interval() {
    let mut c = Collector::new(settings());
    let t = target("e1", "code.exe", 7);
    c.observe(0, Some(&t), Some("one"));
    assert_eq!(c.shot_wanted(1_000, true, false), None, "still drawing");
    assert_eq!(c.shot_wanted(2_000, false, false), None, "not really in front");
    let first = c.shot_wanted(2_000, true, false).unwrap();
    assert_eq!((first.window, first.last_hash), (7, None));
    assert_eq!(c.shot_wanted(40_000, true, false), None, "one at a time");
    assert_eq!(
        kinds(&c.shot_done(text(first.seq, "hello\nworld", 1), true)),
        [(KIND_SCREEN, "hello\nworld")]
    );
    assert_eq!(c.shot_wanted(31_000, true, false), None);
    let second = c.shot_wanted(32_000, true, false).unwrap();
    assert_eq!(second.last_hash, Some(1));
    assert!(c.shot_done(text(second.seq, "hello\nworld", 2), true).is_empty(), "the same words");
    let third = c.shot_wanted(62_000, true, true).unwrap();
    assert!(
        c.shot_done(
            ShotDone {
                seq: third.seq,
                shot: Shot::Unchanged,
                took_ms: 5
            },
            true
        )
        .is_empty()
    );
    assert_eq!(c.shot_wanted(92_000, true, true), None, "half as often while idle");
    assert!(c.shot_wanted(122_000, true, true).is_some());
}

#[test]
fn a_look_that_never_answers_is_given_up_on_and_its_late_answer_dropped() {
    let mut c = Collector::new(settings());
    let t = target("e1", "code.exe", 7);
    c.observe(0, Some(&t), None);
    let lost = c.shot_wanted(2_000, true, false).unwrap();
    let next = c.shot_wanted(70_000, true, false).unwrap();
    assert!(next.seq != lost.seq);
    assert!(c.shot_done(text(lost.seq, "stale", 1), true).is_empty());
}

#[test]
fn an_unreadable_window_is_said_once() {
    let mut c = Collector::new(settings());
    let t = target("e1", "code.exe", 7);
    c.observe(0, Some(&t), None);
    for (at, want) in [(2_000, 1), (32_000, 0)] {
        let request = c.shot_wanted(at, true, false).unwrap();
        let done = ShotDone {
            seq: request.seq,
            shot: Shot::Unreadable {
                reason: "blank picture".into(),
            },
            took_ms: 9,
        };
        let ops = c.shot_done(done, true);
        assert_eq!(ops.len(), want);
        if want == 1 {
            assert_eq!(kinds(&ops), [(KIND_UNREADABLE, "blank picture")]);
        }
    }
}

#[test]
fn private_windows_and_skipped_apps_are_withheld_and_never_looked_at() {
    for (exe, title, reason) in [
        ("msedge.exe", "Secret - InPrivate - Edge", "private window"),
        ("keepass.exe", "My vault", "skipped app"),
    ] {
        let mut c = Collector::new(settings());
        let t = target("e1", exe, 7);
        assert_eq!(kinds(&c.observe(0, Some(&t), Some(title))), [(KIND_WITHHELD, reason)]);
        assert!(c.observe(9_000, Some(&t), Some(title)).is_empty(), "said once");
        assert_eq!(c.shot_wanted(60_000, true, false), None);
    }
}

#[test]
fn after_a_private_window_the_same_title_is_written_again() {
    let mut c = Collector::new(settings());
    let normal = target("e1", "msedge.exe", 7);
    let private = target("e1", "msedge.exe", 8);
    c.observe(0, Some(&normal), Some("News"));
    c.observe(5_000, Some(&private), Some("x - InPrivate"));
    assert_eq!(kinds(&c.observe(9_000, Some(&normal), Some("News"))), [(KIND_TITLE, "News")]);
}

#[test]
fn an_answer_is_dropped_when_nothing_may_be_recorded() {
    let mut c = Collector::new(settings());
    let t = target("e1", "code.exe", 7);
    c.observe(0, Some(&t), None);
    let request = c.shot_wanted(2_000, true, false).unwrap();
    assert!(c.shot_done(text(request.seq, "secret", 1), false).is_empty());
}

// ---- through the runner ----

#[derive(Default)]
struct World {
    now: Ms,
    /// The window in front; `exes` and `titles` say what it is.
    front: usize,
    exes: HashMap<usize, &'static str>,
    titles: HashMap<usize, String>,
    /// Every window whose title or screen was asked for.
    read: Vec<usize>,
    asked: VecDeque<ShotRequest>,
    answers: VecDeque<ShotDone>,
}

#[derive(Clone)]
struct Fake(Rc<RefCell<World>>);

impl Fake {
    fn fg(&self, window: usize) -> Fg {
        Fg {
            class: "Chrome_WidgetWin_1".into(),
            exe: self.0.borrow().exes.get(&window).map(|e| e.to_string()),
            declared: None,
            window,
        }
    }
}

impl Sys for Fake {
    fn now_ms(&self) -> Ms {
        self.0.borrow().now
    }
    fn mono_ms(&self) -> Ms {
        self.0.borrow().now
    }
    fn idle_ms(&self) -> Option<u64> {
        Some(0)
    }
    fn resolve(&self, window: usize) -> Fg {
        self.fg(window)
    }
    fn current_foreground(&self) -> Option<Fg> {
        let front = self.0.borrow().front;
        Some(self.fg(front))
    }
    fn proc_stats(&self) -> (i64, i64) {
        (0, 0)
    }
    fn session_state(&self) -> (Option<bool>, bool) {
        (None, false)
    }
    fn in_front(&self, window: usize) -> bool {
        self.0.borrow().front == window
    }
    fn window_title(&self, window: usize) -> Option<String> {
        let mut w = self.0.borrow_mut();
        w.read.push(window);
        w.titles.get(&window).cloned()
    }
    fn start_shot(&self, request: ShotRequest) -> bool {
        let mut w = self.0.borrow_mut();
        w.read.push(request.window);
        w.asked.push_back(request);
        true
    }
    fn take_shot(&self) -> Option<ShotDone> {
        self.0.borrow_mut().answers.pop_front()
    }
}

const EDITOR: usize = 1;
const GAME: usize = 2;
const BROWSER: usize = 3;
const T0: Ms = 1_000_000_000_000;

fn world() -> Fake {
    let mut w = World {
        now: T0,
        front: EDITOR,
        ..World::default()
    };
    for (window, exe, title) in [
        (EDITOR, "code.exe", "plan.md - Editor"),
        (GAME, "game.exe", "The Game"),
        (BROWSER, "msedge.exe", "Docs - Browser"),
    ] {
        w.exes.insert(window, exe);
        w.titles.insert(window, title.to_string());
    }
    Fake(Rc::new(RefCell::new(w)))
}

fn runner(sys: &Fake, config: &str) -> Runner<Fake> {
    let mut n = 0u32;
    let engine = Engine::new(
        crate::engine::Settings::default(),
        Catalogue::new(&HashMap::new(), &["game.exe".into()]),
        Box::new(move || {
            n += 1;
            format!("id{n}")
        }),
    );
    let mut r = Runner::new(
        sys.clone(),
        engine,
        Store::in_memory().unwrap(),
        "d".into(),
        Arc::new(AtomicU64::new(0)),
        Config::parse(config).unwrap(),
    );
    r.start().unwrap();
    r
}

const BOTH: &str = "[collectors]\ntitle = true\nocr = true\n";

fn run(sys: &Fake, r: &mut Runner<Fake>, seconds: u32) {
    for _ in 0..seconds {
        sys.0.borrow_mut().now += 1_000;
        r.tick().unwrap();
    }
}

fn switch(sys: &Fake, r: &mut Runner<Fake>, window: usize) {
    sys.0.borrow_mut().front = window;
    r.handle(Raw::Foreground(window)).unwrap();
}

/// Answer the oldest look asked for with `words`.
fn answer(sys: &Fake, words: &str) {
    let mut w = sys.0.borrow_mut();
    let request = w.asked.pop_front().expect("a look was asked for");
    w.answers.push_back(text(request.seq, words, request.seq));
}

fn stored(r: &Runner<Fake>) -> Vec<ContentRow> {
    r.store().content_between(0, i64::MAX).unwrap()
}

#[test]
fn titles_and_screen_text_are_stored_against_the_interval_they_were_read_in() {
    let sys = world();
    let mut r = runner(&sys, BOTH);
    run(&sys, &mut r, 3);
    answer(&sys, "fn main() {}");
    run(&sys, &mut r, 1);
    switch(&sys, &mut r, BROWSER);
    run(&sys, &mut r, 1);
    r.stop().unwrap();
    let rows = stored(&r);
    let seen: Vec<_> = rows.iter().map(|c| (c.kind.as_str(), c.exe.as_str(), c.text.as_str())).collect();
    assert_eq!(
        seen,
        [
            (KIND_TITLE, "code.exe", "plan.md - Editor"),
            (KIND_SCREEN, "code.exe", "fn main() {}"),
            (KIND_TITLE, "msedge.exe", "Docs - Browser"),
        ]
    );
    let events = r.store().events_between(0, i64::MAX).unwrap();
    for c in &rows {
        assert!(events.iter().any(|e| e.id == c.event_id), "{c:?} belongs to an interval");
    }
}

#[test]
fn nothing_is_read_while_the_collectors_are_off() {
    let sys = world();
    let mut r = runner(&sys, "");
    run(&sys, &mut r, 120);
    assert!(sys.0.borrow().read.is_empty());
    assert!(stored(&r).is_empty());
}

#[test]
fn each_collector_writes_only_its_own_rows() {
    let sys = world();
    let mut r = runner(&sys, "[collectors]\ntitle = true\n");
    run(&sys, &mut r, 60);
    assert!(sys.0.borrow().asked.is_empty(), "no look at the screen");
    assert_eq!(stored(&r).len(), 1);

    let sys = world();
    let mut r = runner(&sys, "[collectors]\nocr = true\n");
    run(&sys, &mut r, 3);
    answer(&sys, "words");
    run(&sys, &mut r, 1);
    let kinds: Vec<_> = stored(&r).into_iter().map(|c| c.kind).collect();
    assert_eq!(kinds, [KIND_SCREEN]);
}

#[test]
fn a_listed_game_is_never_read_and_an_answer_arriving_during_it_is_dropped() {
    let sys = world();
    let mut r = runner(&sys, BOTH);
    run(&sys, &mut r, 3);
    answer(&sys, "left over from the editor");
    sys.0.borrow_mut().read.clear();
    switch(&sys, &mut r, GAME);
    run(&sys, &mut r, 120);
    assert!(sys.0.borrow().read.is_empty(), "{:?}", sys.0.borrow().read);
    assert_eq!(stored(&r).len(), 1, "only the editor's title");
}

#[test]
fn pause_lock_display_off_and_sleep_stop_all_reading() {
    for stop in [
        Raw::Control(Control::Pause),
        Raw::Session(SessionEvt::Lock),
        Raw::Power(PowerEvt::DisplayOff),
        Raw::Power(PowerEvt::Suspend),
    ] {
        let sys = world();
        let mut r = runner(&sys, BOTH);
        run(&sys, &mut r, 3);
        answer(&sys, "asked for before");
        r.handle(stop.clone()).unwrap();
        sys.0.borrow_mut().read.clear();
        run(&sys, &mut r, 120);
        assert!(sys.0.borrow().read.is_empty(), "{stop:?}");
        assert_eq!(stored(&r).len(), 1, "{stop:?}: only the title from before");
    }
}

#[test]
fn a_window_that_turns_private_takes_the_pending_answer_with_it() {
    let sys = world();
    let mut r = runner(&sys, BOTH);
    switch(&sys, &mut r, BROWSER);
    run(&sys, &mut r, 3);
    answer(&sys, "what was in the private tab");
    sys.0.borrow_mut().titles.insert(BROWSER, "x - InPrivate - Browser".into());
    run(&sys, &mut r, 1);
    assert!(stored(&r).iter().all(|c| c.kind != KIND_SCREEN), "{:?}", stored(&r));
}

#[test]
fn losing_the_foreground_collector_stops_titles_and_screen_text_too() {
    let sys = world();
    let mut r = runner(&sys, BOTH);
    r.disable_idle();
    sys.0.borrow_mut().read.clear();
    run(&sys, &mut r, 60);
    assert!(sys.0.borrow().read.is_empty());
}

// ---- keeping and showing ----

fn recorded() -> (Fake, Runner<Fake>) {
    let sys = world();
    let mut r = runner(&sys, BOTH);
    run(&sys, &mut r, 3);
    answer(&sys, "first line\nsecond line");
    run(&sys, &mut r, 57);
    switch(&sys, &mut r, BROWSER);
    run(&sys, &mut r, 10);
    sys.0.borrow_mut().titles.insert(BROWSER, "x - InPrivate - Browser".into());
    run(&sys, &mut r, 20);
    sys.0.borrow_mut().titles.insert(BROWSER, "Docs - Browser".into());
    run(&sys, &mut r, 30);
    switch(&sys, &mut r, GAME);
    run(&sys, &mut r, 30);
    r.stop().unwrap();
    (sys, r)
}

#[test]
fn the_timeline_says_what_was_in_front_and_when() {
    let (sys, r) = recorded();
    let now = sys.0.borrow().now;
    let options = TimelineOptions { text: true, all: true };
    let out = timeline(r.store(), &TzOffset::fixed(0), T0, now, now, options).unwrap();
    let lines: Vec<&str> = out.lines().collect();
    assert!(lines[0].contains("code.exe  plan.md - Editor"), "{out}");
    assert_eq!(&lines[1..3], ["        | first line", "        | second line"], "{out}");
    assert!(lines[3].contains("msedge.exe  Docs - Browser"), "{out}");
    assert!(lines[4].contains("[private window]") && !lines[4].contains("Docs"), "{out}");
    assert!(lines[5].contains("msedge.exe  Docs - Browser"), "{out}");
    assert!(lines[6].contains("(a game; not recorded)"), "{out}");
    assert!(!out.contains("The Game") && !out.contains("InPrivate -"), "{out}");
}

#[test]
fn the_report_section_lists_titles_by_time_in_front() {
    let (sys, r) = recorded();
    let now = sys.0.borrow().now;
    let events = r.store().events_between(0, i64::MAX).unwrap();
    let content = stored(&r);
    let out = crate::screen_report::section(&events, &content, T0, now, now);
    let editor = out.find("code.exe  plan.md - Editor").expect(&out);
    let browser = out.find("msedge.exe  Docs - Browser").expect(&out);
    assert!(editor < browser, "{out}");
    assert!(out.contains("Screen text kept 1 times, unreadable 0, withheld 1"), "{out}");
    assert_eq!(crate::screen_report::section(&events, &[], T0, now, now), "");
}

#[test]
fn old_titles_and_screen_text_are_deleted_by_their_own_retention() {
    let (sys, mut r) = recorded();
    let now = sys.0.borrow().now;
    let rows = stored(&r).len();
    let day = 86_400_000;
    let keep = Config::parse("[retention]\nevents = 30\n").unwrap();
    assert_eq!(crate::retention::purge(r.store_mut(), &keep, now + 40 * day).unwrap().3, 0);
    assert_eq!(stored(&r).len(), rows);
    let short = Config::parse("[retention]\ncontent = 30\n").unwrap();
    assert_eq!(r.store().count_content_before(now + day).unwrap(), rows as i64);
    assert_eq!(crate::retention::purge(r.store_mut(), &short, now + 40 * day).unwrap().3, rows);
    assert!(stored(&r).is_empty());
}

#[test]
fn a_database_from_an_older_build_reads_as_having_none() {
    let path = std::env::temp_dir().join(format!("rhen-watch-old-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    drop(Store::open(&path).unwrap());
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("DROP TABLE content")
        .unwrap();
    let old = Store::open_read_only(&path).unwrap();
    assert!(!old.has_content());
    assert!(old.content_between(0, i64::MAX).unwrap().is_empty());
    assert_eq!(old.count_content_before(i64::MAX).unwrap(), 0);
    drop(old);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn content_settings_need_the_foreground_collector_and_normalise_skipped_apps() {
    assert!(Config::parse("").unwrap().content_settings().is_none(), "off until turned on");
    let off = Config::parse("[collectors]\nforeground = false\nidle = false\nocr = true\n").unwrap();
    assert!(off.content_settings().is_none());
    let on = Config::parse("[collectors]\nocr = true\n[content]\ninterval_secs = 10\nskip_apps = [\" Vault.EXE \"]\n").unwrap();
    let s = on.content_settings().unwrap();
    assert!(s.screen && !s.title);
    assert_eq!((s.interval_ms, s.skip_apps), (10_000, vec!["vault.exe".to_string()]));
    let template = Config::parse(crate::config::TEMPLATE).unwrap();
    assert_eq!(
        template.content,
        crate::config::ContentCfg::default(),
        "the template shows the defaults"
    );
}
