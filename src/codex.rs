//! Codex limit usage, read from the local session logs
//! (`~/.codex/sessions/YYYY/MM/DD/*.jsonl`, or `$CODEX_HOME/sessions`).
//!
//! The logs are append-only JSON lines. `token_count` events may carry the
//! account's `rate_limits`; every change of a window is stored as a snapshot.
//! Files are read incrementally (a cursor per file), and only complete lines.
//! Nothing here ever writes to the Codex folder or touches `auth.json`.

use std::fmt::Display;
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, SecondsFormat, TimeZone, Utc};
use serde::{Deserialize, Serialize};

use crate::forecast::Level;
use crate::status::age;
use crate::store::{FileCursor, Snapshot, Store};

pub const SOURCE: &str = "codex";
/// Meta key holding the newest observation (`Latest`, JSON).
pub const LATEST_KEY: &str = "codex:latest";
/// Only files touched within this many days are scanned on the first run.
const FIRST_RUN_DAYS: i64 = 35;
/// An observation older than this is reported as "last seen".
const STALE_AFTER: Duration = Duration::hours(6);
const WARN_PCT: f64 = 80.0;
pub const WEEKLY: &str = "weekly";

/// One rate-limit window as seen in a single event.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowObs {
    pub window: String,
    pub used_pct: f64,
    pub resets_at: Option<DateTime<Utc>>,
}

/// What one `token_count` line says about the limits.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub observed_at: DateTime<Utc>,
    pub plan: Option<String>,
    pub reached: Option<String>,
    pub windows: Vec<WindowObs>,
}

#[derive(Deserialize)]
struct Line {
    timestamp: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    payload: Option<Payload>,
}

#[derive(Deserialize)]
struct Payload {
    #[serde(rename = "type")]
    kind: Option<String>,
    rate_limits: Option<RateLimits>,
}

#[derive(Deserialize)]
struct RateLimits {
    limit_id: Option<String>,
    primary: Option<Win>,
    secondary: Option<Win>,
    plan_type: Option<String>,
    rate_limit_reached_type: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Win {
    used_percent: Option<f64>,
    window_minutes: Option<i64>,
    resets_at: Option<i64>,
}

/// "5h" for 300 minutes, "weekly" for 10080, otherwise "{N}m".
pub fn window_name(minutes: i64) -> String {
    match minutes {
        300 => "5h".to_string(),
        10080 => WEEKLY.to_string(),
        n => format!("{n}m"),
    }
}

/// Parse one log line; `None` unless it carries usable rate-limit data.
pub fn parse_line(line: &str) -> Option<Event> {
    // Cheap pre-filter: most lines of a session log are not token counts.
    if !line.contains("\"rate_limits\"") || !line.contains("token_count") {
        return None;
    }
    let parsed: Line = serde_json::from_str(line).ok()?;
    if parsed.kind.as_deref() != Some("event_msg") {
        return None;
    }
    let payload = parsed.payload?;
    if payload.kind.as_deref() != Some("token_count") {
        return None;
    }
    let limits = payload.rate_limits?;
    // Other limit families (not the main Codex one) would make values flap.
    if limits.limit_id.as_deref().is_some_and(|id| id != SOURCE) {
        return None;
    }
    let observed_at = parsed.timestamp?.parse::<DateTime<Utc>>().ok()?;
    let windows: Vec<WindowObs> = [limits.primary, limits.secondary]
        .into_iter()
        .flatten()
        .filter_map(|w| {
            Some(WindowObs {
                window: window_name(w.window_minutes?),
                used_pct: w.used_percent?,
                resets_at: w.resets_at.and_then(|s| DateTime::from_timestamp(s, 0)),
            })
        })
        .collect();
    let reached = match limits.rate_limit_reached_type {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => Some(s),
        Some(other) => Some(other.to_string()),
    };
    if windows.is_empty() && reached.is_none() {
        return None;
    }
    Some(Event {
        observed_at,
        plan: limits.plan_type,
        reached,
        windows,
    })
}

/// Where to start reading a file: `None` to skip it, else a byte offset.
pub fn plan_read(prev: Option<FileCursor>, size: i64, mtime_ms: i64, now_ms: i64) -> Option<i64> {
    match prev {
        None => {
            let age_ms = now_ms.saturating_sub(mtime_ms);
            (age_ms <= Duration::days(FIRST_RUN_DAYS).num_milliseconds()).then_some(0)
        }
        Some(c) if c.size == size && c.mtime == mtime_ms => None,
        // The file shrank: it was rewritten, read it again from the start.
        Some(c) if size < c.size || size < c.offset => Some(0),
        Some(c) => Some(c.offset),
    }
}

/// Events from the complete lines after `start`, and the offset after the
/// last complete line (a half-written last line is left for the next run).
fn read_events(path: &Path, start: i64) -> Result<(Vec<Event>, i64)> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(start as u64))?;
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let mut buf = Vec::new();
    let mut offset = start;
    let mut events = Vec::new();
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 || buf.last() != Some(&b'\n') {
            break;
        }
        offset += n as i64;
        if let Some(ev) = parse_line(&String::from_utf8_lossy(&buf)) {
            events.push(ev);
        }
    }
    Ok((events, offset))
}

/// All `*.jsonl` files below `dir`, sorted by path (which is date order).
fn list_logs(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            list_logs(&path, out);
        } else if path.extension().is_some_and(|e| e == "jsonl") {
            out.push(path);
        }
    }
}

/// `$CODEX_HOME/sessions`, else `~/.codex/sessions`.
pub fn sessions_dir() -> Option<PathBuf> {
    let home = std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| directories::BaseDirs::new().map(|d| d.home_dir().join(".codex")))?;
    Some(home.join("sessions"))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub files_total: usize,
    pub files_read: usize,
    pub files_failed: usize,
    pub events: usize,
    pub rows_stored: usize,
}

/// The newest observation overall (persisted in the meta table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Latest {
    pub observed_at: DateTime<Utc>,
    pub plan: Option<String>,
    pub reached: Option<String>,
}

fn ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn mtime_ms(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64)
}

/// Store the events: a snapshot only when a window's value or reset time
/// differs from the stored snapshot just before it. Returns rows added.
fn store_events(store: &Store, events: &mut [Event]) -> Result<usize> {
    events.sort_by_key(|e| e.observed_at);
    let mut added = 0;
    for ev in events.iter() {
        let observed_at = ts(ev.observed_at);
        for w in &ev.windows {
            let resets_at = w.resets_at.map(ts);
            let prev = store.snapshot_before(SOURCE, &w.window, &observed_at)?;
            let same = prev.is_some_and(|p| p.used_pct == w.used_pct && p.resets_at == resets_at);
            if !same
                && store.insert_snapshot(
                    SOURCE,
                    &Snapshot {
                        window: w.window.clone(),
                        observed_at: observed_at.clone(),
                        used_pct: w.used_pct,
                        resets_at,
                    },
                )?
            {
                added += 1;
            }
        }
    }
    if let Some(last) = events.last() {
        let newer = match store.get_meta(LATEST_KEY)? {
            Some(s) => serde_json::from_str::<Latest>(&s)
                .map_or(true, |old| last.observed_at >= old.observed_at),
            None => true,
        };
        if newer {
            let latest = Latest {
                observed_at: last.observed_at,
                plan: last.plan.clone(),
                reached: last.reached.clone(),
            };
            store.set_meta(LATEST_KEY, &serde_json::to_string(&latest)?)?;
        }
    }
    Ok(added)
}

/// Read what is new under `sessions` and store it. All writes (snapshots and
/// cursors) happen in one transaction after reading, so an interrupted run
/// re-reads instead of losing data.
pub fn collect(store: &Store, sessions: &Path, now: DateTime<Utc>) -> Result<Summary> {
    let mut summary = Summary::default();
    let mut files = Vec::new();
    list_logs(sessions, &mut files);
    files.sort();
    summary.files_total = files.len();
    let now_ms = now.timestamp_millis();

    let mut events = Vec::new();
    let mut cursors: Vec<(String, FileCursor)> = Vec::new();
    for path in &files {
        let Ok(meta) = std::fs::metadata(path) else {
            summary.files_failed += 1;
            continue;
        };
        let (size, mtime) = (meta.len() as i64, mtime_ms(&meta));
        let key = path.to_string_lossy().into_owned();
        let Some(start) = plan_read(store.get_cursor(&key)?, size, mtime, now_ms) else {
            continue;
        };
        match read_events(path, start) {
            Ok((mut found, offset)) => {
                summary.files_read += 1;
                summary.events += found.len();
                events.append(&mut found);
                cursors.push((
                    key,
                    FileCursor {
                        size,
                        offset,
                        mtime,
                    },
                ));
            }
            Err(_) => summary.files_failed += 1,
        }
    }

    store.begin()?;
    let stored = (|| -> Result<usize> {
        let added = store_events(store, &mut events)?;
        for (key, cursor) in &cursors {
            store.set_cursor(key, cursor)?;
        }
        Ok(added)
    })();
    match stored {
        Ok(added) => {
            summary.rows_stored = added;
            store.commit()?;
        }
        Err(e) => {
            store.rollback();
            return Err(e).context("storing Codex limit snapshots");
        }
    }
    Ok(summary)
}

// ---- status and alerts ------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct WindowState {
    pub window: String,
    pub used_pct: f64,
    pub resets_at: Option<DateTime<Utc>>,
}

impl WindowState {
    /// The window has reset since it was last observed.
    fn is_reset(&self, now: DateTime<Utc>) -> bool {
        self.resets_at.is_some_and(|r| r <= now)
    }
}

/// The latest known state of the Codex limits.
#[derive(Debug, Clone, PartialEq)]
pub struct CodexData {
    pub plan: Option<String>,
    pub reached: Option<String>,
    pub last_seen: Option<DateTime<Utc>>,
    pub windows: Vec<WindowState>,
}

/// `None` when no snapshot has been stored.
pub fn load(store: &Store) -> Result<Option<CodexData>> {
    let mut windows: Vec<WindowState> = store
        .latest_snapshots(SOURCE)?
        .into_iter()
        .map(|s| WindowState {
            window: s.window,
            used_pct: s.used_pct,
            resets_at: s.resets_at.and_then(|r| r.parse().ok()),
        })
        .collect();
    if windows.is_empty() {
        return Ok(None);
    }
    windows.sort_by_key(|w| order(&w.window));
    let latest = store
        .get_meta(LATEST_KEY)?
        .and_then(|s| serde_json::from_str::<Latest>(&s).ok());
    Ok(Some(CodexData {
        plan: latest.as_ref().and_then(|l| l.plan.clone()),
        reached: latest.as_ref().and_then(|l| l.reached.clone()),
        last_seen: latest.map(|l| l.observed_at),
        windows,
    }))
}

fn order(window: &str) -> (u8, String) {
    let rank = match window {
        "5h" => 0,
        WEEKLY => 1,
        _ => 2,
    };
    (rank, window.to_string())
}

/// Warning when the weekly window is at 80% or more and not yet reset;
/// Critical when any live window is at 100% or the latest event says the
/// limit was reached. The 5-hour window alone never gives a Warning.
pub fn level(d: &CodexData, now: DateTime<Utc>) -> Level {
    let live: Vec<&WindowState> = d.windows.iter().filter(|w| !w.is_reset(now)).collect();
    // A "reached" flag is only current until any window resets: after a 5h
    // reset the user can work again even though the weekly window is live.
    let reached =
        d.reached.is_some() && (d.windows.is_empty() || !d.windows.iter().any(|w| w.is_reset(now)));
    if reached || live.iter().any(|w| w.used_pct >= 100.0) {
        Level::Critical
    } else if live
        .iter()
        .any(|w| w.window == WEEKLY && w.used_pct >= WARN_PCT)
    {
        Level::Warning
    } else {
        Level::Ok
    }
}

/// Identifies the weekly cycle for alert deduplication: the start of the
/// current weekly window (reset time minus 7 days), else the given day.
pub fn cycle_start(d: &CodexData, today: chrono::NaiveDate) -> chrono::NaiveDate {
    d.windows
        .iter()
        .find(|w| w.window == WEEKLY)
        .and_then(|w| w.resets_at)
        .map_or(today, |r| (r - Duration::days(7)).date_naive())
}

pub fn when<Tz: TimeZone>(t: DateTime<Utc>, now: DateTime<Utc>, tz: &Tz) -> String
where
    Tz::Offset: Display,
{
    let (local, today) = (t.with_timezone(tz), now.with_timezone(tz));
    if local.date_naive() == today.date_naive() {
        local.format("%H:%M").to_string()
    } else {
        local.format("%Y-%m-%d %H:%M").to_string()
    }
}

fn window_text<Tz: TimeZone>(w: &WindowState, now: DateTime<Utc>, tz: &Tz) -> String
where
    Tz::Offset: Display,
{
    match w.resets_at {
        Some(r) if r <= now => format!(
            "{} 0% since reset at {}, no session since",
            w.window,
            when(r, now, tz)
        ),
        Some(r) => format!(
            "{} {:.0}% (resets {})",
            w.window,
            w.used_pct,
            when(r, now, tz)
        ),
        None => format!("{} {:.0}%", w.window, w.used_pct),
    }
}

/// The Codex block of `status`, ending with a newline.
pub fn render<Tz: TimeZone>(d: &CodexData, now: DateTime<Utc>, tz: &Tz) -> String
where
    Tz::Offset: Display,
{
    let head = match &d.plan {
        Some(p) => format!("Codex (plan: {p}): "),
        None => "Codex: ".to_string(),
    };
    let windows: Vec<String> = d.windows.iter().map(|w| window_text(w, now, tz)).collect();
    let mut line = format!("{head}{}", windows.join(", "));
    if let Some(seen) = d.last_seen.filter(|s| now - *s > STALE_AFTER) {
        line.push_str(&format!(", last seen {}", age(now - seen)));
    }
    line.push('\n');
    match level(d, now) {
        Level::Critical => line.push_str("CRITICAL: a Codex limit is used up.\n"),
        Level::Warning => line.push_str(&format!(
            "WARNING: the weekly Codex window is over {WARN_PCT:.0}% used.\n"
        )),
        Level::Ok => {}
    }
    line
}

fn label(window: &str) -> String {
    match window {
        "5h" => "5-hour".to_string(),
        WEEKLY => "Weekly".to_string(),
        other => other.to_string(),
    }
}

/// Toast text for a Warning or Critical level.
pub fn alert_body<Tz: TimeZone>(d: &CodexData, level: Level, now: DateTime<Utc>, tz: &Tz) -> String
where
    Tz::Offset: Display,
{
    let reset = |w: &WindowState| {
        w.resets_at.map_or(String::new(), |r| {
            format!(" (resets {})", r.with_timezone(tz).format("%a %H:%M"))
        })
    };
    let live = d.windows.iter().filter(|w| !w.is_reset(now));
    if level == Level::Critical {
        if let Some(w) = live.clone().find(|w| w.used_pct >= 100.0) {
            return format!(
                "{} limit reached at {:.0}%{}.",
                label(&w.window),
                w.used_pct,
                reset(w)
            );
        }
        return format!(
            "Codex rate limit reached ({}).",
            d.reached.as_deref().unwrap_or("unknown")
        );
    }
    match live.into_iter().find(|w| w.window == WEEKLY) {
        Some(w) => format!("Weekly limit at {:.0}%{}.", w.used_pct, reset(w)),
        None => "Weekly limit is running low.".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    const FIXTURE: &str = include_str!("../tests/fixtures/codex_session.jsonl");

    fn t(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn tmp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("agent-meter-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn msk() -> FixedOffset {
        FixedOffset::east_opt(3 * 3600).unwrap()
    }

    #[test]
    fn window_names() {
        assert_eq!(window_name(300), "5h");
        assert_eq!(window_name(10080), "weekly");
        assert_eq!(window_name(60), "60m");
    }

    #[test]
    fn parses_fixture_lines() {
        let events: Vec<Event> = FIXTURE.lines().filter_map(parse_line).collect();
        // null rate_limits, other limit_id, wrong event type and garbage are skipped.
        assert_eq!(events.len(), 4);
        let first = &events[0];
        assert_eq!(first.observed_at, t("2026-12-10T09:02:00.500Z"));
        assert_eq!(first.plan.as_deref(), Some("plus"));
        assert_eq!(first.reached, None);
        assert_eq!(first.windows.len(), 2);
        assert_eq!(first.windows[0].window, "5h");
        assert_eq!(first.windows[0].used_pct, 2.0);
        assert_eq!(
            first.windows[0].resets_at,
            DateTime::from_timestamp(1797717679, 0)
        );
        assert_eq!(first.windows[1].window, "weekly");
        // primary null: only the weekly window.
        assert_eq!(events[3].windows.len(), 1);
    }

    #[test]
    fn reached_type_is_captured() {
        let line = r#"{"timestamp":"2026-12-10T10:00:00Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"limit_id":"codex","primary":{"used_percent":100.0,"window_minutes":300,"resets_at":1797717679},"rate_limit_reached_type":"primary"}}}"#;
        let ev = parse_line(line).unwrap();
        assert_eq!(ev.reached.as_deref(), Some("primary"));
        let only_reached = r#"{"timestamp":"2026-12-10T10:00:00Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"primary":null,"rate_limit_reached_type":"weekly"}}}"#;
        assert!(parse_line(only_reached).is_some());
        let nothing = r#"{"timestamp":"2026-12-10T10:00:00Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"primary":null,"secondary":null}}}"#;
        assert!(parse_line(nothing).is_none());
    }

    #[test]
    fn cursor_planning() {
        let day = Duration::days(1).num_milliseconds();
        let now = 100 * day;
        let c = FileCursor {
            size: 100,
            offset: 90,
            mtime: 50 * day,
        };
        // New file: read from 0 if recent, skip if older than 35 days.
        assert_eq!(plan_read(None, 10, now - 2 * day, now), Some(0));
        assert_eq!(plan_read(None, 10, now - 36 * day, now), None);
        // Unchanged: skip.
        assert_eq!(plan_read(Some(c), 100, 50 * day, now), None);
        // Grew: continue at the stored offset (not the old size).
        assert_eq!(plan_read(Some(c), 150, 51 * day, now), Some(90));
        // Shrank: start over.
        assert_eq!(plan_read(Some(c), 60, 51 * day, now), Some(0));
        // A known file is read even when old.
        assert_eq!(plan_read(Some(c), 150, 51 * day, now), Some(90));
    }

    #[test]
    fn partial_last_line_is_left_for_next_run() {
        let dir = tmp("partial");
        let path = dir.join("a.jsonl");
        let lines: Vec<&str> = FIXTURE.lines().collect();
        // Complete up to and including the 4th line, then half of the 5th.
        let mut text = lines[..4].join("\n");
        text.push('\n');
        let complete = text.len() as i64;
        text.push_str(&lines[4][..20]);
        std::fs::write(&path, &text).unwrap();
        let (events, offset) = read_events(&path, 0).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(offset, complete);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn write_session(dir: &Path) -> PathBuf {
        let day = dir.join("2026").join("12").join("10");
        std::fs::create_dir_all(&day).unwrap();
        let path = day.join("rollout-test.jsonl");
        std::fs::write(&path, FIXTURE).unwrap();
        path
    }

    #[test]
    fn collect_dedupes_and_is_incremental() {
        let dir = tmp("collect");
        let path = write_session(&dir);
        let store = Store::open_in_memory().unwrap();
        let now = t("2026-12-10T12:00:00Z");

        let s1 = collect(&store, &dir, now).unwrap();
        assert_eq!((s1.files_total, s1.files_read, s1.events), (1, 1, 4));
        // 5h: 2%, 3%; weekly: 52% (09:02), 53% (09:05) -> 4 rows, repeats skipped.
        assert_eq!(s1.rows_stored, 4);
        assert_eq!(store.snapshot_count(SOURCE).unwrap(), 4);

        // Nothing changed: the file is skipped entirely.
        let s2 = collect(&store, &dir, now).unwrap();
        assert_eq!((s2.files_read, s2.events, s2.rows_stored), (0, 0, 0));

        // Append a new event: only it is read, and a changed value is stored.
        let extra = r#"{"timestamp":"2026-12-10T09:30:00.000Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"limit_id":"codex","primary":{"used_percent":9.0,"window_minutes":300,"resets_at":1797717679},"secondary":{"used_percent":53.0,"window_minutes":10080,"resets_at":1798008519},"plan_type":"plus"}}}"#;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut f, format!("{extra}\n").as_bytes()).unwrap();
        drop(f);
        let s3 = collect(&store, &dir, now).unwrap();
        assert_eq!((s3.files_read, s3.events, s3.rows_stored), (1, 1, 1));

        let data = load(&store).unwrap().unwrap();
        assert_eq!(data.plan.as_deref(), Some("plus"));
        assert_eq!(data.last_seen, Some(t("2026-12-10T09:30:00Z")));
        assert_eq!(data.windows[0].window, "5h");
        assert_eq!(data.windows[0].used_pct, 9.0);
        assert_eq!(data.windows[1].used_pct, 53.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shrunk_file_is_reread_without_duplicates() {
        let dir = tmp("shrink");
        let path = write_session(&dir);
        let store = Store::open_in_memory().unwrap();
        let now = t("2026-12-10T12:00:00Z");
        collect(&store, &dir, now).unwrap();
        // Rewrite with only the first token_count line (smaller file).
        let first = FIXTURE.lines().nth(3).unwrap();
        std::fs::write(&path, format!("{first}\n")).unwrap();
        let s = collect(&store, &dir, now).unwrap();
        assert_eq!((s.files_read, s.events, s.rows_stored), (1, 1, 0));
        assert_eq!(store.snapshot_count(SOURCE).unwrap(), 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_files_are_skipped_on_first_run() {
        let dir = tmp("old");
        write_session(&dir);
        let store = Store::open_in_memory().unwrap();
        let s = collect(&store, &dir, t("2027-03-01T00:00:00Z")).unwrap();
        assert_eq!((s.files_total, s.files_read), (1, 0));
        assert!(load(&store).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_sessions_dir_is_not_an_error() {
        let dir = tmp("missing").join("nope");
        let store = Store::open_in_memory().unwrap();
        let s = collect(&store, &dir, t("2026-12-10T12:00:00Z")).unwrap();
        assert_eq!(s, Summary::default());
    }

    fn data(five: f64, weekly: f64, reached: Option<&str>) -> CodexData {
        CodexData {
            plan: Some("plus".into()),
            reached: reached.map(String::from),
            last_seen: Some(t("2026-12-19T17:40:00Z")),
            windows: vec![
                WindowState {
                    window: "5h".into(),
                    used_pct: five,
                    resets_at: Some(t("2026-12-19T19:41:00Z")),
                },
                WindowState {
                    window: "weekly".into(),
                    used_pct: weekly,
                    resets_at: Some(t("2026-12-24T12:08:00Z")),
                },
            ],
        }
    }

    const NOW: &str = "2026-12-19T18:00:00Z";

    #[test]
    fn levels() {
        let now = t(NOW);
        assert_eq!(level(&data(2.0, 52.0, None), now), Level::Ok);
        // The 5h window alone never warns.
        assert_eq!(level(&data(95.0, 52.0, None), now), Level::Ok);
        assert_eq!(level(&data(2.0, 80.0, None), now), Level::Warning);
        assert_eq!(level(&data(100.0, 52.0, None), now), Level::Critical);
        assert_eq!(level(&data(2.0, 100.0, None), now), Level::Critical);
        assert_eq!(
            level(&data(2.0, 10.0, Some("primary")), now),
            Level::Critical
        );
    }

    #[test]
    fn reset_windows_do_not_alert() {
        // Both windows reset an hour ago: old percentages are history.
        let later = t("2026-12-25T00:00:00Z");
        assert_eq!(level(&data(100.0, 90.0, Some("primary")), later), Level::Ok);
        // Only the 5h window reset: the weekly warning stays.
        let mid = t("2026-12-19T20:00:00Z");
        assert_eq!(level(&data(100.0, 85.0, None), mid), Level::Warning);
        // The 5h limit was hit, then the 5h window reset: no sticky Critical.
        assert_eq!(
            level(&data(100.0, 85.0, Some("primary")), mid),
            Level::Warning
        );
    }

    #[test]
    fn renders_status_line() {
        let text = render(&data(2.0, 52.0, None), t(NOW), &msk());
        assert_eq!(
            text,
            "Codex (plan: plus): 5h 2% (resets 22:41), weekly 52% (resets 2026-12-24 15:08)\n"
        );
    }

    #[test]
    fn renders_reset_and_last_seen() {
        // 3 days later the 5h window has reset, the observation is old.
        let now = t("2026-12-22T09:00:00Z");
        let text = render(&data(2.0, 52.0, None), now, &msk());
        assert!(
            text.contains("5h 0% since reset at 2026-12-19 22:41, no session since"),
            "{text}"
        );
        assert!(
            text.contains("weekly 52% (resets 2026-12-24 15:08)"),
            "{text}"
        );
        assert!(text.contains("last seen 2 days ago"), "{text}");
        let recent = render(&data(2.0, 52.0, None), t("2026-12-19T19:00:00Z"), &msk());
        assert!(!recent.contains("last seen"), "{recent}");
    }

    #[test]
    fn render_flags_levels() {
        let warn = render(&data(2.0, 84.0, None), t(NOW), &msk());
        assert!(warn.contains("WARNING"), "{warn}");
        let crit = render(&data(100.0, 10.0, None), t(NOW), &msk());
        assert!(crit.contains("CRITICAL"), "{crit}");
    }

    #[test]
    fn alert_texts() {
        let now = t(NOW);
        assert_eq!(
            alert_body(&data(2.0, 84.0, None), Level::Warning, now, &msk()),
            "Weekly limit at 84% (resets Thu 15:08)."
        );
        assert_eq!(
            alert_body(&data(100.0, 10.0, None), Level::Critical, now, &msk()),
            "5-hour limit reached at 100% (resets Sat 22:41)."
        );
        assert_eq!(
            alert_body(
                &data(2.0, 10.0, Some("primary")),
                Level::Critical,
                now,
                &msk()
            ),
            "Codex rate limit reached (primary)."
        );
    }

    #[test]
    fn cycle_start_follows_the_weekly_reset() {
        let d = data(2.0, 52.0, None);
        let today = "2026-12-19".parse().unwrap();
        assert_eq!(cycle_start(&d, today), "2026-12-17".parse().unwrap());
    }
}
