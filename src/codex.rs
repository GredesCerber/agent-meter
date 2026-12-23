//! Codex limit usage. The main source is the official app-server
//! (`codex_rpc`); this module stores what it reports and, when the app-server
//! cannot be read, falls back to the local session logs
//! (`~/.codex/sessions/YYYY/MM/DD/*.jsonl`, or `$CODEX_HOME/sessions`).
//!
//! The logs are append-only JSON lines. `token_count` events may carry the
//! account's `rate_limits`; every change of a window is stored as a snapshot.
//! Files are read incrementally (a cursor per file), and only complete lines.
//! agent-meter never writes to the Codex folder itself and never reads
//! `auth.json`; the app-server it starts may refresh Codex's own sign-in.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::alert::Cycle;
use crate::codex_rpc::{Credits, Limits};
use crate::forecast::Level;
use crate::jsonl;
use crate::status::age;
use crate::store::{FileCursor, Snapshot, Store};
use crate::time;

pub const SOURCE: &str = "codex";
/// Meta key holding the newest observation (`Latest`, JSON).
pub const LATEST_KEY: &str = "codex:latest";
/// Meta key: where the newest data came from, `app-server` or `logs`.
pub const SOURCE_KEY: &str = "codex:source";
/// Meta key: the free reset credits (`Credits`, JSON) from the last app-server read.
pub const CREDITS_KEY: &str = "codex:credits";
/// A free reset that expires within this long is announced.
const CREDIT_WARN: SignedDuration = SignedDuration::from_hours(48);
/// Only files touched within this many days are scanned on the first run.
const FIRST_RUN_DAYS: i64 = 35;
/// An observation older than this is reported as "last seen".
const STALE_AFTER: SignedDuration = SignedDuration::from_hours(6);
const WEEK: SignedDuration = SignedDuration::from_hours(168);
const WARN_PCT: f64 = 80.0;
pub const WEEKLY: &str = "weekly";
const FIVE_HOURS: &str = "5h";

/// One rate-limit window as seen in a single event.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowObs {
    pub window: String,
    pub used_pct: f64,
    pub resets_at: Option<Timestamp>,
}

/// What one `token_count` line says about the limits.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub observed_at: Timestamp,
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
    let observed_at = time::parse_stored(&parsed.timestamp?)?;
    let windows: Vec<WindowObs> = [limits.primary, limits.secondary]
        .into_iter()
        .flatten()
        .filter_map(|w| {
            Some(WindowObs {
                window: window_name(w.window_minutes?),
                used_pct: w.used_percent?,
                resets_at: w.resets_at.and_then(|s| Timestamp::from_second(s).ok()),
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
    jsonl::plan_read(prev, size, mtime_ms, now_ms, FIRST_RUN_DAYS)
}

/// Events from the complete lines after `start`, and the offset after the
/// last complete line (a half-written last line is left for the next run).
fn read_events(path: &Path, start: i64) -> Result<(Vec<Event>, i64)> {
    let (events, offset, _) = jsonl::read_lines(path, start, parse_line)?;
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
    #[serde(with = "time::stored")]
    pub observed_at: Timestamp,
    pub plan: Option<String>,
    pub reached: Option<String>,
}

/// Store one observation of a window unless nothing changed. Returns whether a
/// row was added. An idle 5-hour window (0% used) has no real reset time: Codex
/// reports "now + 5 h" each time. That is no change, but the stored row follows
/// it: with the old reset time `status` would soon call the window reset, and
/// with the old observation time an older log entry could pass for the newest.
fn store_window(store: &Store, w: &WindowObs, observed_at: Timestamp) -> Result<bool> {
    if w.window == FIVE_HOURS
        && w.used_pct == 0.0
        && let Some(resets_at) = w.resets_at
        && let Some(prev) = store.snapshot_before(SOURCE, &w.window, &time::millis(observed_at))?
        && prev.used_pct == 0.0
        && let Some(stored) = prev.resets_at.as_deref().and_then(time::parse_stored)
    {
        let moved = Snapshot {
            observed_at: time::millis(observed_at),
            resets_at: Some(time::millis(resets_at.max(stored))),
            ..prev.clone()
        };
        store.move_snapshot(SOURCE, &prev.observed_at, &moved)?;
        return Ok(false);
    }
    jsonl::store_if_changed(
        store,
        SOURCE,
        &w.window,
        observed_at,
        w.used_pct,
        w.resets_at,
    )
}

/// Store the events: a snapshot only when a window's value or reset time
/// differs from the stored snapshot just before it. Returns rows added.
fn store_events(store: &Store, events: &mut [Event]) -> Result<usize> {
    events.sort_by_key(|e| e.observed_at);
    let mut added = 0;
    for ev in events.iter() {
        for w in &ev.windows {
            if store_window(store, w, ev.observed_at)? {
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
pub fn collect(store: &Store, sessions: &Path, now: Timestamp) -> Result<Summary> {
    let mut summary = Summary::default();
    let mut files = Vec::new();
    list_logs(sessions, &mut files);
    files.sort();
    summary.files_total = files.len();
    let now_ms = now.as_millisecond();

    let mut events = Vec::new();
    let mut cursors: Vec<(String, FileCursor)> = Vec::new();
    for path in &files {
        let Ok(meta) = std::fs::metadata(path) else {
            summary.files_failed += 1;
            continue;
        };
        let (size, mtime) = (meta.len() as i64, jsonl::mtime_ms(&meta));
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

/// Store what the app-server reported: a snapshot per changed window, the
/// plan, the "reached" flag and the free reset credits, in one transaction.
/// Returns the number of new snapshots.
pub fn store_live(store: &Store, limits: &Limits, now: Timestamp) -> Result<usize> {
    store.begin()?;
    let stored = (|| -> Result<usize> {
        let mut added = 0;
        for w in &limits.windows {
            if store_window(store, w, now)? {
                added += 1;
            }
        }
        let latest = Latest {
            observed_at: now,
            plan: limits.plan.clone(),
            reached: limits.reached.clone(),
        };
        store.set_meta(LATEST_KEY, &serde_json::to_string(&latest)?)?;
        store.set_meta(CREDITS_KEY, &serde_json::to_string(&limits.credits)?)?;
        store.set_meta(SOURCE_KEY, "app-server")?;
        Ok(added)
    })();
    match stored {
        Ok(added) => {
            store.commit()?;
            Ok(added)
        }
        Err(e) => {
            store.rollback();
            Err(e).context("storing Codex limit snapshots")
        }
    }
}

/// Record that the newest data came from the session logs.
pub fn mark_from_logs(store: &Store) -> Result<()> {
    store.set_meta(SOURCE_KEY, "logs")
}

/// What `collect_preferred` did.
#[derive(Debug, PartialEq, Eq)]
pub enum Collected {
    /// The app-server answered; `new_snapshots` windows changed.
    Live { new_snapshots: usize },
    /// The app-server could not be read (`live_error`); the logs were read instead.
    Logs {
        live_error: String,
        summary: Summary,
    },
}

/// Read the limits from the app-server (`reader`; `None` when Codex is not
/// installed) and, only if that fails, from the session logs under `sessions`.
pub fn collect_preferred(
    store: &Store,
    reader: Option<&dyn crate::codex_rpc::LimitsReader>,
    sessions: &Path,
    now: Timestamp,
) -> Result<Collected> {
    let live_error = match reader {
        None => "Codex CLI not found (set AGENT_METER_CODEX_PATH)".to_string(),
        Some(r) => match r.read().and_then(|l| store_live(store, &l, now)) {
            Ok(new_snapshots) => return Ok(Collected::Live { new_snapshots }),
            Err(e) => format!("{e:#}"),
        },
    };
    let summary = collect(store, sessions, now)?;
    if summary.events > 0 {
        mark_from_logs(store)?;
    }
    Ok(Collected::Logs {
        live_error,
        summary,
    })
}

// ---- status and alerts ------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct WindowState {
    pub window: String,
    pub used_pct: f64,
    pub resets_at: Option<Timestamp>,
}

impl WindowState {
    /// The window has reset since it was last observed.
    fn is_reset(&self, now: Timestamp) -> bool {
        self.resets_at.is_some_and(|r| r <= now)
    }
}

/// The latest known state of the Codex limits.
#[derive(Debug, Clone, PartialEq)]
pub struct CodexData {
    pub plan: Option<String>,
    pub reached: Option<String>,
    pub last_seen: Option<Timestamp>,
    pub windows: Vec<WindowState>,
    /// The newest data was read from the session logs, not the app-server.
    pub from_logs: bool,
    pub credits: Credits,
}

/// `None` when no snapshot has been stored.
pub fn load(store: &Store) -> Result<Option<CodexData>> {
    let mut windows: Vec<WindowState> = store
        .latest_snapshots(SOURCE)?
        .into_iter()
        .map(|s| WindowState {
            window: s.window,
            used_pct: s.used_pct,
            resets_at: s.resets_at.and_then(|r| time::parse_stored(&r)),
        })
        .collect();
    if windows.is_empty() {
        return Ok(None);
    }
    windows.sort_by_key(|w| order(&w.window));
    let latest = store
        .get_meta(LATEST_KEY)?
        .and_then(|s| serde_json::from_str::<Latest>(&s).ok());
    let from_logs = store.get_meta(SOURCE_KEY)?.as_deref() != Some("app-server");
    let credits = store
        .get_meta(CREDITS_KEY)?
        .and_then(|s| serde_json::from_str::<Credits>(&s).ok())
        .unwrap_or_default();
    Ok(Some(CodexData {
        plan: latest.as_ref().and_then(|l| l.plan.clone()),
        reached: latest.as_ref().and_then(|l| l.reached.clone()),
        last_seen: latest.map(|l| l.observed_at),
        windows,
        from_logs,
        credits,
    }))
}

/// Free resets that expire within 48 hours: (dedup key, toast text). The key
/// holds the expiry time only; credit ids are never stored.
pub fn expiring_credits(d: &CodexData, now: Timestamp, tz: &TimeZone) -> Vec<(String, String)> {
    if d.credits.available == 0 {
        return Vec::new();
    }
    d.credits
        .expires
        .iter()
        .filter(|e| **e > now && e.duration_since(now) < CREDIT_WARN)
        .map(|e| {
            (
                format!("alert:codex-credit:{}", time::epoch_secs(*e)),
                format!(
                    "Codex: your free rate-limit reset expires {} — use it or lose it.",
                    time::weekday_clock(*e, tz)
                ),
            )
        })
        .collect()
}

/// "1 free full reset available (expires Dec 26)", or `None` when there is none.
fn credits_text(c: &Credits, now: Timestamp, tz: &TimeZone) -> Option<String> {
    if c.available == 0 {
        return None;
    }
    let next = c.expires.iter().find(|e| **e > now);
    let date = |e: &Timestamp| time::month_day(*e, tz);
    Some(match (c.available, next) {
        (1, Some(e)) => format!("1 free full reset available (expires {})", date(e)),
        (1, None) => "1 free full reset available".to_string(),
        (n, Some(e)) => format!("{n} free full resets available (next expires {})", date(e)),
        (n, None) => format!("{n} free full resets available"),
    })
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
pub fn level(d: &CodexData, now: Timestamp) -> Level {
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
pub fn cycle_start(d: &CodexData, today: Date) -> Cycle {
    d.windows
        .iter()
        .find(|w| w.window == WEEKLY)
        .and_then(|w| w.resets_at)
        .and_then(|r| r.checked_sub(WEEK).ok())
        .map_or(today.into(), Cycle::starting)
}

pub fn when(t: Timestamp, now: Timestamp, tz: &TimeZone) -> String {
    if time::local_date(t, tz) == time::local_date(now, tz) {
        time::clock(t, tz)
    } else {
        time::date_clock(t, tz)
    }
}

fn window_text(w: &WindowState, now: Timestamp, tz: &TimeZone) -> String {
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
pub fn render(d: &CodexData, now: Timestamp, tz: &TimeZone) -> String {
    let head = match &d.plan {
        Some(p) => format!("Codex (plan: {p}): "),
        None => "Codex: ".to_string(),
    };
    let mut windows: Vec<String> = d.windows.iter().map(|w| window_text(w, now, tz)).collect();
    if !d.from_logs {
        windows.extend(credits_text(&d.credits, now, tz));
    }
    let mut line = format!("{head}{}", windows.join(", "));
    if d.from_logs {
        line.push_str(", from session logs");
    }
    if let Some(seen) = d.last_seen.filter(|s| now.duration_since(*s) > STALE_AFTER) {
        line.push_str(&format!(", last seen {}", age(now.duration_since(seen))));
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
pub fn alert_body(d: &CodexData, level: Level, now: Timestamp, tz: &TimeZone) -> String {
    let reset = |w: &WindowState| {
        w.resets_at.map_or(String::new(), |r| {
            format!(" (resets {})", time::weekday_clock(r, tz))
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
    use jiff::tz::offset;

    const FIXTURE: &str = include_str!("../tests/fixtures/codex_session.jsonl");

    fn t(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    fn tmp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("agent-meter-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn msk() -> TimeZone {
        TimeZone::fixed(offset(3))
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
            Timestamp::from_second(1797717679).ok()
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
        let day = SignedDuration::from_hours(24).as_millis() as i64;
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
            from_logs: false,
            credits: Credits::default(),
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

    fn live_limits(weekly: f64, credit_expires: &str) -> Limits {
        Limits {
            plan: Some("plus".into()),
            reached: None,
            windows: vec![
                WindowObs {
                    window: "5h".into(),
                    used_pct: 2.0,
                    resets_at: Some(t("2026-12-19T19:41:00Z")),
                },
                WindowObs {
                    window: "weekly".into(),
                    used_pct: weekly,
                    resets_at: Some(t("2026-12-24T12:08:00Z")),
                },
            ],
            credits: Credits {
                available: 1,
                expires: vec![t(credit_expires)],
            },
        }
    }

    #[test]
    fn live_data_is_stored_on_change_and_marked() {
        let store = Store::open_in_memory().unwrap();
        let first = live_limits(52.0, "2026-12-26T00:35:00Z");
        assert_eq!(
            store_live(&store, &first, t("2026-12-19T10:00:00Z")).unwrap(),
            2
        );
        // Same numbers later: no new rows, but the observation time moves.
        assert_eq!(
            store_live(&store, &first, t("2026-12-19T11:00:00Z")).unwrap(),
            0
        );
        let more = live_limits(53.0, "2026-12-26T00:35:00Z");
        assert_eq!(
            store_live(&store, &more, t("2026-12-19T12:00:00Z")).unwrap(),
            1
        );
        assert_eq!(store.snapshot_count(SOURCE).unwrap(), 3);

        let d = load(&store).unwrap().unwrap();
        assert!(!d.from_logs);
        assert_eq!(d.plan.as_deref(), Some("plus"));
        assert_eq!(d.last_seen, Some(t("2026-12-19T12:00:00Z")));
        assert_eq!(d.windows[1].used_pct, 53.0);
        assert_eq!(d.credits.available, 1);

        // A fallback to the logs is shown as such and hides the credit line.
        mark_from_logs(&store).unwrap();
        let d = load(&store).unwrap().unwrap();
        assert!(d.from_logs);
        let text = render(&d, t("2026-12-19T18:00:00Z"), &msk());
        assert!(text.contains(", from session logs"), "{text}");
        assert!(!text.contains("free full reset"), "{text}");
    }

    fn five_hours(used: f64, resets: &str) -> Limits {
        let mut l = live_limits(52.0, "2026-12-26T00:35:00Z");
        l.windows[0].used_pct = used;
        l.windows[0].resets_at = Some(t(resets));
        l
    }

    #[test]
    fn an_idle_five_hour_window_does_not_add_a_row_per_collect() {
        let store = Store::open_in_memory().unwrap();
        let put = |used: f64, at: &str, resets: &str| {
            store_live(&store, &five_hours(used, resets), t(at)).unwrap()
        };
        // Idle: Codex reports "now + 5 h" every time.
        assert_eq!(put(0.0, "2026-12-19T10:00:00Z", "2026-12-19T15:00:00Z"), 2);
        assert_eq!(put(0.0, "2026-12-19T11:00:00Z", "2026-12-19T16:00:00Z"), 0);
        assert_eq!(put(0.0, "2026-12-19T17:00:00Z", "2026-12-19T22:00:00Z"), 0);
        assert_eq!(store.snapshot_count(SOURCE).unwrap(), 2);
        // The status still shows the newest reset, not "reset at 15:00".
        let d = load(&store).unwrap().unwrap();
        assert_eq!(d.windows[0].resets_at, Some(t("2026-12-19T22:00:00Z")));
        // Real use is stored, and so is a moved reset above 0%.
        assert_eq!(put(2.0, "2026-12-19T18:00:00Z", "2026-12-19T23:00:00Z"), 1);
        assert_eq!(put(2.0, "2026-12-19T19:00:00Z", "2026-12-20T00:00:00Z"), 1);
        // Back to 0% after the reset is a change.
        assert_eq!(put(0.0, "2026-12-20T01:00:00Z", "2026-12-20T06:00:00Z"), 1);
        // An older reset time (a log read again) never moves it back.
        assert_eq!(put(0.0, "2026-12-20T02:00:00Z", "2026-12-20T05:00:00Z"), 0);
        let d = load(&store).unwrap().unwrap();
        assert_eq!(d.windows[0].resets_at, Some(t("2026-12-20T06:00:00Z")));
    }

    #[test]
    fn an_older_log_entry_does_not_replace_a_newer_idle_reading() {
        let store = Store::open_in_memory().unwrap();
        let put = |used: f64, at: &str, resets: &str| {
            store_live(&store, &five_hours(used, resets), t(at)).unwrap()
        };
        put(0.0, "2026-12-19T10:00:00Z", "2026-12-19T15:00:00Z");
        // Used up at 11:00 (only the log knows), then a free reset, idle at 12:00.
        put(0.0, "2026-12-19T12:00:00Z", "2026-12-19T17:00:00Z");
        let mut log = [Event {
            observed_at: t("2026-12-19T11:00:00Z"),
            plan: None,
            reached: None,
            windows: five_hours(100.0, "2026-12-19T16:00:00Z").windows,
        }];
        store_events(&store, &mut log).unwrap();
        let d = load(&store).unwrap().unwrap();
        assert_eq!(d.windows[0].used_pct, 0.0);
        // The same reading twice (a log read again) is not an error.
        put(0.0, "2026-12-19T12:00:00Z", "2026-12-19T17:00:00Z");
        put(0.0, "2026-12-19T13:00:00Z", "2026-12-19T18:00:00Z");
        put(0.0, "2026-12-19T12:00:00Z", "2026-12-19T17:00:00Z");
        let d = load(&store).unwrap().unwrap();
        assert_eq!(d.windows[0].resets_at, Some(t("2026-12-19T18:00:00Z")));
    }

    struct FakeReader(Result<Limits, String>);
    impl crate::codex_rpc::LimitsReader for FakeReader {
        fn read(&self) -> Result<Limits> {
            self.0.clone().map_err(|e| anyhow::anyhow!(e))
        }
    }

    #[test]
    fn logs_are_only_a_fallback_for_the_app_server() {
        let dir = tmp("fallback");
        write_session(&dir);
        let now = t("2026-12-10T12:00:00Z");

        // The app-server answers: the logs are not even read.
        let store = Store::open_in_memory().unwrap();
        let ok = FakeReader(Ok(live_limits(52.0, "2026-12-26T00:35:00Z")));
        let out = collect_preferred(&store, Some(&ok), &dir, now).unwrap();
        assert_eq!(out, Collected::Live { new_snapshots: 2 });
        // Only the two live windows: the fixture's log events were not read.
        assert_eq!(store.snapshot_count(SOURCE).unwrap(), 2);
        assert!(!load(&store).unwrap().unwrap().from_logs);

        // It fails: the logs are read and the status says so.
        let store = Store::open_in_memory().unwrap();
        let bad = FakeReader(Err("timed out".into()));
        let Collected::Logs {
            live_error,
            summary,
        } = collect_preferred(&store, Some(&bad), &dir, now).unwrap()
        else {
            panic!("expected the fallback");
        };
        assert_eq!(live_error, "timed out");
        assert_eq!(summary.events, 4);
        let d = load(&store).unwrap().unwrap();
        assert!(d.from_logs);
        assert!(render(&d, now, &msk()).contains("from session logs"));

        // No Codex CLI at all: the same fallback.
        let store = Store::open_in_memory().unwrap();
        let Collected::Logs { live_error, .. } =
            collect_preferred(&store, None, &dir, now).unwrap()
        else {
            panic!("expected the fallback");
        };
        assert!(live_error.contains("not found"), "{live_error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn free_reset_is_shown_in_the_status_line() {
        let mut d = data(2.0, 52.0, None);
        d.credits = Credits {
            available: 1,
            expires: vec![t("2026-12-26T00:35:00Z")],
        };
        let text = render(&d, t(NOW), &msk());
        assert_eq!(
            text,
            "Codex (plan: plus): 5h 2% (resets 22:41), weekly 52% (resets 2026-12-24 15:08), \
             1 free full reset available (expires Dec 26)\n"
        );
        d.credits.available = 2;
        d.credits.expires.push(t("2026-12-28T00:00:00Z"));
        assert!(
            render(&d, t(NOW), &msk())
                .contains("2 free full resets available (next expires Dec 26)")
        );
        d.credits = Credits::default();
        assert!(!render(&d, t(NOW), &msk()).contains("free full reset"));
    }

    #[test]
    fn credits_expiring_within_48_hours_alert_once_per_expiry() {
        let mut d = data(2.0, 52.0, None);
        d.credits = Credits {
            available: 2,
            expires: vec![t("2026-12-20T20:00:00Z"), t("2026-12-30T00:00:00Z")],
        };
        let got = expiring_credits(&d, t(NOW), &msk());
        assert_eq!(
            got.len(),
            1,
            "only the credit expiring within 48 h: {got:?}"
        );
        assert_eq!(
            got[0].0,
            format!(
                "alert:codex-credit:{}",
                t("2026-12-20T20:00:00Z").as_second()
            )
        );
        assert_eq!(
            got[0].1,
            "Codex: your free rate-limit reset expires Sun 23:00 — use it or lose it."
        );
        // The key is the expiry time: no credit id exists anywhere.
        assert!(!got[0].0.contains("credit-made-up"));
        // Already expired, or none available: nothing.
        assert!(expiring_credits(&d, t("2026-12-20T21:00:00Z"), &msk()).is_empty());
        d.credits.available = 0;
        assert!(expiring_credits(&d, t(NOW), &msk()).is_empty());
    }

    #[test]
    fn cycle_start_follows_the_weekly_reset() {
        let d = data(2.0, 52.0, None);
        let today = "2026-12-19".parse().unwrap();
        assert_eq!(cycle_start(&d, today).day, "2026-12-17".parse().unwrap());
    }
}
