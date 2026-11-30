//! The command line: shared by `rhen-watch` (console) and `rhen-watchw` (no console, for autostart).

use std::path::PathBuf;

use crate::categories::{self, CategoryFile};
use crate::config::{self, Config};
use crate::model::Ms;
#[cfg(any(windows, target_os = "macos"))]
use crate::platform;
use crate::tz::TzOffset;
#[cfg(windows)]
use crate::{engine, ids, runner};
use crate::{paths, report, store};

const HELP: &str = "rhen-watch: local desktop activity recorder (observation only, nothing is sent anywhere)

USAGE
  rhen-watch run [--for SECONDS]     record until Ctrl+C, `rhen-watch stop`, or SECONDS have passed
  rhen-watch stop                    ask a running agent to stop and flush
  rhen-watch report [--day YYYY-MM-DD | --from YYYY-MM-DD --to YYYY-MM-DD] [--utc-offset-minutes N]
  rhen-watch timeline [--day YYYY-MM-DD] [--at HH:MM] [--text] [--all]
                                     what was in front and when; --text adds the text read from the screen
  rhen-watch status                  paths, size, last heartbeat, row counts
  rhen-watch export PATH             copy the database to a new file (safe while the agent runs; never overwrites)
  rhen-watch config init|path|show   write the default config / print its path / list every setting
  rhen-watch config set KEY VALUE    change one setting, keeping the file's comments (e.g. derive.session_gap_minutes 8)
  rhen-watch categories init [--from-config]|path|list [--uncategorised]|set EXE CATEGORY
                                     the per-exe category map (categories.toml); --from-config prints the
                                     [exe] text for an old config.toml [categories] table
  rhen-watch app                     open the settings window (Windows; also what rhen-watchw.exe does with no arguments)
  rhen-watch install                 copy to %LOCALAPPDATA%\\Programs\\rhen-watch (Windows) or ~/Applications/rhen-watch.app
                                     (macOS), start at logon (restarted if it crashes), start now; on Windows also a Start menu shortcut to the settings window
  rhen-watch uninstall [--purge]     stop, remove start at logon, the restart task and the program (--purge also deletes your data: the
                                     database, config, logs and the data folder)
  rhen-watch wipe --yes              delete the database, its sidecar files, the config and the log files
";

/// Set once `run` is recording; an error after that goes to the log only.
static RECORDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The console program.
pub fn main() {
    run_main(false);
}

/// The no-console program (`rhen-watchw`): a `run` that fails, before or after it is recording, also shows a message box,
/// because nothing else on screen would say why the tray icon never appeared.
pub fn main_windowless() {
    run_main(true);
}

/// The arguments the program acts on. The no-console program (`rhen-watchw.exe`) with none opens the settings window, so
/// a double click on the Start menu entry or the file does something visible; the console program keeps printing help.
pub fn effective_args(windowless: bool, args: Vec<String>) -> Vec<String> {
    if windowless && args.is_empty() {
        vec!["app".to_string()]
    } else {
        args
    }
}

/// The shown error for a panic outside the recording loop (opening the store, starting the hooks, ...).
const PANIC_OUTSIDE_LOOP: &str = "internal error (panic); see rhen-watch.log in the data folder";

/// Run `f`, turning a panic into an error so the no-console build can still say why it ended.
pub fn guarded(f: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|_| Err(PANIC_OUTSIDE_LOOP.to_string()))
}

/// Run `f` on its own thread and wait at most `limit` for it. Returns false if it was still running; the
/// caller then exits the process, which ends the thread. Used so a message box that nobody dismisses cannot
/// keep the process (and its program file) alive for ever.
pub fn wait_at_most(limit: std::time::Duration, f: impl FnOnce() + Send + 'static) -> bool {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        f();
        let _ = tx.send(());
    });
    rx.recv_timeout(limit).is_ok()
}

/// The error for a lock that could not be taken: only a lock another process holds is a duplicate start.
pub fn lock_error(e: std::fs::TryLockError) -> String {
    match e {
        std::fs::TryLockError::WouldBlock => ALREADY_RUNNING.to_string(),
        std::fs::TryLockError::Error(e) => format!("cannot lock run.lock in the data folder: {e}"),
    }
}

fn run_main(windowless: bool) {
    // The no-console build has nowhere to show a panic, so put it in the log.
    std::panic::set_hook(Box::new(|info| crate::log::error(&format!("internal error: {info}"))));
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(windows)]
    let args = effective_args(windowless, args);
    // `report | head` should end quietly, as Unix tools do, not panic on a closed pipe. Never for `run`: the
    // agent must not be killed by a reader going away.
    #[cfg(target_os = "macos")]
    if args.first().map(String::as_str) != Some("run") {
        platform::macos::default_sigpipe();
    }
    let code = match guarded(|| real_main(&args)) {
        Ok(()) => 0,
        Err(e) => {
            crate::log::error(&e);
            #[cfg(windows)]
            if windowless && let Some(title) = error_box_title(&args, RECORDING.load(std::sync::atomic::Ordering::SeqCst), &e) {
                platform::windows::message_box(title, &e);
            }
            #[cfg(not(windows))]
            let _ = windowless;
            1
        }
    };
    std::process::exit(code);
}

pub fn real_main(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("run") => cmd_run(&args[1..]),
        Some("stop") => cmd_stop(),
        Some("report") => cmd_report(&args[1..]),
        Some("timeline") => cmd_timeline(&args[1..]),
        Some("status") => cmd_status(),
        Some("export") => cmd_export(&args[1..]),
        Some("config") => cmd_config(&args[1..]),
        Some("categories") => cmd_categories(&args[1..]),
        Some("wipe") => cmd_wipe(&args[1..]),
        Some("app") => cmd_app(&args[1..]),
        Some("install") => cmd_install(),
        Some("uninstall") => cmd_uninstall(&args[1..]),
        Some("--help") | Some("-h") | Some("help") | None => {
            print!("{HELP}");
            Ok(())
        }
        Some(other) => Err(format!("unknown command \"{other}\"\n\n{HELP}")),
    }
}

pub(crate) fn flag_value<'a>(args: &'a [String], name: &str) -> Result<Option<&'a str>, String> {
    match args.iter().position(|a| a == name) {
        None => Ok(None),
        Some(i) => args
            .get(i + 1)
            .map(|v| Some(v.as_str()))
            .ok_or_else(|| format!("{name} needs a value")),
    }
}

pub(crate) fn dir() -> Result<PathBuf, String> {
    let d = paths::data_dir()?;
    std::fs::create_dir_all(&d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
    Ok(d)
}

/// The config for `run` and `report`: a leftover `[categories]` table stops both.
fn load_config(dir: &std::path::Path) -> Result<Config, String> {
    let cfg = Config::load(&dir.join("config.toml"))?;
    cfg.reject_legacy_categories()?;
    Ok(cfg)
}

/// Settings for `report`: a bad `categories.toml` is an error naming file, line and reason.
pub fn load_report_settings(dir: &std::path::Path) -> Result<(Config, categories::Catalogue), String> {
    let cfg = load_config(dir)?;
    let file = CategoryFile::load(&dir.join("categories.toml"))?;
    let catalogue = categories::Catalogue::with_file(&file, &cfg.extra_games);
    Ok((cfg, catalogue))
}

/// Settings for `run`: a bad `categories.toml` must not stop recording (a typo in a cosmetic file cannot open a
/// hole in the day), so it falls back to the built-in categories and returns the problem to log and record.
pub fn load_run_settings(dir: &std::path::Path) -> Result<(Config, categories::Catalogue, Option<String>), String> {
    let cfg = load_config(dir)?;
    let (file, problem) = categories::load_or_default(&dir.join("categories.toml"));
    let catalogue = categories::Catalogue::with_file(&file, &cfg.extra_games);
    Ok((cfg, catalogue, problem))
}

/// Would `run` accept the settings? The settings window asks before it starts the agent.
pub fn check_settings(dir: &std::path::Path) -> Result<(), String> {
    load_run_settings(dir).map(|_| ())
}

/// `install` proves the agent could start before it copies anything or touches the Run key.
pub fn check_settings_for_install(dir: &std::path::Path) -> Result<(), String> {
    check_settings(dir).map_err(|e| format!("{e}\nnothing was installed; fix the settings and run install again"))
}

/// The error `run` returns when another agent holds the lock. A duplicate start needs no message box.
pub const ALREADY_RUNNING: &str = "another rhen-watch is already running (use `rhen-watch stop`)";

/// Starts the error of a keep-alive start that failed for the same reason as the last one: logged, but no
/// message box, because the first refusal already showed one.
pub const REPEATED_REFUSAL: &str = "(repeated) ";

/// The title of the message box the no-console build shows for a failed command, or `None` for no box.
/// `run` gets one: "did not start" before recording began, "stopped" after (for example when writes
/// kept failing). A duplicate start is not an error the user needs to see.
pub fn error_box_title(args: &[String], recording: bool, error: &str) -> Option<&'static str> {
    // The settings window failing to open would otherwise leave nothing on screen. `--smoke` (CI) never shows a box.
    if args.first().map(String::as_str) == Some("app") {
        return (!args.iter().any(|a| a == "--smoke")).then_some("rhen-watch could not open its window");
    }
    if args.first().map(String::as_str) != Some("run") || error == ALREADY_RUNNING || error.starts_with(REPEATED_REFUSAL) {
        return None;
    }
    Some(if recording {
        "rhen-watch stopped"
    } else {
        "rhen-watch did not start"
    })
}

/// The settings lines `status` prints: whether `run` would accept the settings, and what it would degrade.
fn settings_lines(dir: &std::path::Path) -> Vec<String> {
    match load_run_settings(dir) {
        Err(e) => vec![format!("settings: ERROR {e} (the agent will not start)")],
        Ok((_, _, None)) => vec!["settings: ok".to_string()],
        Ok((_, _, Some(problem))) => vec![
            "settings: ok".to_string(),
            format!("{problem} (the agent records with the built-in categories)"),
        ],
    }
}

/// What `config show` prints: every setting, then the error `run` would stop on, if any.
pub fn config_show_text(dir: &std::path::Path) -> Result<String, String> {
    match load_config(dir) {
        Ok(cfg) => Ok(config::show(&cfg)),
        Err(e) => {
            // Still list what parses, then say the agent would not start.
            let mut out = Config::load(&dir.join("config.toml")).map(|c| config::show(&c)).unwrap_or_default();
            out.push_str(&format!("settings: ERROR {e} (the agent will not start)\n"));
            Ok(out)
        }
    }
}

fn cmd_config(args: &[String]) -> Result<(), String> {
    let d = dir()?;
    let path = d.join("config.toml");
    match args.first().map(String::as_str) {
        Some("path") => {
            println!("{}", path.display());
            Ok(())
        }
        Some("init") => {
            if path.exists() {
                return Err(format!("{} already exists; edit it, or delete it to start again", path.display()));
            }
            std::fs::write(&path, config::TEMPLATE).map_err(|e| e.to_string())?;
            println!("wrote {}", path.display());
            Ok(())
        }
        Some("show") => {
            print!("{}", config_show_text(&d)?);
            Ok(())
        }
        Some("set") => match (args.get(1), args.get(2)) {
            (Some(key), Some(value)) if args.len() == 3 => {
                println!("{}", config::set_and_write(&path, key, value)?);
                Ok(())
            }
            _ => Err("usage: rhen-watch config set KEY VALUE (see `rhen-watch config show` for the keys)".into()),
        },
        _ => Err("usage: rhen-watch config init|path|show|set".into()),
    }
}

fn cmd_categories(args: &[String]) -> Result<(), String> {
    let d = dir()?;
    let path = d.join("categories.toml");
    match args.first().map(String::as_str) {
        Some("path") => {
            println!("{}", path.display());
            Ok(())
        }
        Some("init") if args.iter().any(|a| a == "--from-config") => {
            let text = config::read_text(&d.join("config.toml"), "config.toml")?.unwrap_or_default();
            // Printed, never written: the user saves it, so neither file is rewritten behind their back.
            print!("{}", categories::migrate_from_config(&text)?);
            Ok(())
        }
        Some("init") => {
            if path.exists() {
                return Err(format!("{} already exists; edit it, or delete it to start again", path.display()));
            }
            std::fs::write(&path, categories::init_text()).map_err(|e| e.to_string())?;
            println!("wrote {}", path.display());
            Ok(())
        }
        Some("set") => match (args.get(1), args.get(2)) {
            (Some(exe), Some(category)) if args.len() == 3 => {
                let existing = config::read_text(&path, "categories.toml")?;
                let (text, warnings) = categories::set_entry(existing.as_deref(), exe, category)?;
                config::write_atomic(&path, &text)?;
                for w in warnings {
                    crate::log::warn(&w);
                }
                println!(
                    "{} = {category}; takes effect when the agent restarts, and in the next report",
                    exe.to_ascii_lowercase()
                );
                Ok(())
            }
            _ => Err("usage: rhen-watch categories set EXE CATEGORY (for example: categories set foo.exe editor)".into()),
        },
        Some("list") => {
            let file = CategoryFile::load(&path)?;
            let cat = categories::Catalogue::with_file(&file, &[]);
            if args.iter().any(|a| a == "--uncategorised") {
                let db = d.join("activity.db");
                if !db.exists() {
                    return Err("no database yet; run `rhen-watch run` first".into());
                }
                let store = store::Store::open_read_only(&db).map_err(|e| e.to_string())?;
                let totals = store.app_time_totals().map_err(|e| e.to_string())?;
                let cat = cat.with_declared(store.declared_apps().map_err(|e| e.to_string())?);
                let list = categories::uncategorised(&totals, &cat, 15);
                if list.is_empty() {
                    println!("Every app seen so far has a category.");
                }
                for (exe, ms) in list {
                    println!("{exe:<28} {:>8}   {}", report::fmt_duration(ms), categories::paste_line(&exe));
                }
            } else {
                for (exe, category, source) in cat.entries(&file) {
                    println!("{exe:<28} {category:<10} {:<8} {source}", cat.group_of_category(&category));
                }
            }
            Ok(())
        }
        _ => Err("usage: rhen-watch categories init [--from-config]|path|list [--uncategorised]|set EXE CATEGORY".into()),
    }
}

fn cmd_wipe(args: &[String]) -> Result<(), String> {
    if !args.iter().any(|a| a == "--yes") {
        return Err(format!(
            "this deletes the database, config and log files rhen-watch keeps in {}; run again with --yes",
            paths::data_dir()?.display()
        ));
    }
    wipe(false)
}

/// Delete what rhen-watch keeps; `remove_dir` (purge) also removes the data folder when nothing else is in it.
/// Console output only: the log file is among the things deleted.
fn wipe(remove_dir: bool) -> Result<(), String> {
    for p in crate::handover::wipe_files(&paths::data_dir()?, remove_dir)? {
        println!("deleted {}", p.display());
    }
    Ok(())
}

fn cmd_export(args: &[String]) -> Result<(), String> {
    let [dest] = args else {
        return Err("usage: rhen-watch export PATH (a new file; an existing one is never overwritten)".into());
    };
    let size = crate::handover::export_db(&dir()?.join("activity.db"), std::path::Path::new(dest))?;
    let path = std::fs::canonicalize(dest).unwrap_or_else(|_| PathBuf::from(dest));
    println!("{} ({:.2} MB)", path.display(), size as f64 / 1_048_576.0);
    Ok(())
}

/// True while an agent holds `run.lock` (the OS drops it if the process dies). The probe takes a shared lock,
/// so two probes at once do not see each other as an agent; the agent's exclusive lock still refuses it.
pub fn agent_running(dir: &std::path::Path) -> bool {
    match std::fs::OpenOptions::new().write(true).open(dir.join("run.lock")) {
        Ok(f) => matches!(f.try_lock_shared(), Err(std::fs::TryLockError::WouldBlock)),
        Err(_) => false,
    }
}

/// Take the exclusive run lock, trying `tries` times `delay` apart. A `status` or `install` probe holds the file
/// for a moment, and that must not make a starting agent give up as "already running".
pub fn lock_with_retry(lock: &std::fs::File, tries: u32, delay: std::time::Duration) -> Result<(), String> {
    for attempt in 0..tries.max(1) {
        match lock.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) if attempt + 1 < tries => std::thread::sleep(delay),
            Err(e) => return Err(lock_error(e)),
        }
    }
    unreachable!("the loop returns on its last try")
}

fn cmd_status() -> Result<(), String> {
    let mut out = String::new();
    let result = status_report(&dir()?, &mut out);
    // Print what was collected even when the database could not be read.
    print!("{out}");
    result
}

/// What `status` prints.
pub fn status_text(d: &std::path::Path) -> Result<String, String> {
    let mut out = String::new();
    status_report(d, &mut out)?;
    Ok(out)
}

/// Fills `out` as it goes, so the caller can print what was collected even when a later step fails.
pub fn status_report(d: &std::path::Path, out: &mut String) -> Result<(), String> {
    use std::fmt::Write;
    let _ = writeln!(out, "data directory: {}", d.display());
    let _ = writeln!(out, "agent: {}", if agent_running(d) { "running" } else { "not running" });
    let _ = writeln!(out, "{}", restart_status(d));
    let reason = std::fs::read_to_string(d.join(NOT_STARTING_FILE)).ok();
    if let Some(line) = crate::restart::not_starting_line(agent_running(d), reason.as_deref()) {
        let _ = writeln!(out, "{line}");
    }
    for line in settings_lines(d) {
        out.push_str(&line);
        out.push('\n');
    }
    let db = d.join("activity.db");
    if !db.exists() {
        out.push_str("no database yet; run `rhen-watch run`\n");
        return Ok(());
    }
    // Read-only: a diagnostic must never migrate the file or contend with a running agent.
    let store = store::Store::open_read_only(&db).map_err(|e| e.to_string())?;
    match store.schema_version().map_err(|e| e.to_string())? {
        Some(v) => {
            let _ = writeln!(out, "schema version: {v}");
        }
        None => out.push_str("schema version: unknown\n"),
    }
    let _ = writeln!(
        out,
        "database: {:.2} MB, {} events",
        store.db_bytes() as f64 / 1_048_576.0,
        store.count_events().map_err(|e| e.to_string())?
    );
    match store.last_heartbeat().map_err(|e| e.to_string())? {
        Some(t) => {
            let _ = writeln!(out, "last heartbeat: {} s ago", (now_ms() - t) / 1000);
        }
        None => out.push_str("no heartbeat recorded\n"),
    }
    let _ = writeln!(out, "open intervals: {}", store.open_rows().len());
    Ok(())
}

/// The `restart on crash:` line: a live look at the task, and the reason `install` saved if it could not register one.
fn restart_status(dir: &std::path::Path) -> String {
    #[cfg(target_os = "macos")]
    if platform::macos_install::agent_plist().is_ok_and(|p| p.exists()) {
        return "restart on crash: yes (LaunchAgent)".to_string();
    }
    #[cfg(windows)]
    let present = platform::windows::task_present();
    #[cfg(not(windows))]
    let present = false;
    let reason = std::fs::read_to_string(dir.join(REASON_FILE)).ok();
    let reason = reason.as_deref().map(str::trim).filter(|r| !r.is_empty());
    #[cfg(target_os = "macos")]
    let reason = reason.or(Some("no LaunchAgent; run `rhen-watch install`"));
    #[cfg(not(any(windows, target_os = "macos")))]
    let reason = reason.or(Some("Windows and macOS only"));
    crate::restart::status_line(present, reason)
}

/// Why the last `run` refused to start (a bad config). Cleared by the next successful start. Listed in `handover::OWNED`.
pub(crate) const NOT_STARTING_FILE: &str = "not-starting.txt";

/// Leave why a start failed before recording where `status` shows it (macOS; Windows uses `refused`).
#[cfg(target_os = "macos")]
pub(crate) fn note_not_starting(d: &std::path::Path, e: &str) {
    let _ = std::fs::write(d.join(NOT_STARTING_FILE), e);
}

/// Recording: an earlier "not starting" reason is stale.
#[cfg(target_os = "macos")]
pub(crate) fn clear_not_starting(d: &std::path::Path) {
    let _ = std::fs::remove_file(d.join(NOT_STARTING_FILE));
}

/// Present after a requested stop; the keep-alive leaves the agent stopped while it exists. Removed by the next
/// real start. Listed in `handover::OWNED`.
pub(crate) const STOPPED_FILE: &str = "stopped-by-user.txt";
pub(crate) const STOPPED_TEXT: &str = "stopped on request; the keep-alive leaves it alone until the next logon or install\n";

/// Why `install` could not register the restart task (absent when it did). Listed in `handover::OWNED`.
pub(crate) const REASON_FILE: &str = "restart-reason.txt";

pub fn now_ms() -> Ms {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as Ms)
        .unwrap_or(0)
}

/// The user's time zone: per-instant offsets on Windows and macOS, UTC elsewhere.
pub(crate) fn local_tz() -> TzOffset {
    #[cfg(windows)]
    {
        platform::windows::local_tz()
    }
    #[cfg(target_os = "macos")]
    {
        platform::macos::local_tz()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        TzOffset::fixed(0)
    }
}

/// Days since 1970-01-01 for a civil date (proleptic Gregorian).
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `2026-11-06` as a local day number.
pub fn parse_day(v: &str) -> Result<i64, String> {
    let parts: Vec<i64> = v.split('-').filter_map(|p| p.parse().ok()).collect();
    if parts.len() != 3 || !(1..=12).contains(&parts[1]) || !(1..=31).contains(&parts[2]) {
        return Err("--day must look like 2026-11-06".into());
    }
    Ok(days_from_civil(parts[0], parts[1], parts[2]))
}

/// The days from `from` to `to`, both included.
pub fn day_range(from: &str, to: &str) -> Result<Vec<i64>, String> {
    let (a, b) = (
        parse_day(from).map_err(|_| "--from must look like 2026-11-06")?,
        parse_day(to).map_err(|_| "--to must look like 2026-11-09")?,
    );
    if b < a {
        return Err("--from must not be later than --to".into());
    }
    if b - a >= 366 {
        return Err("--from and --to can span at most 366 days".into());
    }
    Ok((a..=b).collect())
}

/// One report per local day. Several days each get a `==== YYYY-MM-DD ====` heading; a single day prints as before.
pub fn report_days(
    store: &store::Store,
    cfg: &Config,
    catalogue: &categories::Catalogue,
    tz: &TzOffset,
    now: Ms,
    days: &[i64],
) -> Result<String, String> {
    let open_until = store.last_heartbeat().map_err(|e| e.to_string())?.unwrap_or(now).min(now);
    // Apps that declared a category for themselves fill the gaps the tables leave.
    let catalogue = &catalogue.clone().with_declared(store.declared_apps().map_err(|e| e.to_string())?);
    let params = crate::derive::Params::from(&cfg.derive);
    let mut out = String::new();
    for &day in days {
        let (from, to) = tz.day_window(day);
        let (y, m, dd) = civil_from_days(day);
        let label = format!("{y:04}-{m:02}-{dd:02}");
        if days.len() > 1 {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("==== {label} ====\n"));
        }
        out.push_str(&report::build(
            store,
            &report::ReportInput {
                label: &label,
                from,
                to,
                open_until,
                tz: tz.clone(),
                catalogue,
                params: &params,
                idle_collector: cfg.idle_enabled(),
            },
        )?);
    }
    Ok(out)
}

/// A clock time as minutes after midnight.
pub fn parse_clock(v: &str) -> Result<i64, String> {
    let bad = || "--at must look like 21:30".to_string();
    let (h, m) = v.split_once(':').ok_or_else(bad)?;
    let (h, m): (i64, i64) = (h.parse().map_err(|_| bad())?, m.parse().map_err(|_| bad())?);
    if !(0..24).contains(&h) || !(0..60).contains(&m) {
        return Err(bad());
    }
    Ok(h * 60 + m)
}

/// `timeline [--day D] [--at HH:MM] [--text] [--all]`: what was in front, and when. `--at` shows the five minutes
/// either side of that time, with the screen text.
fn cmd_timeline(args: &[String]) -> Result<(), String> {
    const AROUND_MS: Ms = 5 * 60_000;
    let db = dir()?.join("activity.db");
    if !db.exists() {
        return Err("no database yet; run `rhen-watch run` first".into());
    }
    let tz = local_tz();
    let now = now_ms();
    let day = match flag_value(args, "--day")? {
        Some(v) => parse_day(v)?,
        None => tz.day_of(now),
    };
    let (mut from, mut to) = tz.day_window(day);
    let mut options = crate::screen_report::TimelineOptions {
        text: args.iter().any(|a| a == "--text"),
        all: args.iter().any(|a| a == "--all"),
    };
    if let Some(v) = flag_value(args, "--at")? {
        // Clock time on that day; on the two days a year the clocks change this can be an hour out.
        let at = from + parse_clock(v)? * 60_000;
        (from, to) = (at - AROUND_MS, at + AROUND_MS);
        options.text = true;
    }
    let store = store::Store::open_read_only(&db).map_err(|e| e.to_string())?;
    let open_until = store.last_heartbeat().map_err(|e| e.to_string())?.unwrap_or(now).min(now);
    print!("{}", crate::screen_report::timeline(&store, &tz, from, to, open_until, options)?);
    Ok(())
}

fn cmd_report(args: &[String]) -> Result<(), String> {
    let d = dir()?;
    // Settings first: a leftover [categories] table or a bad categories.toml is the more useful thing to hear.
    let (cfg, catalogue) = load_report_settings(&d)?;
    let db = d.join("activity.db");
    if !db.exists() {
        return Err("no database yet; run `rhen-watch run` first".into());
    }
    // A fixed offset overrides the zone; otherwise each end of the day gets its own offset.
    let tz = match flag_value(args, "--utc-offset-minutes")? {
        Some(v) => TzOffset::fixed(v.parse().map_err(|_| "--utc-offset-minutes must be a whole number".to_string())?),
        None => local_tz(),
    };
    let now = now_ms();
    let days = match (flag_value(args, "--day")?, flag_value(args, "--from")?, flag_value(args, "--to")?) {
        (Some(_), Some(_), _) | (Some(_), _, Some(_)) => return Err("use --day, or --from with --to, not both".into()),
        (Some(v), None, None) => vec![parse_day(v)?],
        (None, Some(from), Some(to)) => day_range(from, to)?,
        (None, Some(_), None) | (None, None, Some(_)) => return Err("--from and --to go together".into()),
        (None, None, None) => vec![tz.day_of(now)],
    };
    let store = store::Store::open_read_only(&db).map_err(|e| e.to_string())?;
    print!("{}", report_days(&store, &cfg, &catalogue, &tz, now, &days)?);
    Ok(())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn cmd_stop() -> Result<(), String> {
    Err("rhen-watch records on Windows and macOS only in this version".into())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn cmd_run(_args: &[String]) -> Result<(), String> {
    Err("rhen-watch records on Windows and macOS only in this version (report, status and config work anywhere)".into())
}

#[cfg(target_os = "macos")]
fn cmd_stop() -> Result<(), String> {
    let d = dir()?;
    let pid = platform::macos::signal_stop(&d)?;
    // Wait for the clean stop to finish (the lock is released at exit), so a script can rely on it.
    for _ in 0..100 {
        if !agent_running(&d) {
            println!("stopped (process {pid})");
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err(format!("asked process {pid} to stop, but it is still running after 10 s"))
}

#[cfg(target_os = "macos")]
fn cmd_run(args: &[String]) -> Result<(), String> {
    platform::macos_run::cmd_run(args)
}

/// A held run lock is a duplicate start, not a refusal: the keep-alive says nothing, a hand start reports it, and
/// neither writes `not-starting.txt` (which would hold off a later keep-alive revival). `None` for any other lock error.
pub(crate) fn duplicate_start(keepalive: bool, error: &str) -> Option<Result<(), String>> {
    (error == ALREADY_RUNNING).then(|| if keepalive { Ok(()) } else { Err(error.to_string()) })
}

#[cfg(windows)]
const ELEVATED_INSTALL_WARNING: &str = "rhen-watch: warning: this prompt is running as administrator, so the agent will too. \
A normal prompt will not be able to stop or uninstall it: use tray Quit or an administrator prompt, \
or uninstall and install again from a normal PowerShell.";

#[cfg(windows)]
fn cmd_stop() -> Result<(), String> {
    use platform::windows::StopSignal;
    match platform::windows::signal_stop(&dir()?) {
        StopSignal::Sent => {
            println!("stop requested; the agent flushes and exits within a few seconds");
            Ok(())
        }
        StopSignal::AccessDenied => Err(platform::windows_install::ELEVATED_AGENT.into()),
        StopSignal::NotRunning => {
            // Nothing to signal, but the user's intent stands: a crashed agent must not come back at the next
            // keep-alive tick.
            let _ = std::fs::write(dir()?.join(STOPPED_FILE), STOPPED_TEXT);
            Err("no running agent found in this logon session (the keep-alive will leave it stopped)".into())
        }
    }
}

#[cfg(windows)]
fn cmd_run(args: &[String]) -> Result<(), String> {
    use std::fs::OpenOptions;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    use platform::windows as win;

    if win::in_session_zero() {
        return Err("refusing to run in session 0 (a service); run it as the logged-in user".into());
    }
    let limit = match flag_value(args, "--for")? {
        Some(v) => Some(Duration::from_secs(
            v.parse().map_err(|_| "--for needs a number of seconds".to_string())?,
        )),
        None => None,
    };
    let d = dir()?;
    let keepalive = args.iter().any(|a| a == "--keepalive");
    if keepalive && !keepalive_wanted(&d) {
        return Ok(());
    }

    // One agent per data directory. The OS drops the lock if the process dies. It comes first so a second copy
    // (the every-minute keep-alive, or a double start) does no work and leaves no trace in the data folder.
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(d.join("run.lock"))
        .map_err(|e| e.to_string())?;
    // About a second of retries: a status or install probe may be holding the file for a moment. The
    // every-minute keep-alive does not wait, and finding the agent already running is its normal case: say nothing.
    match lock_with_retry(&lock, if keepalive { 1 } else { 10 }, Duration::from_millis(100)) {
        Ok(()) => {}
        Err(e) => match duplicate_start(keepalive, &e) {
            Some(result) => return result,
            None => return Err(refused(&d, keepalive, e)),
        },
    }
    // The keep-alive checked the marker before it had the lock. A `stop` in between ends the agent and frees the
    // lock, so look again now that the lock is ours.
    if keepalive && !keepalive_wanted(&d) {
        return Ok(());
    }
    if let Err(e) = win::restrict_dir(&d) {
        crate::log::warn(&format!("could not restrict the data directory to your user: {e}"));
    }
    if d.to_string_lossy().starts_with("\\\\") {
        crate::log::warn("the data directory is on a network share; SQLite write-ahead logging is unsafe there");
    }

    // A leftover [categories] table in config.toml stops the agent; a bad categories.toml does not.
    // A bad config is deterministic: restarting cannot fix it.
    let (cfg, catalogue, category_error) = match load_run_settings(&d) {
        Ok(v) => v,
        Err(e) => {
            // Say it once (the error box, the log) and leave the reason where `status` shows it; the keep-alive
            // then waits until the settings are edited.
            return Err(refused(&d, keepalive, e));
        }
    };

    // Past config and the lock: an earlier "stopped by you" marker is stale.
    let _ = std::fs::remove_file(d.join(STOPPED_FILE));
    // A state left by the previous run is stale; the first tick writes the real one.
    let _ = std::fs::remove_file(d.join(crate::app_model::STATE_FILE));
    let stop_event = win::StopEvent::create(&d).map_err(|e| refused(&d, keepalive, e))?;
    win::install_ctrl_handler();
    win::set_data_dir(&d);

    let mut store = store::Store::open(&d.join("activity.db")).map_err(|e| refused(&d, keepalive, e.to_string()))?;
    store.set_tz(local_tz());
    let device = match store.meta("device").map_err(|e| e.to_string())? {
        Some(v) => v,
        None => {
            let v = ids::device_id();
            store.set_meta("device", &v).map_err(|e| e.to_string())?;
            v
        }
    };
    if let Some((from, to)) = store.recover(&device, now_ms()).map_err(|e| e.to_string())? {
        println!(
            "previous run ended without a clean stop; {} s recorded as unknown",
            (to - from) / 1000
        );
    }
    for category in catalogue.groupless() {
        crate::log::warn(&format!(
            "category \"{category}\" has no group, so it counts as other (add it under [group] in categories.toml)"
        ));
    }
    if cfg.collectors.idle && !cfg.collectors.foreground {
        crate::log::warn(
            "collectors.idle needs collectors.foreground (a game in front could not be spotted), so idle and input are not recorded",
        );
    }
    if (cfg.collectors.title || cfg.collectors.ocr) && !cfg.collectors.foreground {
        crate::log::warn(
            "collectors.title and collectors.ocr need collectors.foreground (a game in front could not be spotted), so nothing is read",
        );
    }
    let settings = engine::Settings {
        idle_threshold_ms: cfg.idle_threshold_secs.unwrap_or(120).saturating_mul(1000),
        foreground: cfg.collectors.foreground,
        idle: cfg.idle_enabled(),
        session: cfg.collectors.session,
        power: cfg.collectors.power,
        ..Default::default()
    };
    let engine = engine::Engine::new(settings, catalogue, ids::generator(now_ms));
    let dropped = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut run = runner::Runner::new(win::WinSys, engine, store, device, dropped.clone(), cfg.clone());
    run.set_categories(if category_error.is_some() {
        "degraded"
    } else if d.join("categories.toml").exists() {
        "file"
    } else {
        "default"
    });

    let (tx, rx) = std::sync::mpsc::sync_channel::<runner::Raw>(1024);
    let (mut hooks, missing) = win::Hooks::start(tx, cfg.collectors.foreground, cfg.collectors.session, cfg.collectors.power)
        .map_err(|e| refused(&d, keepalive, e))?;
    crate::log::info(&format!(
        "rhen-watch recording to {} (Ctrl+C or `rhen-watch stop` to end)",
        d.display()
    ));

    let started = Instant::now();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<(), String> {
        run.start()?;
        RECORDING.store(true, Ordering::SeqCst);
        // Recording: any earlier "not starting" reason is stale.
        let _ = std::fs::remove_file(d.join(NOT_STARTING_FILE));
        if let Some(e) = &category_error {
            crate::log::warn(&format!("{e}; recording with the built-in categories"));
            run.degraded(&["categories.toml".to_string()])?;
        }
        if !missing.is_empty() {
            crate::log::warn(&format!("could not register for: {} (recorded as degraded)", missing.join(", ")));
            run.degraded(&missing)?;
            if missing.iter().any(|m| m == "foreground") {
                crate::log::warn("the foreground hook failed, so idle and input are not recorded (a game in front could not be spotted)");
                run.disable_idle();
            }
        }
        loop {
            if win::STOP.load(Ordering::SeqCst) || stop_event.signalled() || limit.is_some_and(|l| started.elapsed() >= l) {
                return Ok(());
            }
            match rx.recv_timeout(Duration::from_millis(1000)) {
                Ok(raw) => run.handle(raw)?,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("the hook thread ended".into());
                }
            }
            // Work through what is already queued first, so a re-read after a drop sees the state they leave.
            while let Ok(raw) = rx.try_recv() {
                run.handle(raw)?;
            }
            // Mirror the hook thread's drop counter into the runner's.
            dropped.store(win::DROPPED.load(Ordering::Relaxed), Ordering::Relaxed);
            run.tick()?;
            win::set_state(run.state());
        }
    }));
    // Whatever happened, close what is open so the report shows an honest end. This comes before the hooks
    // are torn down so a console close or logoff handler waiting on `STOPPED` is released as early as possible.
    let stopped = if result.is_err() { run.stop_after_panic() } else { run.stop() };
    win::STOPPED.store(true, Ordering::SeqCst);
    hooks.stop();
    // A requested stop exits 0 even if the final write failed (said in the log), so the restart task leaves it
    // stopped; a failure or a panic exits non-zero and the task brings the agent back.
    if let (Ok(Ok(())), Err(e)) = (&result, &stopped) {
        crate::log::error(&format!("the final write at stop failed: {e}"));
    }
    // Leave a marker for a requested stop so the keep-alive does not bring the agent back; a failure or a panic
    // leaves none, and the keep-alive revives the agent within a minute.
    if matches!(&result, Ok(Ok(()))) {
        let _ = std::fs::write(d.join(STOPPED_FILE), STOPPED_TEXT);
    }
    crate::restart::end_of_run(result.ok())
}

/// The keep-alive's gate (see `restart::keepalive_should_start`).
#[cfg(windows)]
fn keepalive_wanted(d: &std::path::Path) -> bool {
    let mtime = |n: &str| std::fs::metadata(d.join(n)).and_then(|m| m.modified()).ok();
    let settings = ["config.toml", "categories.toml"].iter().filter_map(|n| mtime(n)).max();
    crate::restart::keepalive_should_start(
        d.join(STOPPED_FILE).exists(),
        mtime(NOT_STARTING_FILE),
        settings,
        std::time::SystemTime::now(),
    )
}

/// A start that failed before recording: leave the reason where `status` shows it, so the keep-alive does not
/// try (and show an error box) every minute. Returns the error; a keep-alive that fails for the same reason as
/// the last refusal gets it with `REPEATED_REFUSAL` in front, so it is logged but shows no second box.
#[cfg(windows)]
fn refused(d: &std::path::Path, keepalive: bool, e: String) -> String {
    let path = d.join(NOT_STARTING_FILE);
    let same = keepalive && std::fs::read_to_string(&path).is_ok_and(|old| old == e);
    let _ = std::fs::write(&path, &e);
    if same { format!("{REPEATED_REFUSAL}{e}") } else { e }
}

#[cfg(not(windows))]
fn cmd_app(_args: &[String]) -> Result<(), String> {
    Err("the settings window is for Windows (on macOS use the menu bar item)".into())
}

/// `app [--smoke]`: the settings window. `--smoke` builds it without showing it, checks its controls and exits (CI).
#[cfg(windows)]
fn cmd_app(args: &[String]) -> Result<(), String> {
    platform::windows_app::run(args.iter().any(|a| a == "--smoke"))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn cmd_install() -> Result<(), String> {
    Err("install is for Windows and macOS".into())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn cmd_uninstall(_args: &[String]) -> Result<(), String> {
    Err("uninstall is for Windows and macOS".into())
}

#[cfg(target_os = "macos")]
fn cmd_install() -> Result<(), String> {
    platform::macos_install::install(&dir()?)
}

#[cfg(target_os = "macos")]
fn cmd_uninstall(args: &[String]) -> Result<(), String> {
    let d = dir()?;
    platform::macos_install::uninstall(&d)?;
    if args.iter().any(|a| a == "--purge") {
        wipe(true)?;
    } else {
        println!("Your data is kept in {}; add --purge to delete it.", d.display());
    }
    println!("Uninstalled.");
    Ok(())
}

#[cfg(windows)]
fn cmd_install() -> Result<(), String> {
    use platform::windows_install as inst;

    // An elevated install starts an agent that a normal prompt can neither stop nor uninstall.
    // Say so before anything changes; `stop` names the same cause when it meets one. It is a
    // warning, not a refusal, because some setups (CI runners among them) have no normal prompt.
    if platform::windows::is_elevated() {
        eprintln!("{ELEVATED_INSTALL_WARNING}");
    }
    // Prove the new binary would start before anything is copied or the Run key is touched.
    check_settings_for_install(&dir()?)?;
    let here = std::env::current_exe().map_err(|e| e.to_string())?;
    let src_dir = here.parent().ok_or("cannot find the folder this program is in")?.to_path_buf();
    let dest = inst::install_dir()?;
    let names = ["rhen-watch.exe", "rhen-watchw.exe"];
    for n in names {
        if !src_dir.join(n).exists() {
            return Err(format!(
                "{n} must sit next to this program to install it (looked in {})",
                src_dir.display()
            ));
        }
    }
    // An open settings window holds rhen-watchw.exe: close it first, and change nothing if it will not close.
    inst::close_app_window()?;
    inst::stop_and_wait()?;
    std::fs::create_dir_all(&dest).map_err(|e| format!("cannot create {}: {e}", dest.display()))?;
    let same = match (src_dir.canonicalize(), dest.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if !same {
        let targets: Vec<PathBuf> = names.iter().map(|n| dest.join(n)).collect();
        inst::wait_released(&targets)?;
        // Copy both under temporary names first, so a failure leaves the old pair untouched.
        let staged: Vec<(PathBuf, PathBuf)> = names.iter().map(|n| (dest.join(format!("{n}.new")), dest.join(n))).collect();
        for (n, (tmp, _)) in names.iter().zip(&staged) {
            if let Err(e) = std::fs::copy(src_dir.join(n), tmp) {
                for (t, _) in &staged {
                    let _ = std::fs::remove_file(t);
                }
                return Err(format!("cannot copy {n}: {e}"));
            }
        }
        for (tmp, target) in &staged {
            std::fs::rename(tmp, target).map_err(|e| format!("cannot replace {}: {e}", target.display()))?;
        }
    }
    let gui = dest.join("rhen-watchw.exe");
    let data = paths::data_dir()?;
    // Prefer a per-user Scheduled Task: it starts the agent at logon and restarts it if it crashes or is killed.
    // If it cannot be registered (or started), fall back to the HKCU Run entry, which only starts it at logon.
    let autostart = inst::enable_autostart(&gui, &data, true)?;
    // With a Run entry the agent is started directly; DETACHED_PROCESS | CREATE_NO_WINDOW lets it outlive this
    // console and show no window of its own. Through the task there is no child of ours to watch.
    let mut child = if autostart.start_via_task() {
        None
    } else {
        Some(inst::spawn_agent(&gui).map_err(|e| format!("installed, but could not start it: {e}"))?)
    };
    // Prove it is alive: it holds run.lock once it is recording, and it must not have exited.
    let started = std::time::Instant::now();
    loop {
        if let Some(status) = child
            .as_mut()
            .map(|c| c.try_wait().map_err(|e| e.to_string()))
            .transpose()?
            .flatten()
        {
            return Err(format!(
                "installed, but the agent exited at once ({status}); see rhen-watch.log in {}",
                data.display()
            ));
        }
        if agent_running(&data) {
            break;
        }
        let patience = if autostart.start_via_task() { 15 } else { 5 };
        if started.elapsed() > std::time::Duration::from_secs(patience) {
            return Err(format!(
                "installed, but the agent did not start recording within {patience} seconds; see rhen-watch.log in {}",
                data.display()
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    // Last, so a failed install leaves no Start menu entry behind.
    // The Start menu entry. It is a convenience: a policy-locked Start menu must not fail the install.
    match inst::create_start_menu_shortcut(&dest, &gui) {
        Ok(lnk) => crate::log::info(&format!("Start menu entry: {}", lnk.display())),
        Err(e) => crate::log::warn(&format!(
            "could not add the Start menu entry ({e}); open settings from the tray icon instead"
        )),
    }
    // So `rhen-watch` works from a new PowerShell. A convenience, like the Start menu entry: a warning, not a failure.
    if let Err(e) = inst::add_to_user_path(&dest) {
        crate::log::warn(&format!(
            "could not add {} to your PATH ({e}); use the full path instead",
            dest.display()
        ));
    }
    crate::log::info(&format!("installed to {}", dest.display()));
    println!("It starts when you log on and is running now (look for the tray icon).");
    println!("Open a new PowerShell and run: rhen-watch status");
    println!("Settings: open \"rhen-watch\" from the Start menu, or the tray icon's Open settings.");
    println!("{}", crate::restart::status_line(autostart.start_via_task(), autostart.reason()));
    println!("Report:    {}\\rhen-watch.exe report", dest.display());
    println!("Stop:      {}\\rhen-watch.exe stop", dest.display());
    println!(
        "Uninstall: {}\\rhen-watch.exe uninstall   (add --purge to delete your data too)",
        dest.display()
    );
    Ok(())
}

#[cfg(windows)]
fn cmd_uninstall(args: &[String]) -> Result<(), String> {
    use platform::windows_install as inst;

    let dest = inst::install_dir()?;
    // Close an open settings window before anything changes: it holds the program file.
    inst::close_app_window()?;
    // Remove the tasks first, or the keep-alive could restart an agent that had crashed earlier, between the stop
    // and the delete.
    platform::windows::delete_task()?;
    inst::stop_and_wait()?;
    let gui = dest.join("rhen-watchw.exe");
    inst::wait_released(&[gui])?;
    platform::windows::clear_autostart()?;
    inst::remove_start_menu_shortcut(&dest);
    if let Err(e) = inst::remove_from_user_path(&dest) {
        crate::log::warn(&format!("could not remove {} from your PATH ({e})", dest.display()));
    }
    let mut leftovers = Vec::new();
    for n in ["rhen-watch.exe", "rhen-watchw.exe"] {
        let p = dest.join(n);
        if p.exists() {
            // The console copy may be the program running this very command; Windows will not delete it.
            if std::env::current_exe().ok().and_then(|me| me.canonicalize().ok()) == p.canonicalize().ok() {
                leftovers.push(p);
            } else if let Err(e) = std::fs::remove_file(&p) {
                return Err(format!("cannot remove {}: {e}", p.display()));
            }
        }
    }
    if leftovers.is_empty() {
        let _ = std::fs::remove_dir(&dest);
    } else {
        println!(
            "Delete {} yourself when this window closes (a program cannot delete itself).",
            dest.display()
        );
    }
    if args.iter().any(|a| a == "--purge") {
        wipe(true)?;
    } else {
        println!("Your data is kept in {}; add --purge to delete it.", paths::data_dir()?.display());
    }
    println!("Uninstalled.");
    Ok(())
}
