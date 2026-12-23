//! Alert decisions: when is a toast worth showing? (pure logic plus a thin
//! persistence wrapper).

use anyhow::Result;
use jiff::civil::Date;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::billing::{INCLUDED_USD, LINUX_EQ, linux_equivalent_minutes};
use crate::forecast::{Forecast, Level, Reach};
use crate::notify::Notifier;
use crate::store::Store;
use crate::time;

pub const STATE_KEY: &str = "alert:github";
/// Separate from the budget alert: a block is news even after "budget used up".
pub const BLOCKED_STATE_KEY: &str = "alert:github-blocked";
pub const TITLE: &str = "agent-meter: GitHub Actions";
pub const CODEX_STATE_KEY: &str = "alert:codex";
pub const CODEX_TITLE: &str = "agent-meter: Codex";
pub const CLAUDE_STATE_KEY: &str = "alert:claude";
pub const CLAUDE_TITLE: &str = "agent-meter: Claude Code";
pub const ANTIGRAVITY_STATE_KEY: &str = "alert:antigravity";
pub const ANTIGRAVITY_TITLE: &str = "agent-meter: Antigravity";
/// How long an unchanged Warning/Critical level stays quiet.
const REMINDER_AFTER: SignedDuration = SignedDuration::from_hours(24);

/// Two reset times this close to each other mean the same window: sources
/// report them with a jitter of seconds or rounded differently.
const JITTER: SignedDuration = SignedDuration::from_hours(1);

/// Identifies the limit cycle an alert belongs to. Alerts repeat in a new one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cycle {
    pub day: Date,
    /// The exact time behind `day` (epoch seconds), when the source reports one.
    pub at: Option<i64>,
}

impl Cycle {
    /// A cycle told apart by a time a source reported.
    pub fn starting(at: Timestamp) -> Self {
        Self {
            day: time::utc_date(at),
            at: Some(time::epoch_secs(at)),
        }
    }
}

impl From<Date> for Cycle {
    fn from(day: Date) -> Self {
        Self { day, at: None }
    }
}

/// What was last announced (persisted as JSON in the meta table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertState {
    #[serde(with = "time::stored_day")]
    pub cycle_start: Date,
    /// `Cycle::at`; missing in a state saved by v0.2.0 or older.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cycle_at: Option<i64>,
    pub level: Level,
    #[serde(with = "time::stored")]
    pub notified_at: Timestamp,
}

/// A notification that should be shown now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Alert {
    pub level: Level,
}

impl AlertState {
    fn within_jitter(&self, cycle: Cycle) -> bool {
        matches!((self.cycle_at, cycle.at),
            (Some(a), Some(b)) if a.abs_diff(b) <= JITTER.as_secs().unsigned_abs())
    }

    fn same_cycle(&self, cycle: Cycle) -> bool {
        self.cycle_start == cycle.day || self.within_jitter(cycle)
    }
}

/// Should the user be told about `level` right now?
pub fn decide(
    prev: Option<&AlertState>,
    level: Level,
    cycle: impl Into<Cycle>,
    now: Timestamp,
) -> Option<Alert> {
    if level == Level::Ok {
        return None;
    }
    let alert = Some(Alert { level });
    // A new cycle starts from a clean slate.
    let cycle = cycle.into();
    let Some(prev) = prev.filter(|p| p.same_cycle(cycle)) else {
        return alert;
    };
    if level > prev.level
        || (level == prev.level && now.duration_since(prev.notified_at) >= REMINDER_AFTER)
    {
        alert
    } else {
        None
    }
}

/// The state to store after evaluating `level`. `notified` says whether a
/// toast was actually shown; when it was not, `notified_at` keeps its value so
/// a drop in level does not restart the reminder clock.
pub fn next_state(
    prev: Option<&AlertState>,
    level: Level,
    cycle: impl Into<Cycle>,
    now: Timestamp,
    notified: bool,
) -> AlertState {
    let cycle = cycle.into();
    let kept = prev.filter(|p| p.same_cycle(cycle));
    // Within the jitter the first time stays the reference, so that small steps
    // cannot add up to a move into the next cycle unnoticed.
    let cycle = match kept {
        Some(p) if p.within_jitter(cycle) => Cycle {
            day: p.cycle_start,
            at: p.cycle_at,
        },
        _ => cycle,
    };
    AlertState {
        cycle_start: cycle.day,
        cycle_at: cycle.at,
        level,
        notified_at: if notified {
            now
        } else {
            kept.map_or(now, |p| p.notified_at)
        },
    }
}

/// Notification text for an alert level.
pub fn body(level: Level, f: &Forecast) -> String {
    let budget_min = INCLUDED_USD / LINUX_EQ;
    if level == Level::Critical {
        return format!("Budget used up: ${:.2} of ${:.2}.", f.used, INCLUDED_USD);
    }
    let mut text = format!(
        "{:.0}% of ${:.0} used (≈{:.0} of {:.0} Linux-min).",
        f.pct,
        INCLUDED_USD,
        linux_equivalent_minutes(f.used),
        budget_min
    );
    if let Reach::On(d) = f.reach_full {
        let day = time::day_key(d);
        text.push_str(&format!(" At the last 7 days' pace it runs out on {day}."));
    }
    text
}

/// Notification text while GitHub refuses to start jobs.
pub fn blocked_body(count: i64) -> String {
    format!(
        "GitHub is refusing to start jobs ({count} this cycle). \
         Usually the included minutes or a spending budget are used up; check the billing page."
    )
}

fn load_state(store: &Store, key: &str) -> Result<Option<AlertState>> {
    // A corrupt value is treated as "never notified" rather than an error.
    Ok(store
        .get_meta(key)?
        .and_then(|s| serde_json::from_str(&s).ok()))
}

/// Decide, show the toast if needed and persist the new state.
/// A toast failure is reported on stderr and leaves the state untouched, so
/// the next run tries again. Returns whether a toast was shown.
pub fn apply(
    store: &Store,
    notifier: &dyn Notifier,
    level: Level,
    forecast: &Forecast,
    cycle_start: Date,
    now: Timestamp,
) -> Result<bool> {
    apply_keyed(
        store,
        notifier,
        STATE_KEY,
        TITLE,
        level,
        &|l| body(l, forecast),
        cycle_start,
        now,
    )
}

/// The same rules for any source: its own state key, toast title and text.
#[allow(clippy::too_many_arguments)]
pub fn apply_keyed(
    store: &Store,
    notifier: &dyn Notifier,
    key: &str,
    title: &str,
    level: Level,
    text: &dyn Fn(Level) -> String,
    cycle: impl Into<Cycle>,
    now: Timestamp,
) -> Result<bool> {
    let cycle = cycle.into();
    let prev = load_state(store, key)?;
    let alert = decide(prev.as_ref(), level, cycle, now);
    let mut shown = false;
    if let Some(alert) = alert {
        match notifier.notify(title, &text(alert.level)) {
            Ok(()) => shown = true,
            Err(e) => {
                eprintln!("agent-meter: warning: could not show notification: {e:#}");
                return Ok(false);
            }
        }
    }
    let next = next_state(prev.as_ref(), level, cycle, now, shown);
    store.set_meta(key, &serde_json::to_string(&next)?)?;
    Ok(shown)
}

/// A toast that is shown once per `key` (for events, not levels): nothing is
/// shown when the key was already recorded. A toast failure leaves the key
/// unrecorded, so the next run tries again. Returns whether it was shown.
pub fn apply_once(
    store: &Store,
    notifier: &dyn Notifier,
    key: &str,
    title: &str,
    text: &str,
    now: Timestamp,
) -> Result<bool> {
    if store.get_meta(key)?.is_some() {
        return Ok(false);
    }
    if let Err(e) = notifier.notify(title, text) {
        eprintln!("agent-meter: warning: could not show notification: {e:#}");
        return Ok(false);
    }
    store.set_meta(key, &time::secs(now))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn apply_once_shows_an_event_a_single_time() {
        let store = Store::open_in_memory().unwrap();
        let rec = Recorder::default();
        let at = t("2026-12-19T12:00:00Z");
        assert!(apply_once(&store, &rec, "alert:x:1", CODEX_TITLE, "hello", at).unwrap());
        assert!(!apply_once(&store, &rec, "alert:x:1", CODEX_TITLE, "hello", at).unwrap());
        // Another event has its own key.
        assert!(apply_once(&store, &rec, "alert:x:2", CODEX_TITLE, "again", at).unwrap());
        assert_eq!(rec.sent.borrow().len(), 2);
        // A failed toast is retried.
        let bad = Recorder {
            fail: true,
            ..Default::default()
        };
        assert!(!apply_once(&store, &bad, "alert:x:3", CODEX_TITLE, "t", at).unwrap());
        assert!(store.get_meta("alert:x:3").unwrap().is_none());
        assert!(apply_once(&store, &rec, "alert:x:3", CODEX_TITLE, "t", at).unwrap());
    }

    fn d(s: &str) -> Date {
        s.parse().unwrap()
    }
    fn t(s: &str) -> Timestamp {
        s.parse().unwrap()
    }
    fn state(level: Level, at: &str) -> AlertState {
        AlertState {
            cycle_start: d("2026-12-01"),
            cycle_at: None,
            level,
            notified_at: t(at),
        }
    }
    const NOW: &str = "2026-12-19T12:00:00Z";
    fn dec(prev: Option<AlertState>, level: Level, now: &str) -> Option<Level> {
        decide(prev.as_ref(), level, d("2026-12-01"), t(now)).map(|a| a.level)
    }

    #[test]
    fn first_warning_and_critical_notify() {
        assert_eq!(dec(None, Level::Warning, NOW), Some(Level::Warning));
        assert_eq!(dec(None, Level::Critical, NOW), Some(Level::Critical));
    }

    #[test]
    fn ok_never_notifies() {
        assert_eq!(dec(None, Level::Ok, NOW), None);
        let old = state(Level::Critical, "2026-12-01T00:00:00Z");
        assert_eq!(dec(Some(old), Level::Ok, NOW), None);
    }

    #[test]
    fn rising_level_notifies_immediately() {
        let prev = state(Level::Warning, "2026-12-19T11:00:00Z");
        assert_eq!(dec(Some(prev), Level::Critical, NOW), Some(Level::Critical));
        let prev = state(Level::Ok, "2026-12-19T11:59:00Z");
        assert_eq!(dec(Some(prev), Level::Warning, NOW), Some(Level::Warning));
    }

    #[test]
    fn same_level_is_quiet_for_a_day_then_reminds() {
        let recent = state(Level::Warning, "2026-12-18T13:00:00Z");
        assert_eq!(dec(Some(recent), Level::Warning, NOW), None);
        let old = state(Level::Warning, "2026-12-18T12:00:00Z");
        assert_eq!(dec(Some(old), Level::Warning, NOW), Some(Level::Warning));
        let old = state(Level::Critical, "2026-12-17T12:00:00Z");
        assert_eq!(dec(Some(old), Level::Critical, NOW), Some(Level::Critical));
    }

    #[test]
    fn falling_level_is_quiet() {
        let prev = state(Level::Critical, "2026-12-01T00:00:00Z");
        assert_eq!(dec(Some(prev), Level::Warning, NOW), None);
    }

    #[test]
    fn new_cycle_resets() {
        let prev = state(Level::Critical, "2026-12-19T11:59:00Z");
        let got = decide(
            Some(&prev),
            Level::Warning,
            d("2027-01-01"),
            t("2027-01-02T00:00:00Z"),
        );
        assert_eq!(
            got,
            Some(Alert {
                level: Level::Warning
            })
        );
    }

    /// Run `apply_keyed` for a window that starts at `start`, observed at `now`.
    fn weekly(store: &Store, rec: &Recorder, level: Level, start: &str, now: &str) -> bool {
        apply_keyed(
            store,
            rec,
            CODEX_STATE_KEY,
            CODEX_TITLE,
            level,
            &|_| "weekly".to_string(),
            Cycle::starting(t(start)),
            t(now),
        )
        .unwrap()
    }

    #[test]
    fn a_reset_time_jittering_across_midnight_is_the_same_cycle() {
        let store = Store::open_in_memory().unwrap();
        let rec = Recorder::default();
        let w = |start: &str, now: &str| weekly(&store, &rec, Level::Warning, start, now);
        assert!(w("2026-12-17T23:59:58Z", "2026-12-19T10:00:00Z"));
        assert!(!w("2026-12-18T00:00:01Z", "2026-12-19T11:00:00Z"));
        assert!(!w("2026-12-17T23:59:58Z", "2026-12-19T12:00:00Z"));
        assert!(!w("2026-12-18T00:00:01Z", "2026-12-19T13:00:00Z"));
        // The daily reminder still counts from the first toast.
        assert!(w("2026-12-18T00:00:01Z", "2026-12-20T10:00:00Z"));
        // A higher level is news in the same cycle.
        assert!(weekly(
            &store,
            &rec,
            Level::Critical,
            "2026-12-17T23:59:58Z",
            "2026-12-20T11:00:00Z"
        ));
        // A really new window is a new cycle, even one day later (a free reset).
        assert!(w("2026-12-19T05:00:00Z", "2026-12-20T12:00:00Z"));
    }

    #[test]
    fn small_jitters_do_not_add_up_to_a_new_cycle_or_hide_one() {
        let store = Store::open_in_memory().unwrap();
        let rec = Recorder::default();
        let w = |start: &str, now: &str| weekly(&store, &rec, Level::Warning, start, now);
        assert!(w("2026-12-17T23:30:00Z", "2026-12-19T10:00:00Z"));
        assert!(!w("2026-12-18T00:20:00Z", "2026-12-19T11:00:00Z"));
        // 100 minutes from the first one: not jitter any more.
        assert!(w("2026-12-18T01:10:00Z", "2026-12-19T12:00:00Z"));
        // Two windows on one day stay one cycle (as before), and the second
        // one may jitter across midnight as well.
        assert!(!w("2026-12-18T23:59:00Z", "2026-12-19T13:00:00Z"));
        assert!(!w("2026-12-19T00:01:00Z", "2026-12-19T14:00:00Z"));
    }

    #[test]
    fn a_state_saved_by_v020_is_still_understood() {
        let store = Store::open_in_memory().unwrap();
        let rec = Recorder::default();
        store
            .set_meta(
                CODEX_STATE_KEY,
                r#"{"cycle_start":"2026-12-17","level":"warning","notified_at":"2026-12-19T10:00:00Z"}"#,
            )
            .unwrap();
        let w = |start: &str, now: &str| weekly(&store, &rec, Level::Warning, start, now);
        assert!(!w("2026-12-17T23:59:58Z", "2026-12-19T11:00:00Z"));
        assert!(!w("2026-12-18T00:00:01Z", "2026-12-19T12:00:00Z"));
    }

    #[test]
    fn next_state_tracks_level_and_clock() {
        let prev = state(Level::Critical, "2026-12-18T00:00:00Z");
        let s = next_state(Some(&prev), Level::Warning, d("2026-12-01"), t(NOW), false);
        assert_eq!(s.level, Level::Warning);
        assert_eq!(s.notified_at, t("2026-12-18T00:00:00Z"));
        let s = next_state(Some(&prev), Level::Critical, d("2026-12-01"), t(NOW), true);
        assert_eq!(s.notified_at, t(NOW));
        let s = next_state(Some(&prev), Level::Ok, d("2027-01-01"), t(NOW), false);
        assert_eq!(s.cycle_start, d("2027-01-01"));
        assert_eq!(s.notified_at, t(NOW));
    }

    #[test]
    fn state_json_round_trip() {
        let s = state(Level::Warning, NOW);
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("\"warning\""), "{json}");
        assert_eq!(serde_json::from_str::<AlertState>(&json).unwrap(), s);
    }

    fn forecast(used: f64, reach_full: Reach, projected_pct: f64) -> Forecast {
        Forecast {
            used,
            pct: used / INCLUDED_USD * 100.0,
            avg_daily: 1.0,
            projected_total: projected_pct * INCLUDED_USD / 100.0,
            projected_pct,
            reach_warn: Reach::Reached,
            reach_full,
        }
    }

    #[test]
    fn warning_text_names_the_date() {
        let f = forecast(8.78, Reach::On(d("2026-12-22")), 130.0);
        assert_eq!(
            body(Level::Warning, &f),
            "73% of $12 used (≈1463 of 2000 Linux-min). \
             At the last 7 days' pace it runs out on 2026-12-22."
        );
    }

    #[test]
    fn warning_text_without_a_date() {
        let f = forecast(10.0, Reach::NotThisCycle, 90.0);
        assert_eq!(
            body(Level::Warning, &f),
            "83% of $12 used (≈1667 of 2000 Linux-min)."
        );
    }

    #[test]
    fn critical_text() {
        let f = forecast(12.4, Reach::Reached, 120.0);
        assert_eq!(
            body(Level::Critical, &f),
            "Budget used up: $12.40 of $12.00."
        );
    }

    #[derive(Default)]
    struct Recorder {
        sent: RefCell<Vec<(String, String)>>,
        fail: bool,
    }
    impl Notifier for Recorder {
        fn notify(&self, title: &str, body: &str) -> Result<()> {
            if self.fail {
                anyhow::bail!("no desktop");
            }
            self.sent.borrow_mut().push((title.into(), body.into()));
            Ok(())
        }
    }

    #[test]
    fn apply_notifies_once_and_persists() {
        let store = Store::open_in_memory().unwrap();
        let rec = Recorder::default();
        let f = forecast(10.0, Reach::On(d("2026-12-25")), 120.0);
        let cs = d("2026-12-01");
        assert!(apply(&store, &rec, Level::Warning, &f, cs, t(NOW)).unwrap());
        assert!(
            !apply(
                &store,
                &rec,
                Level::Warning,
                &f,
                cs,
                t("2026-12-19T13:00:00Z")
            )
            .unwrap()
        );
        assert_eq!(rec.sent.borrow().len(), 1);
        assert_eq!(rec.sent.borrow()[0].0, TITLE);
        let saved = store.get_meta(STATE_KEY).unwrap().unwrap();
        assert!(saved.contains("warning"));
    }

    #[test]
    fn failed_toast_keeps_state_so_next_run_retries() {
        let store = Store::open_in_memory().unwrap();
        let f = forecast(10.0, Reach::NotThisCycle, 90.0);
        let cs = d("2026-12-01");
        let bad = Recorder {
            fail: true,
            ..Default::default()
        };
        assert!(!apply(&store, &bad, Level::Warning, &f, cs, t(NOW)).unwrap());
        assert_eq!(store.get_meta(STATE_KEY).unwrap(), None);
        let good = Recorder::default();
        assert!(apply(&store, &good, Level::Warning, &f, cs, t(NOW)).unwrap());
    }

    #[test]
    fn sources_keep_separate_state() {
        let store = Store::open_in_memory().unwrap();
        let rec = Recorder::default();
        let cs = d("2026-12-01");
        let f = forecast(10.0, Reach::NotThisCycle, 90.0);
        assert!(apply(&store, &rec, Level::Warning, &f, cs, t(NOW)).unwrap());
        // Codex has not been announced yet, even though GitHub has.
        let text = |_: Level| "Weekly limit at 84% (resets Tue 15:08).".to_string();
        let shown = |at: &str| {
            apply_keyed(
                &store,
                &rec,
                CODEX_STATE_KEY,
                CODEX_TITLE,
                Level::Warning,
                &text,
                cs,
                t(at),
            )
            .unwrap()
        };
        assert!(shown(NOW));
        assert!(!shown("2026-12-19T13:00:00Z"));
        let sent = rec.sent.borrow();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1].0, "agent-meter: Codex");
        assert!(store.get_meta(CODEX_STATE_KEY).unwrap().is_some());
        assert!(store.get_meta(STATE_KEY).unwrap().is_some());
    }

    #[test]
    fn ok_level_records_state_without_a_toast() {
        let store = Store::open_in_memory().unwrap();
        let rec = Recorder::default();
        let f = forecast(1.0, Reach::NoBurn, 10.0);
        assert!(!apply(&store, &rec, Level::Ok, &f, d("2026-12-01"), t(NOW)).unwrap());
        assert!(rec.sent.borrow().is_empty());
        assert!(store.get_meta(STATE_KEY).unwrap().unwrap().contains("ok"));
    }
}
