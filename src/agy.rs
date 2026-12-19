//! Antigravity quota, read from Google's official Antigravity CLI:
//! `agy usage --json` (Antigravity CLI 1.5.22 or newer, signed in).
//!
//! The CLI is only ever run with `usage --json`. Its credentials are never
//! read; the output carries no account details and only limits are stored.

use std::ffi::OsString;
use std::fmt::Display;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration as StdDuration, Instant};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration, NaiveDate, SecondsFormat, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::codex::when;
use crate::forecast::Level;
use crate::status::age;
use crate::store::{Snapshot, Store};

pub const SOURCE: &str = "antigravity";
/// Meta key: display names of the buckets (JSON), from the last good run.
pub const BUCKETS_KEY: &str = "antigravity:buckets";
/// Meta key: "ok", "missing" or "failed" after the last quota check.
pub const QUOTA_STATE_KEY: &str = "antigravity:quota_state";
/// Meta key: when the quota was last read successfully.
pub const CHECKED_KEY: &str = "antigravity:quota_checked";
const TIMEOUT: StdDuration = StdDuration::from_secs(120);
const STALE_AFTER: Duration = Duration::hours(6);
const WARN_PCT: f64 = 80.0;

/// One limit bucket of the CLI's report.
#[derive(Debug, Clone, PartialEq)]
pub struct Bucket {
    pub group: String,
    pub id: String,
    /// Short label: the window ("weekly", "five hour"), else the bucket name.
    pub label: String,
    pub remaining_fraction: f64,
    pub reset_time: Option<DateTime<Utc>>,
}

fn pick<'a>(obj: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .find_map(|k| obj.get(*k))
        .filter(|v| !v.is_null())
}

fn text(obj: &Value, keys: &[&str]) -> Option<String> {
    pick(obj, keys)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn cap(s: &str, n: usize) -> String {
    let mut out: String = s.chars().take(n).collect();
    if s.chars().count() > n {
        out.push('…');
    }
    out
}

/// Parse the JSON printed by `agy usage --json`. Tolerant: groups under
/// `command.data.groups` or at the top level, snake_case or camelCase keys,
/// unknown fields ignored, buckets without a fraction skipped.
pub fn parse_usage(json: &str) -> Result<Vec<Bucket>> {
    let v: Value = serde_json::from_str(json).context("agy usage output is not JSON")?;
    if let Some(status) = v.get("status").and_then(Value::as_str)
        && status != "SUCCESS"
    {
        bail!("agy usage reported status {}", cap(status, 60));
    }
    let groups = v
        .pointer("/command/data/groups")
        .or_else(|| v.get("groups"))
        .and_then(Value::as_array)
        .context("no usage groups in the agy output")?;
    let mut out = Vec::new();
    for g in groups {
        let group = text(g, &["name"]).unwrap_or_else(|| "Antigravity".to_string());
        let Some(buckets) = g.get("buckets").and_then(Value::as_array) else {
            continue;
        };
        for b in buckets {
            let Some(fraction) =
                pick(b, &["remaining_fraction", "remainingFraction"]).and_then(Value::as_f64)
            else {
                continue;
            };
            let name = text(b, &["name"]);
            let Some(id) = text(b, &["id"]).or_else(|| name.clone()) else {
                continue;
            };
            let label = text(b, &["window"])
                .map(|w| w.replace(['_', '-'], " "))
                .or(name)
                .unwrap_or_else(|| id.clone());
            let reset_time = text(b, &["reset_time", "resetTime"])
                .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
                .map(|t| t.with_timezone(&Utc));
            out.push(Bucket {
                group: group.clone(),
                id,
                label,
                remaining_fraction: fraction,
                reset_time,
            });
        }
    }
    Ok(out)
}

/// Where the CLI is: `override_path` (ANTIGRAVITY_CLI_PATH), else `agy` on
/// `path_var`, else `<local_app_data>/agy/bin/agy.exe`.
pub fn find_exe(
    override_path: Option<OsString>,
    path_var: Option<OsString>,
    local_app_data: Option<OsString>,
) -> Option<PathBuf> {
    if let Some(p) = override_path.filter(|p| !p.is_empty()) {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(paths) = path_var {
        for dir in std::env::split_paths(&paths) {
            for name in ["agy.exe", "agy"] {
                let p = dir.join(name);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    let p = PathBuf::from(local_app_data.filter(|d| !d.is_empty())?)
        .join("agy")
        .join("bin")
        .join("agy.exe");
    p.is_file().then_some(p)
}

/// `find_exe` with the real environment.
pub fn locate() -> Option<PathBuf> {
    find_exe(
        std::env::var_os("ANTIGRAVITY_CLI_PATH"),
        std::env::var_os("PATH"),
        if cfg!(windows) {
            std::env::var_os("LOCALAPPDATA")
        } else {
            None
        },
    )
}

/// Runs the CLI and returns its stdout. A trait so tests never spawn it.
pub trait UsageRunner {
    fn run(&self) -> Result<String>;
}

pub struct Agy {
    pub exe: PathBuf,
}

fn drain<R: Read + Send + 'static>(mut r: R) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = r.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    rx
}

impl UsageRunner for Agy {
    fn run(&self) -> Result<String> {
        let mut cmd = Command::new(&self.exe);
        cmd.args(["usage", "--json"])
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = cmd.spawn().context("starting the Antigravity CLI")?;
        let out = drain(child.stdout.take().context("no stdout")?);
        let err = drain(child.stderr.take().context("no stderr")?);
        let started = Instant::now();
        let status = loop {
            if let Some(s) = child.try_wait()? {
                break s;
            }
            if started.elapsed() > TIMEOUT {
                let _ = child.kill();
                let _ = child.wait();
                bail!("agy usage timed out after {} s", TIMEOUT.as_secs());
            }
            std::thread::sleep(StdDuration::from_millis(200));
        };
        let grace = StdDuration::from_secs(5);
        let stdout = out.recv_timeout(grace).unwrap_or_default();
        if !status.success() {
            let stderr =
                String::from_utf8_lossy(&err.recv_timeout(grace).unwrap_or_default()).into_owned();
            let line = stderr.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
            bail!("agy usage failed ({status}): {}", cap(line.trim(), 200));
        }
        Ok(String::from_utf8_lossy(&stdout).into_owned())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum QuotaOutcome {
    /// The CLI is not installed.
    NotAvailable,
    Collected {
        buckets: usize,
        new_snapshots: usize,
    },
}

fn ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BucketMeta {
    id: String,
    group: String,
    label: String,
}

/// Percent used from the remaining fraction, kept within 0..=100.
fn used_pct(fraction: f64) -> f64 {
    ((1.0 - fraction) * 100.0).clamp(0.0, 100.0)
}

/// Snapshots only when a bucket's value or reset time changed.
fn store_buckets(store: &Store, buckets: &[Bucket], now: DateTime<Utc>) -> Result<usize> {
    let observed_at = ts(now);
    let mut added = 0;
    for b in buckets {
        let used = used_pct(b.remaining_fraction);
        let resets_at = b.reset_time.map(ts);
        let prev = store.snapshot_before(SOURCE, &b.id, &observed_at)?;
        let same = prev.is_some_and(|p| p.used_pct == used && p.resets_at == resets_at);
        if !same
            && store.insert_snapshot(
                SOURCE,
                &Snapshot {
                    window: b.id.clone(),
                    observed_at: observed_at.clone(),
                    used_pct: used,
                    resets_at,
                },
            )?
        {
            added += 1;
        }
    }
    let meta: Vec<BucketMeta> = buckets
        .iter()
        .map(|b| BucketMeta {
            id: b.id.clone(),
            group: b.group.clone(),
            label: b.label.clone(),
        })
        .collect();
    store.set_meta(BUCKETS_KEY, &serde_json::to_string(&meta)?)?;
    store.set_meta(CHECKED_KEY, &ts(now))?;
    store.set_meta(QUOTA_STATE_KEY, "ok")?;
    Ok(added)
}

/// Read the quota with `runner` (`None`: the CLI is not installed) and store
/// it. A failure keeps the older snapshots and marks the check as failed.
pub fn collect_quota(
    store: &Store,
    runner: Option<&dyn UsageRunner>,
    now: DateTime<Utc>,
) -> Result<QuotaOutcome> {
    let Some(runner) = runner else {
        store.set_meta(QUOTA_STATE_KEY, "missing")?;
        return Ok(QuotaOutcome::NotAvailable);
    };
    let buckets = runner.run().and_then(|out| parse_usage(&out));
    let buckets = match buckets {
        Ok(b) => b,
        Err(e) => {
            store.set_meta(QUOTA_STATE_KEY, "failed")?;
            return Err(e);
        }
    };
    store.begin()?;
    match store_buckets(store, &buckets, now) {
        Ok(added) => {
            store.commit()?;
            Ok(QuotaOutcome::Collected {
                buckets: buckets.len(),
                new_snapshots: added,
            })
        }
        Err(e) => {
            store.rollback();
            Err(e).context("storing Antigravity quota snapshots")
        }
    }
}

// ---- status and alerts ------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaState {
    Ok,
    NotAvailable,
    Failed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BucketState {
    pub id: String,
    pub group: String,
    pub label: String,
    pub used_pct: f64,
    pub resets_at: Option<DateTime<Utc>>,
}

impl BucketState {
    fn is_reset(&self, now: DateTime<Utc>) -> bool {
        self.resets_at.is_some_and(|r| r <= now)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct QuotaData {
    pub state: QuotaState,
    pub checked: Option<DateTime<Utc>>,
    pub buckets: Vec<BucketState>,
}

/// `None` when the quota was never checked.
pub fn load(store: &Store) -> Result<Option<QuotaData>> {
    let state = match store.get_meta(QUOTA_STATE_KEY)?.as_deref() {
        Some("ok") => QuotaState::Ok,
        Some("missing") => QuotaState::NotAvailable,
        Some("failed") => QuotaState::Failed,
        _ => return Ok(None),
    };
    let meta: Vec<BucketMeta> = store
        .get_meta(BUCKETS_KEY)?
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let mut buckets: Vec<BucketState> = store
        .latest_snapshots(SOURCE)?
        .into_iter()
        .map(|s| {
            let m = meta.iter().find(|m| m.id == s.window);
            BucketState {
                group: m.map_or_else(|| "Antigravity".to_string(), |m| m.group.clone()),
                label: m.map_or_else(|| s.window.clone(), |m| m.label.clone()),
                id: s.window,
                used_pct: s.used_pct,
                resets_at: s.resets_at.and_then(|r| r.parse().ok()),
            }
        })
        .collect();
    buckets.sort_by(|a, b| (&a.group, &a.id).cmp(&(&b.group, &b.id)));
    let checked = store
        .get_meta(CHECKED_KEY)?
        .and_then(|s| s.parse::<DateTime<Utc>>().ok());
    Ok(Some(QuotaData {
        state,
        checked,
        buckets,
    }))
}

impl QuotaData {
    pub fn has_buckets(&self) -> bool {
        !self.buckets.is_empty()
    }
}

/// Warning when a live (not yet reset) bucket is at 80% or more, Critical at 100%.
pub fn level(d: &QuotaData, now: DateTime<Utc>) -> Level {
    let worst = d
        .buckets
        .iter()
        .filter(|b| !b.is_reset(now))
        .map(|b| b.used_pct)
        .fold(0.0, f64::max);
    if worst >= 100.0 {
        Level::Critical
    } else if worst >= WARN_PCT {
        Level::Warning
    } else {
        Level::Ok
    }
}

/// The most used live bucket (the one an alert is about).
fn worst_live(d: &QuotaData, now: DateTime<Utc>) -> Option<&BucketState> {
    d.buckets
        .iter()
        .filter(|b| !b.is_reset(now))
        .max_by(|a, b| a.used_pct.total_cmp(&b.used_pct))
}

/// Identifies the cycle for alert deduplication: the reset day of the worst
/// live bucket, else the given day.
pub fn cycle_start(d: &QuotaData, now: DateTime<Utc>, today: NaiveDate) -> NaiveDate {
    worst_live(d, now)
        .and_then(|b| b.resets_at)
        .map_or(today, |r| r.date_naive())
}

fn entry<Tz: TimeZone>(b: &BucketState, now: DateTime<Utc>, tz: &Tz) -> String
where
    Tz::Offset: Display,
{
    let name = format!("{} {}", b.group, b.label);
    match b.resets_at {
        Some(r) if r <= now => format!("{name} 0% since reset at {}", when(r, now, tz)),
        Some(r) => format!(
            "{name} {:.0}% used (resets {})",
            b.used_pct,
            when(r, now, tz)
        ),
        None => format!("{name} {:.0}% used", b.used_pct),
    }
}

/// The quota lines of `status`, ending with a newline.
pub fn render<Tz: TimeZone>(d: &QuotaData, now: DateTime<Utc>, tz: &Tz) -> String
where
    Tz::Offset: Display,
{
    if d.state == QuotaState::NotAvailable {
        return "Antigravity quota: not available (install the Antigravity CLI)\n".to_string();
    }
    let mut parts: Vec<String> = d.buckets.iter().map(|b| entry(b, now, tz)).collect();
    if parts.is_empty() {
        parts.push(if d.state == QuotaState::Failed {
            "no data".to_string()
        } else {
            "no limits reported".to_string()
        });
    }
    if d.state == QuotaState::Failed {
        parts.push("last check failed".to_string());
    }
    if let Some(c) = d.checked.filter(|c| now - *c > STALE_AFTER) {
        parts.push(format!("last checked {}", age(now - c)));
    }
    let mut out = format!("Antigravity quota: {}\n", parts.join("; "));
    match level(d, now) {
        Level::Critical => out.push_str("CRITICAL: an Antigravity limit is used up.\n"),
        Level::Warning => out.push_str(&format!(
            "WARNING: an Antigravity limit is over {WARN_PCT:.0}% used.\n"
        )),
        Level::Ok => {}
    }
    out
}

/// Toast text for a Warning or Critical level.
pub fn alert_body<Tz: TimeZone>(d: &QuotaData, level: Level, now: DateTime<Utc>, tz: &Tz) -> String
where
    Tz::Offset: Display,
{
    let Some(b) = worst_live(d, now) else {
        return "An Antigravity limit is running low.".to_string();
    };
    let reset = b.resets_at.map_or(String::new(), |r| {
        format!(" (resets {})", r.with_timezone(tz).format("%a %H:%M"))
    });
    if level == Level::Critical {
        format!("{} {} limit used up{reset}.", b.group, b.label)
    } else {
        format!(
            "{} {} limit at {:.0}% used{reset}.",
            b.group, b.label, b.used_pct
        )
    }
}

/// Convenience for the collector: the CLI path found on this machine.
pub fn runner() -> Option<Agy> {
    locate().map(|exe| Agy { exe })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;
    use std::path::Path;

    const FIXTURE: &str = include_str!("../tests/fixtures/agy_usage.json");

    fn t(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn msk() -> FixedOffset {
        FixedOffset::east_opt(3 * 3600).unwrap()
    }

    fn tmp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("agent-meter-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct Fake(Result<String, String>);
    impl UsageRunner for Fake {
        fn run(&self) -> Result<String> {
            self.0.clone().map_err(|e| anyhow::anyhow!(e))
        }
    }

    fn json(remaining: f64, reset: &str) -> String {
        format!(
            r#"{{"status":"SUCCESS","command":{{"data":{{"groups":[{{"name":"Gemini Models","buckets":[
            {{"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly",
              "remaining_fraction":{remaining},"reset_time":"{reset}"}}]}}]}}}}}}"#
        )
    }

    #[test]
    fn parses_the_fixture() {
        let b = parse_usage(FIXTURE).unwrap();
        // The count-only bucket has no fraction and is skipped.
        assert_eq!(b.len(), 2);
        assert_eq!(b[0].group, "Gemini Models");
        assert_eq!(b[0].id, "gemini-weekly");
        assert_eq!(b[0].label, "weekly");
        assert_eq!(b[0].remaining_fraction, 0.76);
        assert_eq!(b[0].reset_time, Some(t("2026-12-21T19:09:11Z")));
        assert_eq!(b[1].label, "five hour");
    }

    #[test]
    fn parses_camel_case_and_top_level_groups() {
        let s = r#"{"groups":[{"name":"G","buckets":[
            {"name":"Daily","remainingFraction":0.1,"resetTime":"2026-12-20T00:00:00Z","extra":1}]}]}"#;
        let b = parse_usage(s).unwrap();
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].id, "Daily");
        assert_eq!(b[0].label, "Daily");
        assert_eq!(b[0].remaining_fraction, 0.1);
        assert!(b[0].reset_time.is_some());
    }

    #[test]
    fn bad_status_and_bad_json_are_errors() {
        let e = parse_usage(r#"{"status":"UNAUTHENTICATED","response":"secret text"}"#)
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("UNAUTHENTICATED") && !e.contains("secret"),
            "{e}"
        );
        assert!(parse_usage("not json").is_err());
        assert!(parse_usage(r#"{"status":"SUCCESS"}"#).is_err());
        assert_eq!(
            parse_usage(r#"{"groups":[]}"#).unwrap(),
            Vec::<Bucket>::new()
        );
    }

    #[test]
    fn finds_the_exe_in_order() {
        let a = tmp("agy-a");
        let b = tmp("agy-b");
        let local = tmp("agy-local");
        std::fs::create_dir_all(local.join("agy").join("bin")).unwrap();
        let fallback = local.join("agy").join("bin").join("agy.exe");
        std::fs::write(&fallback, b"").unwrap();
        let on_path = b.join("agy");
        std::fs::write(&on_path, b"").unwrap();
        let override_exe = a.join("custom");
        std::fs::write(&override_exe, b"").unwrap();
        let path = std::env::join_paths([&a, &b]).unwrap();

        let find = |o: Option<&Path>, p: Option<&OsString>, l: Option<&Path>| {
            find_exe(
                o.map(|x| x.as_os_str().to_owned()),
                p.cloned(),
                l.map(|x| x.as_os_str().to_owned()),
            )
        };
        assert_eq!(
            find(Some(&override_exe), Some(&path), Some(&local)),
            Some(override_exe.clone())
        );
        // A bad override falls through to PATH, then to the default folder.
        let bad = a.join("nope");
        assert_eq!(
            find(Some(&bad), Some(&path), Some(&local)),
            Some(on_path.clone())
        );
        assert_eq!(find(None, None, Some(&local)), Some(fallback));
        assert_eq!(find(None, None, None), None);
        for d in [a, b, local] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn collect_stores_on_change_only_and_survives_failures() {
        let store = Store::open_in_memory().unwrap();
        let ok = Fake(Ok(json(0.76, "2026-12-21T19:09:11Z")));
        let n = |s: &str| t(s);

        let out = collect_quota(&store, Some(&ok), n("2026-12-19T10:00:00Z")).unwrap();
        assert_eq!(
            out,
            QuotaOutcome::Collected {
                buckets: 1,
                new_snapshots: 1
            }
        );
        // Same values later: nothing new, but the check time moves.
        let out = collect_quota(&store, Some(&ok), n("2026-12-19T11:00:00Z")).unwrap();
        assert_eq!(
            out,
            QuotaOutcome::Collected {
                buckets: 1,
                new_snapshots: 0
            }
        );
        assert_eq!(store.snapshot_count(SOURCE).unwrap(), 1);
        let changed = Fake(Ok(json(0.5, "2026-12-21T19:09:11Z")));
        collect_quota(&store, Some(&changed), n("2026-12-19T12:00:00Z")).unwrap();
        assert_eq!(store.snapshot_count(SOURCE).unwrap(), 2);

        let q = load(&store).unwrap().unwrap();
        assert_eq!(q.state, QuotaState::Ok);
        assert_eq!(q.checked, Some(n("2026-12-19T12:00:00Z")));
        assert_eq!(q.buckets[0].used_pct, 50.0);
        assert_eq!(q.buckets[0].group, "Gemini Models");

        // A failure keeps the old numbers and says so.
        let bad = Fake(Err("agy usage failed".into()));
        assert!(collect_quota(&store, Some(&bad), n("2026-12-19T13:00:00Z")).is_err());
        let q = load(&store).unwrap().unwrap();
        assert_eq!(q.state, QuotaState::Failed);
        assert_eq!(q.buckets.len(), 1);
        let text = render(&q, n("2026-12-19T13:00:00Z"), &Utc);
        assert!(text.contains("last check failed"), "{text}");
    }

    #[test]
    fn missing_cli_is_an_outcome() {
        let store = Store::open_in_memory().unwrap();
        assert!(load(&store).unwrap().is_none());
        let out = collect_quota(&store, None, t("2026-12-19T10:00:00Z")).unwrap();
        assert_eq!(out, QuotaOutcome::NotAvailable);
        let q = load(&store).unwrap().unwrap();
        assert_eq!(
            render(&q, t("2026-12-19T10:00:00Z"), &Utc),
            "Antigravity quota: not available (install the Antigravity CLI)\n"
        );
        assert_eq!(level(&q, t("2026-12-19T10:00:00Z")), Level::Ok);
    }

    fn data(used: f64, resets: &str) -> QuotaData {
        QuotaData {
            state: QuotaState::Ok,
            checked: Some(t("2026-12-19T17:00:00Z")),
            buckets: vec![BucketState {
                id: "gemini-weekly".into(),
                group: "Gemini Models".into(),
                label: "weekly".into(),
                used_pct: used,
                resets_at: Some(t(resets)),
            }],
        }
    }

    #[test]
    fn renders_levels_and_local_times() {
        let now = t("2026-12-19T18:00:00Z");
        let d = data(24.0, "2026-12-21T21:09:00Z");
        assert_eq!(
            render(&d, now, &msk()),
            "Antigravity quota: Gemini Models weekly 24% used (resets 2026-12-22 00:09)\n"
        );
        assert_eq!(level(&d, now), Level::Ok);

        let d = data(84.0, "2026-12-21T21:09:00Z");
        assert_eq!(level(&d, now), Level::Warning);
        assert!(render(&d, now, &msk()).contains("WARNING"));
        assert_eq!(
            alert_body(&d, Level::Warning, now, &msk()),
            "Gemini Models weekly limit at 84% used (resets Tue 00:09)."
        );
        let d = data(100.0, "2026-12-21T21:09:00Z");
        assert_eq!(level(&d, now), Level::Critical);
        assert!(render(&d, now, &msk()).contains("CRITICAL"));
        assert!(alert_body(&d, Level::Critical, now, &msk()).contains("used up"));
    }

    #[test]
    fn reset_buckets_do_not_alert_and_stale_data_is_marked() {
        let now = t("2026-12-19T18:00:00Z");
        let d = data(95.0, "2026-12-19T12:00:00Z");
        assert_eq!(level(&d, now), Level::Ok);
        let s = render(&d, now, &Utc);
        assert!(s.contains("0% since reset at 12:00"), "{s}");
        assert!(!s.contains("WARNING"));

        let mut d = data(10.0, "2026-12-21T21:09:00Z");
        d.checked = Some(t("2026-12-19T10:00:00Z"));
        assert!(render(&d, now, &Utc).contains("last checked 8 h ago"));
    }

    #[test]
    fn cycle_changes_with_the_reset_day() {
        let now = t("2026-12-19T18:00:00Z");
        let today: NaiveDate = "2026-12-19".parse().unwrap();
        let d = data(90.0, "2026-12-21T21:09:00Z");
        assert_eq!(cycle_start(&d, now, today), "2026-12-21".parse().unwrap());
        let d = data(90.0, "2026-12-19T12:00:00Z");
        assert_eq!(cycle_start(&d, now, today), today);
    }
}
