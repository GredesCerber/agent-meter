//! Google Antigravity activity (conversations and agent steps per day), read
//! from its local `conversation_summaries.db`.
//!
//! The database is opened read-only and only two columns are selected
//! (`last_modified_time`, `step_count`): titles, previews and workspace paths
//! are never read or stored. Antigravity keeps no quota on disk; the quota
//! comes from the official CLI (see the `agy` module).

use std::collections::BTreeMap;
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::time::Duration as StdDuration;

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, TimeZone, Utc};
use rusqlite::{Connection, OpenFlags};

use crate::agy::{self, QuotaData};
use crate::forecast::Level;
use crate::store::Store;

pub const SOURCE: &str = "antigravity";
/// Meta key: "ok", "missing" or "unavailable" after the last collect.
pub const STATE_KEY: &str = "antigravity:state";
/// Days recomputed on every collect.
const RECOMPUTE_DAYS: i64 = 35;

pub fn db_path() -> Option<PathBuf> {
    let dirs = directories::BaseDirs::new()?;
    Some(
        dirs.home_dir()
            .join(".gemini")
            .join("antigravity")
            .join("conversation_summaries.db"),
    )
}

/// Parse "2026-11-25 05:26:00.4581433+00:00" (also with `T`, or without an
/// offset, which is read as UTC).
pub fn parse_time(s: &str) -> Option<DateTime<Utc>> {
    let s = s.trim().replacen(' ', "T", 1);
    if let Ok(t) = DateTime::parse_from_rfc3339(&s) {
        return Some(t.with_timezone(&Utc));
    }
    NaiveDateTime::parse_from_str(&s, "%Y-%m-%dT%H:%M:%S%.f")
        .ok()
        .map(|n| n.and_utc())
}

/// The two columns this module cares about, per conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConvRow {
    pub last_modified: Option<String>,
    pub steps: i64,
}

/// Read every conversation's last-modified time and step count, read-only.
pub fn read_rows(path: &Path) -> Result<Vec<ConvRow>> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .context("opening the Antigravity database read-only")?;
    conn.busy_timeout(StdDuration::from_secs(2))?;
    let mut stmt = conn.prepare(
        "SELECT last_modified_time, COALESCE(step_count, 0) FROM conversation_summaries",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(ConvRow {
            last_modified: r.get(0)?,
            steps: r.get(1)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Conversations and steps per local day, for days on or after `from`.
/// A conversation counts on the day it was last modified.
pub fn daily<Tz: TimeZone>(
    rows: &[ConvRow],
    tz: &Tz,
    from: NaiveDate,
) -> BTreeMap<NaiveDate, (i64, i64)> {
    let mut out: BTreeMap<NaiveDate, (i64, i64)> = BTreeMap::new();
    for row in rows {
        let Some(t) = row.last_modified.as_deref().and_then(parse_time) else {
            continue;
        };
        let day = t.with_timezone(tz).date_naive();
        if day >= from {
            let e = out.entry(day).or_default();
            e.0 += 1;
            e.1 += row.steps;
        }
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    NotInstalled,
    Unavailable(String),
    Collected { conversations: usize, days: usize },
}

/// Recompute the recent activity from the database at `db`. A missing or
/// unreadable database is an outcome, not an error: the collect goes on.
pub fn collect<Tz: TimeZone>(
    store: &Store,
    db: &Path,
    now: DateTime<Utc>,
    tz: &Tz,
) -> Result<Outcome> {
    if !db.exists() {
        store.set_meta(STATE_KEY, "missing")?;
        return Ok(Outcome::NotInstalled);
    }
    let rows = match read_rows(db) {
        Ok(rows) => rows,
        Err(e) => {
            store.set_meta(STATE_KEY, "unavailable")?;
            return Ok(Outcome::Unavailable(format!("{e:#}")));
        }
    };
    let today = now.with_timezone(tz).date_naive();
    let from = today - Duration::days(RECOMPUTE_DAYS);
    let days: Vec<(NaiveDate, i64, i64)> = daily(&rows, tz, from)
        .into_iter()
        .map(|(d, (c, s))| (d, c, s))
        .collect();
    store.replace_activity(SOURCE, from, &days)?;
    store.set_meta(STATE_KEY, "ok")?;
    Ok(Outcome::Collected {
        conversations: rows.len(),
        days: days.len(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Ok,
    NotInstalled,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AntigravityData {
    pub state: State,
    pub today: NaiveDate,
    /// Days from `today - 6` to `today` that have activity.
    pub days: Vec<(NaiveDate, i64, i64)>,
    pub quota: Option<QuotaData>,
}

impl AntigravityData {
    /// Something worth showing besides "not installed".
    pub fn has_data(&self) -> bool {
        self.state == State::Ok || self.quota.as_ref().is_some_and(QuotaData::has_buckets)
    }
}

/// `None` when Antigravity was never collected.
pub fn load(store: &Store, today: NaiveDate) -> Result<Option<AntigravityData>> {
    let quota = agy::load(store)?;
    let state = match store.get_meta(STATE_KEY)?.as_deref() {
        Some("ok") => State::Ok,
        Some("missing") => State::NotInstalled,
        Some("unavailable") => State::Unavailable,
        _ if quota.is_some() => State::NotInstalled,
        _ => return Ok(None),
    };
    let days = store.activity_range(SOURCE, today - Duration::days(6), today)?;
    Ok(Some(AntigravityData {
        state,
        today,
        days,
        quota,
    }))
}

fn plural(n: i64, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

/// The Antigravity block of `status`, ending with a newline.
pub fn render<Tz: TimeZone>(d: &AntigravityData, now: DateTime<Utc>, tz: &Tz) -> String
where
    Tz::Offset: Display,
{
    let mut out = match d.state {
        State::NotInstalled => "Antigravity: not installed\n".to_string(),
        State::Unavailable => {
            "Antigravity: data unavailable (database locked or unreadable)\n".to_string()
        }
        State::Ok => {
            let (today_c, today_s) = d
                .days
                .iter()
                .find(|(day, ..)| *day == d.today)
                .map_or((0, 0), |(_, c, s)| (*c, *s));
            let (week_c, week_s) = d
                .days
                .iter()
                .fold((0, 0), |(c, s), (_, dc, ds)| (c + dc, s + ds));
            format!(
                "Antigravity: today {} / {}; last 7 days {} / {}\n",
                plural(today_c, "conversation"),
                plural(today_s, "agent step"),
                plural(week_c, "conversation"),
                plural(week_s, "agent step"),
            )
        }
    };
    if let Some(q) = &d.quota {
        out.push_str(&agy::render(q, now, tz));
    }
    out
}

/// Alert level of the quota (Ok when there is none).
pub fn level(d: &AntigravityData, now: DateTime<Utc>) -> Level {
    d.quota.as_ref().map_or(Level::Ok, |q| agy::level(q, now))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    fn day(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    fn row(t: Option<&str>, steps: i64) -> ConvRow {
        ConvRow {
            last_modified: t.map(String::from),
            steps,
        }
    }

    fn tmp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("agent-meter-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A made-up database with the columns the real one has (and some this
    /// module must never read).
    fn make_db(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY, step_count INTEGER,
                last_modified_time TEXT, last_user_input_time TEXT,
                workspace_uris TEXT, title TEXT);
             INSERT INTO conversation_summaries VALUES
                ('c1', 10, '2026-12-19 21:30:00.1234567+00:00', NULL, 'file:///made/up', 'secret title'),
                ('c2', 5,  '2026-12-19 08:00:00+00:00', NULL, NULL, NULL),
                ('c3', NULL, '2026-12-18 12:00:00.5+00:00', NULL, NULL, NULL),
                ('c4', 7,  '2026-01-01 12:00:00+00:00', NULL, NULL, NULL),
                ('c5', 3,  'garbage', NULL, NULL, NULL);",
        )
        .unwrap();
    }

    #[test]
    fn parses_real_style_timestamps() {
        let t = parse_time("2026-11-25 05:26:00.4581433+00:00").unwrap();
        assert_eq!(
            t,
            "2026-11-25T05:26:00.458143300Z"
                .parse::<DateTime<Utc>>()
                .unwrap()
        );
        assert!(parse_time("2026-11-25T05:26:00+03:00").is_some());
        assert_eq!(
            parse_time("2026-11-25 05:26:00").unwrap(),
            "2026-11-25T05:26:00Z".parse::<DateTime<Utc>>().unwrap()
        );
        assert!(parse_time("garbage").is_none());
    }

    #[test]
    fn groups_by_local_day() {
        let rows = vec![
            row(Some("2026-12-19 21:30:00+00:00"), 10), // 00:30 on the 20th at UTC+3
            row(Some("2026-12-19 08:00:00+00:00"), 5),
            row(Some("2026-12-18 12:00:00+00:00"), 0),
            row(None, 99),
            row(Some("nonsense"), 99),
        ];
        let msk = FixedOffset::east_opt(3 * 3600).unwrap();
        let by_day = daily(&rows, &msk, day("2026-12-18"));
        assert_eq!(by_day.get(&day("2026-12-20")), Some(&(1, 10)));
        assert_eq!(by_day.get(&day("2026-12-19")), Some(&(1, 5)));
        assert_eq!(by_day.get(&day("2026-12-18")), Some(&(1, 0)));
        // The cutoff drops older days.
        assert!(!daily(&rows, &msk, day("2026-12-20")).contains_key(&day("2026-12-19")));
    }

    #[test]
    fn collect_reads_the_db_read_only_and_recomputes() {
        let dir = tmp("ag");
        let db = dir.join("conversation_summaries.db");
        make_db(&db);
        let before = std::fs::read(&db).unwrap();
        let store = Store::open_in_memory().unwrap();
        let now: DateTime<Utc> = "2026-12-19T22:00:00Z".parse().unwrap();
        let utc = Utc;

        let out = collect(&store, &db, now, &utc).unwrap();
        assert_eq!(
            out,
            Outcome::Collected {
                conversations: 5,
                days: 2
            }
        );
        assert_eq!(
            std::fs::read(&db).unwrap(),
            before,
            "the db must not change"
        );
        let d = load(&store, day("2026-12-19")).unwrap().unwrap();
        assert_eq!(
            d.days,
            vec![(day("2026-12-18"), 1, 0), (day("2026-12-19"), 2, 15)]
        );
        assert_eq!(
            render(&d, now, &utc),
            "Antigravity: today 2 conversations / 15 agent steps; \
             last 7 days 3 conversations / 15 agent steps\n"
        );

        // A conversation moves to a later day: the old day is recomputed away.
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "UPDATE conversation_summaries SET last_modified_time = '2026-12-19 10:00:00+00:00' WHERE conversation_id = 'c3'",
            [],
        )
        .unwrap();
        drop(conn);
        collect(&store, &db, now, &utc).unwrap();
        let d = load(&store, day("2026-12-19")).unwrap().unwrap();
        assert_eq!(d.days, vec![(day("2026-12-19"), 3, 15)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_and_unreadable_databases_are_outcomes() {
        let dir = tmp("ag-missing");
        let store = Store::open_in_memory().unwrap();
        let now: DateTime<Utc> = "2026-12-19T22:00:00Z".parse().unwrap();
        let gone = dir.join("nope.db");
        assert_eq!(
            collect(&store, &gone, now, &Utc).unwrap(),
            Outcome::NotInstalled
        );
        let d = load(&store, day("2026-12-19")).unwrap().unwrap();
        assert_eq!(render(&d, now, &Utc), "Antigravity: not installed\n");

        let junk = dir.join("junk.db");
        std::fs::write(
            &junk,
            b"this is not a sqlite database at all, just text padding....",
        )
        .unwrap();
        let out = collect(&store, &junk, now, &Utc).unwrap();
        assert!(matches!(out, Outcome::Unavailable(_)), "{out:?}");
        let d = load(&store, day("2026-12-19")).unwrap().unwrap();
        assert!(render(&d, now, &Utc).contains("data unavailable"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn never_collected_has_no_data() {
        let store = Store::open_in_memory().unwrap();
        assert!(load(&store, day("2026-12-19")).unwrap().is_none());
    }
}
