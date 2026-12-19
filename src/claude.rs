//! Claude Code limit usage, read from a JSONL file the user's statusline
//! appends to (Claude Code passes plan limits only to the statusline command).
//!
//! The file is `~/.agent-meter/claude-limits.jsonl`, or the path in
//! `AGENT_METER_CLAUDE_LIMITS`. One JSON object per line (see the README):
//!
//! ```json
//! {"ts":"2026-12-20T01:02:03.456Z","five_hour":{"used_percentage":12.5,"resets_at":null},"seven_day":{"used_percentage":40,"resets_at":null}}
//! ```
//!
//! `resets_at` may be missing, null, unix seconds or an ISO string. Either
//! window may be missing. Malformed lines are skipped and counted. The file is
//! read incrementally (the shared cursor logic in `jsonl`); a snapshot is
//! stored only when a window changes.

use std::collections::BTreeMap;
use std::fmt::Display;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::codex::{WindowObs, when};
use crate::forecast::Level;
use crate::jsonl;
use crate::status::age;
use crate::store::{FileCursor, Store};

pub const SOURCE: &str = "claude";
/// Meta key holding the newest observation (`Latest`, JSON).
pub const LATEST_KEY: &str = "claude:latest";
/// Environment variable overriding the location of the limits file.
pub const PATH_ENV: &str = "AGENT_METER_CLAUDE_LIMITS";
/// Shown by `collect` and `status` when the file does not exist.
pub const NO_DATA: &str = "Claude Code: no data yet (statusline tap not installed; see README)";
pub const FIVE_HOURS: &str = "5h";
pub const SEVEN_DAYS: &str = "7d";
/// A file never read before is read from the start, however old.
const FIRST_RUN_DAYS: i64 = 36_500;
/// An observation older than this is reported as "last seen".
const STALE_AFTER: Duration = Duration::hours(6);
const WARN_PCT: f64 = 80.0;

/// One line of the file: a timestamp and the windows it carries.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub observed_at: DateTime<Utc>,
    pub windows: Vec<WindowObs>,
}

#[derive(Deserialize)]
struct Line {
    ts: Option<String>,
    five_hour: Option<Win>,
    seven_day: Option<Win>,
}

#[derive(Deserialize)]
struct Win {
    used_percentage: Option<Value>,
    resets_at: Option<Value>,
}

/// Unix seconds (milliseconds are recognised by magnitude) to a time.
fn from_unix(n: f64) -> Option<DateTime<Utc>> {
    if !n.is_finite() {
        return None;
    }
    let secs = if n.abs() >= 1e11 { n / 1000.0 } else { n };
    DateTime::from_timestamp(secs as i64, 0)
}

/// `resets_at` as written by a statusline: number, ISO string, null or absent.
fn parse_resets(v: Option<&Value>) -> Option<DateTime<Utc>> {
    match v? {
        Value::Number(n) => from_unix(n.as_f64()?),
        Value::String(s) => s
            .parse::<DateTime<Utc>>()
            .ok()
            .or_else(|| from_unix(s.trim().parse().ok()?)),
        _ => None,
    }
}

fn window_obs(name: &str, win: Option<Win>) -> Option<WindowObs> {
    let win = win?;
    let used_pct = win.used_percentage?.as_f64().filter(|p| *p >= 0.0)?;
    Some(WindowObs {
        window: name.to_string(),
        used_pct,
        resets_at: parse_resets(win.resets_at.as_ref()),
    })
}

/// Parse one line; `None` unless it has a timestamp and a usable window.
pub fn parse_line(line: &str) -> Option<Event> {
    let parsed: Line = serde_json::from_str(line.trim()).ok()?;
    let observed_at = parsed.ts?.parse::<DateTime<Utc>>().ok()?;
    let windows: Vec<WindowObs> = [
        window_obs(FIVE_HOURS, parsed.five_hour),
        window_obs(SEVEN_DAYS, parsed.seven_day),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!windows.is_empty()).then_some(Event {
        observed_at,
        windows,
    })
}

/// `$AGENT_METER_CLAUDE_LIMITS`, else `~/.agent-meter/claude-limits.jsonl`.
pub fn limits_path() -> Option<PathBuf> {
    limits_path_from(std::env::var_os(PATH_ENV))
}

fn limits_path_from(env: Option<std::ffi::OsString>) -> Option<PathBuf> {
    match env.filter(|v| !v.is_empty()) {
        Some(p) => Some(PathBuf::from(p)),
        None => directories::BaseDirs::new().map(|d| {
            d.home_dir()
                .join(".agent-meter")
                .join("claude-limits.jsonl")
        }),
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// Lines carrying usable data.
    pub events: usize,
    /// Non-blank lines that were skipped as malformed.
    pub malformed: usize,
    pub rows_stored: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The limits file does not exist (the tap is not installed): not an error.
    NoFile,
    Collected(Summary),
}

/// The newest observation overall and per window (persisted in the meta
/// table). A window whose value did not change is not stored again, so its
/// last sighting lives here.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Latest {
    pub observed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub seen: BTreeMap<String, DateTime<Utc>>,
}

fn load_latest(store: &Store) -> Result<Latest> {
    Ok(store
        .get_meta(LATEST_KEY)?
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default())
}

fn store_events(store: &Store, events: &mut [Event]) -> Result<usize> {
    events.sort_by_key(|e| e.observed_at);
    let mut latest = load_latest(store)?;
    let mut added = 0;
    for ev in events.iter() {
        for w in &ev.windows {
            if jsonl::store_if_changed(
                store,
                SOURCE,
                &w.window,
                ev.observed_at,
                w.used_pct,
                w.resets_at,
            )? {
                added += 1;
            }
            let seen = latest
                .seen
                .entry(w.window.clone())
                .or_insert(ev.observed_at);
            *seen = (*seen).max(ev.observed_at);
        }
        latest.observed_at = latest.observed_at.max(Some(ev.observed_at));
    }
    if !events.is_empty() {
        store.set_meta(LATEST_KEY, &serde_json::to_string(&latest)?)?;
    }
    Ok(added)
}

/// Read what is new in the limits file and store it. Snapshots and the cursor
/// are written in one transaction, so an interrupted run re-reads.
pub fn collect(store: &Store, path: &Path, now: DateTime<Utc>) -> Result<Outcome> {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Outcome::NoFile),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let (size, mtime) = (meta.len() as i64, jsonl::mtime_ms(&meta));
    let key = path.to_string_lossy().into_owned();
    let mut summary = Summary::default();
    let Some(start) = jsonl::plan_read(
        store.get_cursor(&key)?,
        size,
        mtime,
        now.timestamp_millis(),
        FIRST_RUN_DAYS,
    ) else {
        return Ok(Outcome::Collected(summary));
    };
    let (mut events, offset, malformed) = jsonl::read_lines(path, start, parse_line)
        .with_context(|| format!("reading {}", path.display()))?;
    summary.events = events.len();
    summary.malformed = malformed;

    store.begin()?;
    let stored = (|| -> Result<usize> {
        let added = store_events(store, &mut events)?;
        store.set_cursor(
            &key,
            &FileCursor {
                size,
                offset,
                mtime,
            },
        )?;
        Ok(added)
    })();
    match stored {
        Ok(added) => {
            summary.rows_stored = added;
            store.commit()?;
        }
        Err(e) => {
            store.rollback();
            return Err(e).context("storing Claude Code limit snapshots");
        }
    }
    Ok(Outcome::Collected(summary))
}

// ---- status and alerts ------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct WindowState {
    pub window: String,
    pub used_pct: f64,
    pub resets_at: Option<DateTime<Utc>>,
    /// When the statusline last reported this window.
    pub seen: DateTime<Utc>,
}

/// How long a window lasts, for windows with an unknown reset time.
fn length(window: &str) -> Duration {
    match window {
        FIVE_HOURS => Duration::hours(5),
        _ => Duration::days(7),
    }
}

impl WindowState {
    /// The window has reset since it was last observed.
    fn is_reset(&self, now: DateTime<Utc>) -> bool {
        self.resets_at.is_some_and(|r| r <= now)
    }

    /// The percentage still describes the current window: before its reset
    /// time, or, when that is unknown, observed within the window's length.
    fn is_live(&self, now: DateTime<Utc>) -> bool {
        match self.resets_at {
            Some(r) => r > now,
            None => now - self.seen < length(&self.window),
        }
    }
}

/// The latest known state of the Claude Code limits.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeData {
    pub last_seen: Option<DateTime<Utc>>,
    pub windows: Vec<WindowState>,
}

fn order(window: &str) -> u8 {
    match window {
        FIVE_HOURS => 0,
        SEVEN_DAYS => 1,
        _ => 2,
    }
}

/// `None` when no snapshot has been stored.
pub fn load(store: &Store) -> Result<Option<ClaudeData>> {
    let latest = load_latest(store)?;
    let mut windows: Vec<WindowState> = Vec::new();
    for s in store.latest_snapshots(SOURCE)? {
        let Ok(observed) = s.observed_at.parse::<DateTime<Utc>>() else {
            continue;
        };
        windows.push(WindowState {
            seen: latest
                .seen
                .get(&s.window)
                .map_or(observed, |t| (*t).max(observed)),
            window: s.window,
            used_pct: s.used_pct,
            resets_at: s.resets_at.and_then(|r| r.parse().ok()),
        });
    }
    if windows.is_empty() {
        return Ok(None);
    }
    windows.sort_by_key(|w| order(&w.window));
    let last_seen = latest
        .observed_at
        .or_else(|| windows.iter().map(|w| w.seen).max());
    Ok(Some(ClaudeData { last_seen, windows }))
}

/// Warning when the live 7-day window is at 80% or more; Critical when any
/// live window is at 100%. The 5-hour window alone never gives a Warning.
pub fn level(d: &ClaudeData, now: DateTime<Utc>) -> Level {
    let mut live = d.windows.iter().filter(|w| w.is_live(now));
    if live.clone().any(|w| w.used_pct >= 100.0) {
        Level::Critical
    } else if live.any(|w| w.window == SEVEN_DAYS && w.used_pct >= WARN_PCT) {
        Level::Warning
    } else {
        Level::Ok
    }
}

/// Identifies the weekly cycle for alert deduplication: the start of the
/// current 7-day window (reset time minus 7 days), else the given day.
pub fn cycle_start(d: &ClaudeData, today: chrono::NaiveDate) -> chrono::NaiveDate {
    d.windows
        .iter()
        .find(|w| w.window == SEVEN_DAYS)
        .and_then(|w| w.resets_at)
        .map_or(today, |r| (r - Duration::days(7)).date_naive())
}

fn window_text<Tz: TimeZone>(w: &WindowState, now: DateTime<Utc>, tz: &Tz) -> String
where
    Tz::Offset: Display,
{
    match w.resets_at {
        Some(r) if w.is_reset(now) => {
            format!("{} 0% since reset at {}", w.window, when(r, now, tz))
        }
        Some(r) => format!(
            "{} {:.0}% (resets {})",
            w.window,
            w.used_pct,
            when(r, now, tz)
        ),
        None => format!("{} {:.0}%", w.window, w.used_pct),
    }
}

/// The Claude Code block of `status`, ending with a newline.
pub fn render<Tz: TimeZone>(d: &ClaudeData, now: DateTime<Utc>, tz: &Tz) -> String
where
    Tz::Offset: Display,
{
    let windows: Vec<String> = d.windows.iter().map(|w| window_text(w, now, tz)).collect();
    let mut line = format!("Claude Code: {}", windows.join(", "));
    if let Some(seen) = d.last_seen.filter(|s| now - *s > STALE_AFTER) {
        line.push_str(&format!(", last seen {}", age(now - seen)));
    }
    line.push('\n');
    match level(d, now) {
        Level::Critical => line.push_str("CRITICAL: a Claude Code limit is used up.\n"),
        Level::Warning => line.push_str(&format!(
            "WARNING: the 7-day Claude Code window is over {WARN_PCT:.0}% used.\n"
        )),
        Level::Ok => {}
    }
    line
}

fn label(window: &str) -> String {
    match window {
        FIVE_HOURS => "5-hour".to_string(),
        SEVEN_DAYS => "7-day".to_string(),
        other => other.to_string(),
    }
}

/// Toast text for a Warning or Critical level.
pub fn alert_body<Tz: TimeZone>(d: &ClaudeData, level: Level, now: DateTime<Utc>, tz: &Tz) -> String
where
    Tz::Offset: Display,
{
    let reset = |w: &WindowState| {
        w.resets_at.map_or(String::new(), |r| {
            format!(" (resets {})", r.with_timezone(tz).format("%a %H:%M"))
        })
    };
    let mut live = d.windows.iter().filter(|w| w.is_live(now));
    if level == Level::Critical {
        return match live.find(|w| w.used_pct >= 100.0) {
            Some(w) => format!(
                "{} limit reached at {:.0}%{}.",
                label(&w.window),
                w.used_pct,
                reset(w)
            ),
            None => "Claude Code limit reached.".to_string(),
        };
    }
    match live.find(|w| w.window == SEVEN_DAYS) {
        Some(w) => format!("7-day limit at {:.0}%{}.", w.used_pct, reset(w)),
        None => "7-day limit is running low.".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    const FIXTURE: &str = include_str!("../tests/fixtures/claude_limits.jsonl");

    fn t(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "agent-meter-test-claude-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn msk() -> FixedOffset {
        FixedOffset::east_opt(3 * 3600).unwrap()
    }

    #[test]
    fn parses_fixture_lines() {
        let events: Vec<Event> = FIXTURE.lines().filter_map(parse_line).collect();
        assert_eq!(events.len(), 4);
        let first = &events[0];
        assert_eq!(first.observed_at, t("2026-12-19T09:00:00.000Z"));
        assert_eq!(first.windows.len(), 2);
        assert_eq!(first.windows[0].window, "5h");
        assert_eq!(first.windows[0].used_pct, 12.5);
        // Unix seconds and an ISO string are both accepted.
        assert_eq!(
            first.windows[0].resets_at,
            DateTime::from_timestamp(1797706800, 0)
        );
        assert_eq!(first.windows[1].window, "7d");
        assert_eq!(first.windows[1].used_pct, 40.0);
        assert_eq!(first.windows[1].resets_at, Some(t("2026-12-24T07:00:00Z")));
        // null window and null resets_at.
        assert_eq!(events[2].windows.len(), 1);
        assert_eq!(events[2].windows[0].resets_at, None);
        // missing resets_at and missing five_hour.
        assert_eq!(events[3].windows.len(), 1);
        assert_eq!(events[3].windows[0].window, "7d");
    }

    #[test]
    fn resets_at_forms() {
        let parse = |s: &str| parse_resets(Some(&serde_json::from_str::<Value>(s).unwrap()));
        let expect = DateTime::from_timestamp(1797706800, 0);
        assert_eq!(parse("1797706800"), expect);
        assert_eq!(parse("1797706800000"), expect);
        assert_eq!(parse("\"1797706800\""), expect);
        assert_eq!(
            parse("\"2026-12-24T07:00:00+00:00\""),
            Some(t("2026-12-24T07:00:00Z"))
        );
        assert_eq!(parse("null"), None);
        assert_eq!(parse("\"soon\""), None);
        assert_eq!(parse("true"), None);
        assert_eq!(parse_resets(None), None);
    }

    #[test]
    fn rejects_bad_lines() {
        assert!(parse_line("not json").is_none());
        assert!(parse_line(r#"{"five_hour":{"used_percentage":1}}"#).is_none());
        assert!(parse_line(r#"{"ts":"yesterday","five_hour":{"used_percentage":1}}"#).is_none());
        assert!(parse_line(r#"{"ts":"2026-12-19T09:00:00Z"}"#).is_none());
        assert!(
            parse_line(r#"{"ts":"2026-12-19T09:00:00Z","five_hour":{"used_percentage":-1}}"#)
                .is_none()
        );
        assert!(
            parse_line(r#"{"ts":"2026-12-19T09:00:00Z","five_hour":{"used_percentage":"x"}}"#)
                .is_none()
        );
    }

    #[test]
    fn path_override() {
        assert_eq!(
            limits_path_from(Some("somewhere/limits.jsonl".into())),
            Some(PathBuf::from("somewhere/limits.jsonl"))
        );
        let default = limits_path_from(None);
        if let Some(p) = default {
            assert!(p.ends_with(Path::new(".agent-meter").join("claude-limits.jsonl")));
        }
    }

    #[test]
    fn collect_dedupes_and_is_incremental() {
        let dir = tmp("collect");
        let path = dir.join("limits.jsonl");
        std::fs::write(&path, FIXTURE).unwrap();
        let store = Store::open_in_memory().unwrap();
        let now = t("2026-12-19T12:00:00Z");

        let Outcome::Collected(s1) = collect(&store, &path, now).unwrap() else {
            panic!("file exists");
        };
        assert_eq!((s1.events, s1.malformed), (4, 3));
        // 5h: 12.5, then 30 with no reset; 7d: 40, 41; the repeat is skipped.
        assert_eq!(s1.rows_stored, 4);
        assert_eq!(store.snapshot_count(SOURCE).unwrap(), 4);

        // Unchanged file: skipped entirely.
        let Outcome::Collected(s2) = collect(&store, &path, now).unwrap() else {
            panic!("file exists");
        };
        assert_eq!(s2, Summary::default());

        // Append one new event: only it is read.
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(
            &mut f,
            b"{\"ts\":\"2026-12-19T11:45:00Z\",\"seven_day\":{\"used_percentage\":55}}\n",
        )
        .unwrap();
        drop(f);
        let Outcome::Collected(s3) = collect(&store, &path, now).unwrap() else {
            panic!("file exists");
        };
        assert_eq!((s3.events, s3.malformed, s3.rows_stored), (1, 0, 1));

        let data = load(&store).unwrap().unwrap();
        assert_eq!(data.last_seen, Some(t("2026-12-19T11:45:00Z")));
        assert_eq!(data.windows[0].window, "5h");
        assert_eq!(data.windows[0].used_pct, 30.0);
        assert_eq!(data.windows[0].seen, t("2026-12-19T10:00:00Z"));
        assert_eq!(data.windows[1].used_pct, 55.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unchanged_value_still_updates_last_seen() {
        let dir = tmp("seen");
        let path = dir.join("limits.jsonl");
        let line =
            |ts: &str| format!("{{\"ts\":\"{ts}\",\"seven_day\":{{\"used_percentage\":40}}}}\n");
        std::fs::write(&path, line("2026-12-19T09:00:00Z")).unwrap();
        let store = Store::open_in_memory().unwrap();
        let now = t("2026-12-19T12:00:00Z");
        collect(&store, &path, now).unwrap();
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut f, line("2026-12-19T11:00:00Z").as_bytes()).unwrap();
        drop(f);
        let Outcome::Collected(s) = collect(&store, &path, now).unwrap() else {
            panic!("file exists");
        };
        assert_eq!((s.events, s.rows_stored), (1, 0));
        let data = load(&store).unwrap().unwrap();
        assert_eq!(data.windows[0].seen, t("2026-12-19T11:00:00Z"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_last_line_is_left_for_next_run() {
        let dir = tmp("partial");
        let path = dir.join("limits.jsonl");
        let full = "{\"ts\":\"2026-12-19T09:00:00Z\",\"seven_day\":{\"used_percentage\":40}}\n";
        std::fs::write(&path, format!("{full}{{\"ts\":\"2026-12-19T10")).unwrap();
        let store = Store::open_in_memory().unwrap();
        let now = t("2026-12-19T12:00:00Z");
        let Outcome::Collected(s) = collect(&store, &path, now).unwrap() else {
            panic!("file exists");
        };
        assert_eq!((s.events, s.malformed), (1, 0));
        // The writer finishes the line: it is picked up next time.
        std::fs::write(
            &path,
            format!("{full}{{\"ts\":\"2026-12-19T10:00:00Z\",\"seven_day\":{{\"used_percentage\":42}}}}\n"),
        )
        .unwrap();
        let Outcome::Collected(s) = collect(&store, &path, now).unwrap() else {
            panic!("file exists");
        };
        assert_eq!((s.events, s.rows_stored), (1, 1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_is_not_an_error() {
        let path = tmp("missing").join("nope.jsonl");
        let store = Store::open_in_memory().unwrap();
        let out = collect(&store, &path, t("2026-12-19T12:00:00Z")).unwrap();
        assert_eq!(out, Outcome::NoFile);
        assert!(load(&store).unwrap().is_none());
    }

    fn win(name: &str, pct: f64, resets: Option<&str>, seen: &str) -> WindowState {
        WindowState {
            window: name.into(),
            used_pct: pct,
            resets_at: resets.map(t),
            seen: t(seen),
        }
    }

    fn data(five: f64, seven: f64) -> ClaudeData {
        ClaudeData {
            last_seen: Some(t("2026-12-19T17:40:00Z")),
            windows: vec![
                win(
                    "5h",
                    five,
                    Some("2026-12-19T19:41:00Z"),
                    "2026-12-19T17:40:00Z",
                ),
                win(
                    "7d",
                    seven,
                    Some("2026-12-24T07:00:00Z"),
                    "2026-12-19T17:40:00Z",
                ),
            ],
        }
    }

    const NOW: &str = "2026-12-19T18:00:00Z";

    #[test]
    fn levels() {
        let now = t(NOW);
        assert_eq!(level(&data(12.0, 40.0), now), Level::Ok);
        // The 5h window alone never warns.
        assert_eq!(level(&data(95.0, 40.0), now), Level::Ok);
        assert_eq!(level(&data(12.0, 80.0), now), Level::Warning);
        assert_eq!(level(&data(100.0, 40.0), now), Level::Critical);
        assert_eq!(level(&data(12.0, 100.0), now), Level::Critical);
    }

    #[test]
    fn reset_windows_do_not_alert() {
        // Both windows reset: old percentages are history.
        assert_eq!(
            level(&data(100.0, 90.0), t("2026-12-25T00:00:00Z")),
            Level::Ok
        );
        // Only the 5h window reset: the weekly warning stays.
        assert_eq!(
            level(&data(100.0, 85.0), t("2026-12-19T20:00:00Z")),
            Level::Warning
        );
    }

    #[test]
    fn unknown_reset_counts_only_within_the_window_length() {
        let d = ClaudeData {
            last_seen: Some(t("2026-12-19T10:00:00Z")),
            windows: vec![
                win("5h", 100.0, None, "2026-12-19T10:00:00Z"),
                win("7d", 85.0, None, "2026-12-19T10:00:00Z"),
            ],
        };
        // 4 h later both are live; 6 h later the 5h window is not; 8 days later nothing is.
        assert_eq!(level(&d, t("2026-12-19T14:00:00Z")), Level::Critical);
        assert_eq!(level(&d, t("2026-12-19T16:00:00Z")), Level::Warning);
        assert_eq!(level(&d, t("2026-12-27T10:00:00Z")), Level::Ok);
    }

    #[test]
    fn renders_status_line() {
        let text = render(&data(12.5, 40.0), t(NOW), &msk());
        assert_eq!(
            text,
            "Claude Code: 5h 12% (resets 22:41), 7d 40% (resets 2026-12-24 10:00)\n"
        );
    }

    #[test]
    fn renders_unknown_reset_as_a_bare_percentage() {
        let d = ClaudeData {
            last_seen: Some(t("2026-12-19T17:40:00Z")),
            windows: vec![win("5h", 12.4, None, "2026-12-19T17:40:00Z")],
        };
        assert_eq!(render(&d, t(NOW), &msk()), "Claude Code: 5h 12%\n");
    }

    #[test]
    fn renders_reset_and_last_seen() {
        let now = t("2026-12-22T09:00:00Z");
        let text = render(&data(12.0, 40.0), now, &msk());
        assert!(
            text.contains("5h 0% since reset at 2026-12-19 22:41"),
            "{text}"
        );
        assert!(text.contains("7d 40% (resets 2026-12-24 10:00)"), "{text}");
        assert!(text.contains("last seen 2 days ago"), "{text}");
        let recent = render(&data(12.0, 40.0), t("2026-12-19T19:00:00Z"), &msk());
        assert!(!recent.contains("last seen"), "{recent}");
    }

    #[test]
    fn render_flags_levels() {
        let warn = render(&data(12.0, 84.0), t(NOW), &msk());
        assert!(warn.contains("WARNING"), "{warn}");
        let crit = render(&data(100.0, 10.0), t(NOW), &msk());
        assert!(crit.contains("CRITICAL"), "{crit}");
    }

    #[test]
    fn alert_texts() {
        let now = t(NOW);
        assert_eq!(
            alert_body(&data(12.0, 84.0), Level::Warning, now, &msk()),
            "7-day limit at 84% (resets Thu 10:00)."
        );
        assert_eq!(
            alert_body(&data(100.0, 10.0), Level::Critical, now, &msk()),
            "5-hour limit reached at 100% (resets Sat 22:41)."
        );
    }

    #[test]
    fn cycle_start_follows_the_weekly_reset() {
        let today = "2026-12-19".parse().unwrap();
        assert_eq!(
            cycle_start(&data(1.0, 1.0), today),
            "2026-12-17".parse().unwrap()
        );
        let unknown = ClaudeData {
            last_seen: None,
            windows: vec![win("7d", 1.0, None, "2026-12-19T10:00:00Z")],
        };
        assert_eq!(cycle_start(&unknown, today), today);
    }
}
