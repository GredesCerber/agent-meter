//! Claude Code plan limits, read from the official `/usage` command:
//! `claude -p /usage --output-format json ...`.
//!
//! `/usage` is a local slash command: the CLI answers it itself, with no model
//! call, so it costs no tokens. That is checked on every run (the cost guard):
//! if the reply ever reports a cost or a model turn, or stops carrying usage
//! lines, the source disables itself and says so instead of spending money.
//!
//! Only the window lines (`Current session`, `Current week (...)`) are read.
//! Everything after them, including the "what is contributing to your usage"
//! section, is ignored and never stored or printed.

use std::path::PathBuf;
use std::time::Duration as StdDuration;

use anyhow::{Context, Result, bail};
use jiff::civil::{Date, Time};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::alert::{self, Cycle};
use crate::codex::WindowObs;
use crate::forecast::Level;
use crate::jsonl;
use crate::notify::Notifier;
use crate::proc;
use crate::status::age;
use crate::store::Store;
use crate::time;

pub const SOURCE: &str = "claude";
/// Meta key: JSON `Disabled`, present while the source is switched off.
pub const DISABLED_KEY: &str = "claude:disabled";
/// Meta key: when `/usage` was last read successfully.
pub const CHECKED_KEY: &str = "claude:checked";
/// Environment variable overriding the location of the Claude Code CLI.
pub const PATH_ENV: &str = "AGENT_METER_CLAUDE_PATH";
/// Shown by `status` when nothing has been collected yet.
pub const NO_DATA: &str = "Claude Code: no data yet (run `agent-meter collect --source claude`)";
pub const FIVE_HOURS: &str = "5h";
pub const SEVEN_DAYS: &str = "7d";
pub const FABLE_WEEK: &str = "7d-fable";
/// The exact arguments of every call. No `--bare` (it would skip the login);
/// `--tools ""` removes every tool and `--strict-mcp-config` every MCP server,
/// so that even a mistaken model turn could not act on anything.
pub const ARGS: [&str; 10] = [
    "-p",
    "/usage",
    "--output-format",
    "json",
    "--no-session-persistence",
    "--strict-mcp-config",
    "--model",
    "haiku",
    "--tools",
    "",
];
const TIMEOUT: StdDuration = StdDuration::from_secs(60);
/// An observation older than this is reported as "last seen".
const STALE_AFTER: SignedDuration = SignedDuration::from_hours(6);
const WEEK: SignedDuration = SignedDuration::from_hours(168);
const WARN_PCT: f64 = 80.0;
const FABLE_WARN_PCT: f64 = 90.0;

// ---- parsing ----------------------------------------------------------

/// What one `/usage` reply says.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Windows(Vec<WindowObs>),
    /// The cost guard tripped: the reason source must be disabled.
    Violation(String),
}

fn cap(s: &str, n: usize) -> String {
    let mut out: String = s.chars().take(n).collect();
    if s.chars().count() > n {
        out.push('…');
    }
    out
}

/// Lowercase letters and digits joined by single dashes.
fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_string()
}

fn window_len(window: &str) -> SignedDuration {
    if window == FIVE_HOURS {
        SignedDuration::from_hours(5)
    } else {
        WEEK
    }
}

/// The window a line is about and the text after its name, or `None` when
/// the line is not a `Current session` / `Current week (...)` line.
fn header(line: &str) -> Option<(String, &str)> {
    const SESSION: &str = "current session";
    const WEEK: &str = "current week";
    let lower = line.to_ascii_lowercase();
    // The prefixes are ASCII, so slicing after them is on a char boundary.
    if lower.starts_with(SESSION) {
        return Some((FIVE_HOURS.to_string(), &line[SESSION.len()..]));
    }
    if !lower.starts_with(WEEK) {
        return None;
    }
    let rest = line[WEEK.len()..].trim_start();
    if let Some(inner) = rest.strip_prefix('(')
        && let Some(end) = inner.find(')')
    {
        let name = slug(&inner[..end]);
        let window = if name.is_empty() || name == "all-models" {
            SEVEN_DAYS.to_string()
        } else {
            format!("{SEVEN_DAYS}-{name}")
        };
        return Some((window, &inner[end + 1..]));
    }
    Some((SEVEN_DAYS.to_string(), rest))
}

/// The number in front of the first `%`.
fn percent(text: &str) -> Option<(f64, usize)> {
    let at = text.find('%')?;
    let digits: String = text[..at]
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let value: f64 = digits.parse().ok()?;
    (value.is_finite() && value >= 0.0).then_some((value, at + 1))
}

/// Parse the reply text of `/usage` into windows. Reset times are local time;
/// one that is not within the window's length from `now` is dropped.
pub fn parse_windows(text: &str, now: Timestamp, tz: &TimeZone) -> Vec<WindowObs> {
    let mut out: Vec<WindowObs> = Vec::new();
    for line in text.lines() {
        let line = line
            .trim()
            .trim_start_matches(|c: char| !c.is_alphanumeric());
        // Everything after the limits is not ours to read.
        if line.to_ascii_lowercase().contains("contributing") {
            break;
        }
        let Some((window, rest)) = header(line) else {
            continue;
        };
        let Some((used_pct, after)) = percent(rest) else {
            continue;
        };
        if out.iter().any(|w| w.window == window) {
            continue;
        }
        let tail = &rest[after..];
        let resets_at = tail
            .to_ascii_lowercase()
            .find("resets")
            .and_then(|i| parse_reset(&tail[i + "resets".len()..], now, tz, window_len(&window)));
        out.push(WindowObs {
            window,
            used_pct,
            resets_at,
        });
    }
    out
}

fn month_number(token: &str) -> Option<u32> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let lower = token.trim_end_matches('.').to_ascii_lowercase();
    if lower.len() < 3 || !lower.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    MONTHS
        .iter()
        .position(|m| lower.starts_with(m))
        .map(|i| i as u32 + 1)
}

/// "5:20am", "9pm", "17:30" to (hour, minute).
fn clock(token: &str) -> Option<(u32, u32)> {
    let lower = token.to_ascii_lowercase();
    let (body, meridiem) = match lower.strip_suffix("am") {
        Some(b) => (b, Some(false)),
        None => match lower.strip_suffix("pm") {
            Some(b) => (b, Some(true)),
            None => (lower.as_str(), None),
        },
    };
    if meridiem.is_none() && !body.contains(':') {
        return None;
    }
    let (h, m) = match body.split_once(':') {
        Some((h, m)) => (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?),
        None => (body.parse::<u32>().ok()?, 0),
    };
    if m > 59 {
        return None;
    }
    let hour = match meridiem {
        Some(pm) => {
            if !(1..=12).contains(&h) {
                return None;
            }
            (h % 12) + if pm { 12 } else { 0 }
        }
        None if h < 24 => h,
        None => return None,
    };
    Some((hour, m))
}

/// "Dec 24, 9pm (Asia/Qyzylorda)" as a time: local time, the year is the
/// nearest future one, and the result must lie within `max` from `now`. A
/// local time that a DST change skips moves forward by the gap; one that
/// happens twice is the first of the two.
fn parse_reset(
    text: &str,
    now: Timestamp,
    tz: &TimeZone,
    max: SignedDuration,
) -> Option<Timestamp> {
    let text = text.split('(').next().unwrap_or("");
    let mut tokens: Vec<String> = Vec::new();
    for t in text.split(|c: char| c.is_whitespace() || c == ',') {
        let t = t.trim_matches(|c: char| !c.is_alphanumeric() && c != ':');
        if t.is_empty() {
            continue;
        }
        if matches!(t.to_ascii_lowercase().as_str(), "am" | "pm")
            && let Some(prev) = tokens.last_mut()
        {
            prev.push_str(t);
        } else {
            tokens.push(t.to_string());
        }
    }
    let (hour, minute) = tokens.iter().find_map(|t| clock(t))?;
    let month = tokens.iter().find_map(|t| month_number(t));
    let day = tokens
        .iter()
        .find(|t| t.chars().all(|c| c.is_ascii_digit()))
        .and_then(|t| t.parse::<u32>().ok());
    let time_of_day = Time::new(i8::try_from(hour).ok()?, i8::try_from(minute).ok()?, 0, 0).ok()?;
    // jiff's default ("compatible") disambiguation.
    let resolve =
        |date: Date| -> Option<Timestamp> { tz.to_timestamp(date.to_datetime(time_of_day)).ok() };
    let at = match (month, day) {
        (Some(month), Some(day)) => {
            let year = time::local_date(now, tz).year();
            (year..=year + 1)
                .filter_map(|y| {
                    Date::new(y, i8::try_from(month).ok()?, i8::try_from(day).ok()?).ok()
                })
                .filter_map(resolve)
                .find(|t| *t > now)?
        }
        (None, None) => {
            let today = time::local_date(now, tz);
            [today, today.tomorrow().ok()?]
                .into_iter()
                .filter_map(resolve)
                .find(|t| *t > now)?
        }
        _ => return None,
    };
    (at > now && at.duration_since(now) <= max).then_some(at)
}

/// Parse the JSON `claude -p /usage --output-format json` prints. Errors are
/// ordinary failures; a `Reply::Violation` means the cost guard tripped.
pub fn parse_reply(json: &str, now: Timestamp, tz: &TimeZone) -> Result<Reply> {
    let json = json.trim();
    let v: Value = serde_json::from_str(json)
        .or_else(|first| {
            // Tolerate a warning printed around the JSON object.
            match (json.find('{'), json.rfind('}')) {
                (Some(a), Some(b)) if a < b => serde_json::from_str(&json[a..=b]),
                _ => Err(first),
            }
        })
        .context("claude /usage output is not JSON")?;
    if v.get("type").and_then(Value::as_str) != Some("result") {
        bail!("claude /usage output is not a result");
    }
    let cost = v
        .get("total_cost_usd")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if cost > 0.0 {
        return Ok(Reply::Violation(format!(
            "the reply reports a cost of ${cost:.4}"
        )));
    }
    let turns = v.get("num_turns").and_then(Value::as_f64).unwrap_or(0.0);
    if turns > 0.0 {
        return Ok(Reply::Violation(format!(
            "the reply reports {turns:.0} model turn(s)"
        )));
    }
    if v.get("is_error").and_then(Value::as_bool) == Some(true) {
        let subtype = v
            .get("subtype")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        bail!("claude /usage reported an error ({})", cap(subtype, 60));
    }
    let text = v.get("result").and_then(Value::as_str).unwrap_or("");
    let windows = parse_windows(text, now, tz);
    if windows.is_empty() {
        return Ok(Reply::Violation("the reply has no usage lines".to_string()));
    }
    Ok(Reply::Windows(windows))
}

// ---- running the CLI --------------------------------------------------

/// `$AGENT_METER_CLAUDE_PATH`, else `claude` on `PATH`, else `~/.local/bin`.
pub fn locate() -> Option<PathBuf> {
    proc::find_exe(
        "claude",
        std::env::var_os(PATH_ENV),
        std::env::var_os("PATH"),
        &proc::home_local_bin(),
    )
}

/// `~/.agent-meter`: the data folder, also the working directory of the
/// calls, so that no project's settings or memory files are loaded.
pub fn data_dir() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|d| d.home_dir().join(".agent-meter"))
}

/// Runs `/usage` and returns the JSON it printed. A trait so tests never spawn it.
pub trait UsageRunner {
    fn run(&self) -> Result<String>;
}

pub struct Claude {
    pub exe: PathBuf,
    pub cwd: PathBuf,
}

impl UsageRunner for Claude {
    fn run(&self) -> Result<String> {
        std::fs::create_dir_all(&self.cwd)
            .with_context(|| format!("creating {}", self.cwd.display()))?;
        let mut cmd = proc::command(&self.exe);
        cmd.args(ARGS).current_dir(&self.cwd);
        let out = proc::run_capture(cmd, TIMEOUT, "claude /usage")?;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        // A non-zero exit with a JSON reply is still parsed (it says why).
        if !out.status.success() && !stdout.trim_start().starts_with('{') {
            bail!(
                "claude /usage failed ({}): {}",
                out.status,
                proc::first_line(&out.stderr, 200)
            );
        }
        Ok(stdout)
    }
}

/// The CLI found on this machine, with the data folder as working directory.
pub fn runner() -> Option<Claude> {
    Some(Claude {
        exe: locate()?,
        cwd: data_dir()?,
    })
}

// ---- collecting -------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Disabled {
    pub reason: String,
    #[serde(with = "time::stored")]
    pub at: Timestamp,
}

pub fn disabled(store: &Store) -> Result<Option<Disabled>> {
    Ok(store
        .get_meta(DISABLED_KEY)?
        .and_then(|s| serde_json::from_str(&s).ok()))
}

/// Clear the cost-guard switch. Returns whether the source was disabled.
pub fn enable(store: &Store) -> Result<bool> {
    store.delete_meta(DISABLED_KEY)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Switched off earlier by the cost guard; nothing was run.
    Skipped(String),
    /// The cost guard tripped on this run.
    Disabled(String),
    Collected {
        windows: usize,
        new_snapshots: usize,
    },
}

/// Toast text of the one-time "stopped" notice.
pub fn disabled_text(reason: &str) -> String {
    format!(
        "agent-meter stopped calling Claude /usage: {reason}. \
         Re-enable with `agent-meter enable claude`."
    )
}

/// Run `/usage`, store the windows (a snapshot only when one changed) and
/// apply the cost guard. A failed run stores nothing and returns the error.
pub fn collect(
    store: &Store,
    runner: &dyn UsageRunner,
    notifier: &dyn Notifier,
    now: Timestamp,
    tz: &TimeZone,
) -> Result<Outcome> {
    if let Some(d) = disabled(store)? {
        return Ok(Outcome::Skipped(d.reason));
    }
    let reply = runner.run().and_then(|json| parse_reply(&json, now, tz))?;
    let windows = match reply {
        Reply::Violation(reason) => {
            let state = Disabled {
                reason: reason.clone(),
                at: now,
            };
            store.set_meta(DISABLED_KEY, &serde_json::to_string(&state)?)?;
            if let Err(e) = notifier.notify(alert::CLAUDE_TITLE, &disabled_text(&reason)) {
                eprintln!("agent-meter: warning: could not show notification: {e:#}");
            }
            return Ok(Outcome::Disabled(reason));
        }
        Reply::Windows(w) => w,
    };
    store.begin()?;
    let stored = (|| -> Result<usize> {
        let mut added = 0;
        for w in &windows {
            if jsonl::store_if_changed(store, SOURCE, &w.window, now, w.used_pct, w.resets_at)? {
                added += 1;
            }
        }
        store.set_meta(CHECKED_KEY, &time::millis(now))?;
        Ok(added)
    })();
    match stored {
        Ok(added) => {
            store.commit()?;
            Ok(Outcome::Collected {
                windows: windows.len(),
                new_snapshots: added,
            })
        }
        Err(e) => {
            store.rollback();
            Err(e).context("storing Claude Code limit snapshots")
        }
    }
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

/// The latest known state of the Claude Code limits.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeData {
    /// When `/usage` was last read.
    pub last_seen: Option<Timestamp>,
    pub windows: Vec<WindowState>,
    pub disabled: Option<Disabled>,
}

fn order(window: &str) -> (u8, String) {
    let rank = match window {
        FIVE_HOURS => 0,
        SEVEN_DAYS => 1,
        _ => 2,
    };
    (rank, window.to_string())
}

/// `None` when nothing was collected and the source is not disabled.
pub fn load(store: &Store) -> Result<Option<ClaudeData>> {
    let mut windows: Vec<WindowState> = Vec::new();
    let mut newest: Option<Timestamp> = None;
    for s in store.latest_snapshots(SOURCE)? {
        if let Some(t) = time::parse_stored(&s.observed_at) {
            newest = newest.max(Some(t));
        }
        windows.push(WindowState {
            window: s.window,
            used_pct: s.used_pct,
            resets_at: s.resets_at.and_then(|r| time::parse_stored(&r)),
        });
    }
    let disabled = disabled(store)?;
    if windows.is_empty() && disabled.is_none() {
        return Ok(None);
    }
    windows.sort_by_key(|w| order(&w.window));
    let checked = store
        .get_meta(CHECKED_KEY)?
        .and_then(|s| time::parse_stored(&s));
    Ok(Some(ClaudeData {
        last_seen: checked.max(newest),
        windows,
        disabled,
    }))
}

impl ClaudeData {
    /// The percentage still describes the current window: before its reset
    /// time, or, when that is unknown, read within the window's length.
    fn is_live(&self, w: &WindowState, now: Timestamp) -> bool {
        match w.resets_at {
            Some(r) => r > now,
            None => self
                .last_seen
                .is_some_and(|s| now.duration_since(s) < window_len(&w.window)),
        }
    }

    fn live(&self, now: Timestamp) -> impl Iterator<Item = &WindowState> {
        self.windows.iter().filter(move |w| self.is_live(w, now))
    }

    /// The window a Warning is about: the all-models week at 80%, else the
    /// Fable week at 90%.
    fn warning_window(&self, now: Timestamp) -> Option<&WindowState> {
        self.live(now)
            .find(|w| w.window == SEVEN_DAYS && w.used_pct >= WARN_PCT)
            .or_else(|| {
                self.live(now)
                    .find(|w| w.window == FABLE_WEEK && w.used_pct >= FABLE_WARN_PCT)
            })
    }
}

/// Warning when the live all-models week is at 80% or more (or the Fable week
/// at 90%); Critical when any live window is at 100%. The 5-hour window alone
/// never gives a Warning. A disabled source has no level.
pub fn level(d: &ClaudeData, now: Timestamp) -> Level {
    if d.disabled.is_some() {
        Level::Ok
    } else if d.live(now).any(|w| w.used_pct >= 100.0) {
        Level::Critical
    } else if d.warning_window(now).is_some() {
        Level::Warning
    } else {
        Level::Ok
    }
}

/// Identifies the weekly cycle for alert deduplication: the start of the
/// current 7-day window (reset time minus 7 days), else the given day.
pub fn cycle_start(d: &ClaudeData, today: Date) -> Cycle {
    d.windows
        .iter()
        .find(|w| w.window == SEVEN_DAYS)
        .and_then(|w| w.resets_at)
        .and_then(|r| r.checked_sub(WEEK).ok())
        .map_or(today.into(), Cycle::starting)
}

/// "session", "week", "Fable week" for the status line.
fn short_label(window: &str) -> String {
    match window {
        FIVE_HOURS => "session".to_string(),
        SEVEN_DAYS => "week".to_string(),
        other => long_label(other),
    }
}

/// "5-hour", "7-day", "Fable week" for toasts.
fn label(window: &str) -> String {
    match window {
        FIVE_HOURS => "5-hour".to_string(),
        SEVEN_DAYS => "7-day".to_string(),
        other => long_label(other),
    }
}

fn long_label(window: &str) -> String {
    match window.strip_prefix("7d-") {
        Some(name) => {
            let mut words = name.replace('-', " ");
            if let Some(first) = words.get(..1) {
                words = first.to_uppercase() + &words[1..];
            }
            format!("{words} week")
        }
        None => window.to_string(),
    }
}

/// A reset time: the clock today, "Dec 24 21:00" on another day.
fn when_short(t: Timestamp, now: Timestamp, tz: &TimeZone) -> String {
    if time::local_date(t, tz) == time::local_date(now, tz) {
        time::clock(t, tz)
    } else {
        time::month_day_clock(t, tz)
    }
}

fn window_text(w: &WindowState, now: Timestamp, tz: &TimeZone, show_reset: bool) -> String {
    let name = short_label(&w.window);
    match w.resets_at {
        Some(r) if w.is_reset(now) => {
            format!("{name} 0% since reset at {}", when_short(r, now, tz))
        }
        Some(r) if show_reset => format!(
            "{name} {:.0}% (resets {})",
            w.used_pct,
            when_short(r, now, tz)
        ),
        _ => format!("{name} {:.0}%", w.used_pct),
    }
}

/// The Claude Code block of `status`, ending with a newline.
pub fn render(d: &ClaudeData, now: Timestamp, tz: &TimeZone) -> String {
    if let Some(off) = &d.disabled {
        return format!(
            "Claude Code: disabled ({}); re-enable with `agent-meter enable claude`\n",
            off.reason
        );
    }
    let week_reset = d
        .windows
        .iter()
        .find(|w| w.window == SEVEN_DAYS)
        .and_then(|w| w.resets_at);
    let windows: Vec<String> = d
        .windows
        .iter()
        .map(|w| {
            // Other weekly windows usually reset with the main week: say it once.
            let repeats = w.window != SEVEN_DAYS
                && w.window.starts_with("7d-")
                && w.resets_at.is_some()
                && w.resets_at == week_reset;
            window_text(w, now, tz, !repeats)
        })
        .collect();
    let mut line = format!("Claude Code: {}", windows.join(", "));
    if let Some(seen) = d.last_seen.filter(|s| now.duration_since(*s) > STALE_AFTER) {
        line.push_str(&format!(", last seen {}", age(now.duration_since(seen))));
    }
    line.push('\n');
    match level(d, now) {
        Level::Critical => line.push_str("CRITICAL: a Claude Code limit is used up.\n"),
        Level::Warning => {
            let name = d
                .warning_window(now)
                .map_or_else(String::new, |w| label(&w.window));
            let pct = d.warning_window(now).map_or(WARN_PCT, |w| {
                if w.window == FABLE_WEEK {
                    FABLE_WARN_PCT
                } else {
                    WARN_PCT
                }
            });
            line.push_str(&format!(
                "WARNING: the {name} Claude Code window is over {pct:.0}% used.\n"
            ));
        }
        Level::Ok => {}
    }
    line
}

/// Toast text for a Warning or Critical level.
pub fn alert_body(d: &ClaudeData, level: Level, now: Timestamp, tz: &TimeZone) -> String {
    let reset = |w: &WindowState| {
        w.resets_at.map_or(String::new(), |r| {
            format!(" (resets {})", time::weekday_clock(r, tz))
        })
    };
    if level == Level::Critical {
        return match d.live(now).find(|w| w.used_pct >= 100.0) {
            Some(w) => format!(
                "{} limit reached at {:.0}%{}.",
                label(&w.window),
                w.used_pct,
                reset(w)
            ),
            None => "Claude Code limit reached.".to_string(),
        };
    }
    match d.warning_window(now) {
        Some(w) => format!(
            "{} limit at {:.0}%{}.",
            label(&w.window),
            w.used_pct,
            reset(w)
        ),
        None => "7-day limit is running low.".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::tz::offset;
    use std::cell::RefCell;

    const FIXTURE: &str = include_str!("../tests/fixtures/claude_usage.json");

    fn t(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    /// Asia/Qyzylorda, UTC+5.
    fn kzt() -> TimeZone {
        TimeZone::fixed(offset(5))
    }

    /// 2026-12-20 04:00 local.
    const NOW: &str = "2026-12-19T23:00:00Z";

    #[test]
    fn args_are_the_expected_safe_set() {
        assert_eq!(ARGS[..2], ["-p", "/usage"]);
        assert!(ARGS.contains(&"--no-session-persistence"));
        assert!(ARGS.contains(&"--strict-mcp-config"));
        assert!(!ARGS.contains(&"--bare"));
        let tools = ARGS.iter().position(|a| *a == "--tools").unwrap();
        assert_eq!(ARGS[tools + 1], "", "all tools disabled");
        let model = ARGS.iter().position(|a| *a == "--model").unwrap();
        assert_eq!(ARGS[model + 1], "haiku");
    }

    #[test]
    fn parses_the_fixture() {
        let r = parse_reply(FIXTURE, t(NOW), &kzt()).unwrap();
        let Reply::Windows(w) = r else {
            panic!("expected windows");
        };
        assert_eq!(w.len(), 3, "the contributors section is ignored: {w:?}");
        assert_eq!(w[0].window, "5h");
        assert_eq!(w[0].used_pct, 35.0);
        assert_eq!(w[0].resets_at, Some(t("2026-12-20T00:20:00Z")));
        assert_eq!(w[1].window, "7d");
        assert_eq!(w[1].used_pct, 46.0);
        assert_eq!(w[1].resets_at, Some(t("2026-12-24T16:00:00Z")));
        assert_eq!(w[2].window, "7d-fable");
        assert_eq!(w[2].used_pct, 12.0);
        assert_eq!(w[2].resets_at, Some(t("2026-12-24T16:00:00Z")));
    }

    #[test]
    fn tolerates_separators_spacing_and_other_weekly_windows() {
        let text = "  Current session:  7.5% used  -  resets 8am (Asia/Qyzylorda)\n\
                    * Current week (Sonnet 4.5): 90% used - resets Dec 22, 11:30pm\n\
                    Current week (all models): 100% used\n\
                    Current week (all models): 5% used\n\
                    Some other line: 99% used\n";
        let w = parse_windows(text, t(NOW), &kzt());
        assert_eq!(w.len(), 3, "{w:?}");
        assert_eq!(w[0].used_pct, 7.5);
        // 8am local is later today (04:00 local now).
        assert_eq!(w[0].resets_at, Some(t("2026-12-20T03:00:00Z")));
        assert_eq!(w[1].window, "7d-sonnet-4-5");
        assert_eq!(w[1].resets_at, Some(t("2026-12-22T18:30:00Z")));
        // No reset is fine; the first line of a repeated window wins.
        assert_eq!(w[2].window, "7d");
        assert_eq!(w[2].used_pct, 100.0);
        assert_eq!(w[2].resets_at, None);
    }

    #[test]
    fn lines_without_a_percentage_are_skipped() {
        let w = parse_windows("Current session: resets 5am\n", t(NOW), &kzt());
        assert!(w.is_empty());
    }

    #[test]
    fn reset_times_outside_the_window_are_dropped() {
        let now = t(NOW);
        // The 5h window cannot reset in two days; the week cannot reset in 8.
        let w = parse_windows(
            "Current session: 10% used · resets Dec 22, 5am\n\
             Current week (all models): 10% used · resets Dec 28, 5am\n\
             Current week (Fable): 10% used · resets Dec 25, 5am\n",
            now,
            &kzt(),
        );
        assert_eq!(w[0].resets_at, None);
        assert_eq!(w[1].resets_at, None);
        assert_eq!(w[2].resets_at, Some(t("2026-12-25T00:00:00Z")));
    }

    #[test]
    fn reset_times_around_a_dst_change() {
        let berlin = TimeZone::get("Europe/Berlin").unwrap();
        let reset = |now: &str, when: &str| {
            let line = format!("Current session: 10% used · resets {when}\n");
            parse_windows(&line, t(now), &berlin)[0].resets_at
        };
        // 02:30 is skipped on 2027-03-28: it moves forward to 03:30 (+02:00).
        for when in ["Mar 28, 2:30am", "2:30am"] {
            assert_eq!(
                reset("2027-03-27T23:00:00Z", when),
                Some(t("2027-03-28T01:30:00Z")),
                "{when}"
            );
        }
        // 02:30 happens twice on 2027-10-31: the first one (+02:00) is meant.
        assert_eq!(
            reset("2027-10-30T23:00:00Z", "Oct 31, 2:30am"),
            Some(t("2027-10-31T00:30:00Z"))
        );
    }

    #[test]
    fn the_year_is_the_nearest_future_one() {
        let now = t("2026-12-30T12:00:00Z");
        let w = parse_windows(
            "Current week (all models): 50% used · resets Jan 2, 9pm (Asia/Qyzylorda)\n",
            now,
            &kzt(),
        );
        assert_eq!(w[0].resets_at, Some(t("2027-01-02T16:00:00Z")));
    }

    #[test]
    fn clock_forms() {
        assert_eq!(clock("5:20am"), Some((5, 20)));
        assert_eq!(clock("9PM"), Some((21, 0)));
        assert_eq!(clock("12am"), Some((0, 0)));
        assert_eq!(clock("12:30pm"), Some((12, 30)));
        assert_eq!(clock("17:30"), Some((17, 30)));
        assert_eq!(clock("13pm"), None);
        assert_eq!(clock("24"), None);
        assert_eq!(clock("Dec"), None);
    }

    #[test]
    fn cost_guard_trips_on_cost_turns_or_missing_lines() {
        let base = |extra: &str, text: &str| {
            format!(r#"{{"type":"result","is_error":false{extra},"result":"{text}"}}"#)
        };
        let lines = "Current session: 10% used";
        let violation = |json: String| match parse_reply(&json, t(NOW), &kzt()).unwrap() {
            Reply::Violation(r) => r,
            other => panic!("expected a violation, got {other:?}"),
        };
        assert!(violation(base(r#","total_cost_usd":0.0004"#, lines)).contains("cost"));
        assert!(violation(base(r#","num_turns":1"#, lines)).contains("turn"));
        // Cost is checked even on an error reply: money was spent.
        let spent = r#"{"type":"result","is_error":true,"total_cost_usd":0.1,"result":"x"}"#;
        assert!(violation(spent.to_string()).contains("cost"));
        assert!(violation(base("", "Hello there")).contains("no usage lines"));
        // Zero cost and zero turns are fine.
        let ok = base(r#","total_cost_usd":0,"num_turns":0"#, lines);
        assert!(matches!(
            parse_reply(&ok, t(NOW), &kzt()).unwrap(),
            Reply::Windows(_)
        ));
    }

    #[test]
    fn errors_are_ordinary_failures() {
        let now = t(NOW);
        let err = |s: &str| parse_reply(s, now, &kzt()).unwrap_err().to_string();
        assert!(err("not json").contains("not JSON"));
        assert!(err(r#"{"type":"system"}"#).contains("not a result"));
        let e = err(
            r#"{"type":"result","is_error":true,"subtype":"error_during_execution","result":"secret"}"#,
        );
        assert!(
            e.contains("error_during_execution") && !e.contains("secret"),
            "{e}"
        );
        // A warning around the object is tolerated.
        let wrapped = format!("warning: something\n{FIXTURE}\n");
        assert!(matches!(
            parse_reply(&wrapped, now, &kzt()).unwrap(),
            Reply::Windows(_)
        ));
    }

    struct Fake(Result<String, String>);
    impl UsageRunner for Fake {
        fn run(&self) -> Result<String> {
            self.0.clone().map_err(|e| anyhow::anyhow!(e))
        }
    }

    #[derive(Default)]
    struct Recorder(RefCell<Vec<(String, String)>>);
    impl Notifier for Recorder {
        fn notify(&self, title: &str, body: &str) -> Result<()> {
            self.0.borrow_mut().push((title.into(), body.into()));
            Ok(())
        }
    }

    fn usage_json(seven: u32) -> String {
        format!(
            r#"{{"type":"result","is_error":false,"num_turns":0,"total_cost_usd":0,"result":"Current session: 35% used · resets Dec 20, 5:20am (Asia/Qyzylorda)\nCurrent week (all models): {seven}% used · resets Dec 24, 9pm (Asia/Qyzylorda)"}}"#
        )
    }

    #[test]
    fn collect_stores_on_change_only() {
        let store = Store::open_in_memory().unwrap();
        let rec = Recorder::default();
        let tz = kzt();
        let go =
            |json: String, at: &str| collect(&store, &Fake(Ok(json)), &rec, t(at), &tz).unwrap();
        assert_eq!(
            go(usage_json(46), "2026-12-19T23:00:00Z"),
            Outcome::Collected {
                windows: 2,
                new_snapshots: 2
            }
        );
        // Same numbers later: nothing new, but the check time moves.
        assert_eq!(
            go(usage_json(46), "2026-12-19T23:30:00Z"),
            Outcome::Collected {
                windows: 2,
                new_snapshots: 0
            }
        );
        assert_eq!(
            go(usage_json(47), "2026-12-20T00:00:00Z"),
            Outcome::Collected {
                windows: 2,
                new_snapshots: 1
            }
        );
        assert_eq!(store.snapshot_count(SOURCE).unwrap(), 3);
        let d = load(&store).unwrap().unwrap();
        assert_eq!(d.last_seen, Some(t("2026-12-20T00:00:00Z")));
        assert_eq!(d.windows[0].window, "5h");
        assert_eq!(d.windows[1].used_pct, 47.0);
        assert!(rec.0.borrow().is_empty());
    }

    #[test]
    fn a_failed_run_stores_nothing_and_does_not_disable() {
        let store = Store::open_in_memory().unwrap();
        let rec = Recorder::default();
        let bad = Fake(Err("claude /usage timed out".into()));
        assert!(collect(&store, &bad, &rec, t(NOW), &kzt()).is_err());
        let is_err = r#"{"type":"result","is_error":true,"subtype":"x","result":""}"#;
        assert!(collect(&store, &Fake(Ok(is_err.into())), &rec, t(NOW), &kzt()).is_err());
        assert!(load(&store).unwrap().is_none());
        assert!(disabled(&store).unwrap().is_none());
        assert!(rec.0.borrow().is_empty());
    }

    #[test]
    fn the_guard_disables_toasts_once_and_enable_clears_it() {
        let store = Store::open_in_memory().unwrap();
        let rec = Recorder::default();
        let spent = r#"{"type":"result","is_error":false,"num_turns":1,"total_cost_usd":0.002,"result":"Current session: 1% used"}"#;
        let out = collect(&store, &Fake(Ok(spent.into())), &rec, t(NOW), &kzt()).unwrap();
        assert!(matches!(out, Outcome::Disabled(_)));
        assert_eq!(rec.0.borrow().len(), 1);
        assert!(rec.0.borrow()[0].1.contains("agent-meter enable claude"));
        // The spending reply was not stored.
        assert_eq!(store.snapshot_count(SOURCE).unwrap(), 0);

        // Later runs do not even call the CLI (this runner would fail the test).
        struct Never;
        impl UsageRunner for Never {
            fn run(&self) -> Result<String> {
                panic!("the CLI must not run while disabled");
            }
        }
        let out = collect(&store, &Never, &rec, t("2026-12-20T01:00:00Z"), &kzt()).unwrap();
        assert!(matches!(out, Outcome::Skipped(_)));
        assert_eq!(rec.0.borrow().len(), 1, "no second toast");

        let d = load(&store).unwrap().unwrap();
        assert_eq!(
            render(&d, t(NOW), &kzt()),
            format!(
                "Claude Code: disabled ({}); re-enable with `agent-meter enable claude`\n",
                d.disabled.as_ref().unwrap().reason
            )
        );
        assert_eq!(level(&d, t(NOW)), Level::Ok);

        assert!(enable(&store).unwrap());
        assert!(!enable(&store).unwrap());
        let ok = collect(&store, &Fake(Ok(usage_json(46))), &rec, t(NOW), &kzt()).unwrap();
        assert!(matches!(ok, Outcome::Collected { .. }));
    }

    fn win(name: &str, pct: f64, resets: Option<&str>) -> WindowState {
        WindowState {
            window: name.into(),
            used_pct: pct,
            resets_at: resets.map(t),
        }
    }

    fn data(five: f64, week: f64, fable: f64) -> ClaudeData {
        ClaudeData {
            last_seen: Some(t("2026-12-19T22:50:00Z")),
            windows: vec![
                win("5h", five, Some("2026-12-20T00:20:00Z")),
                win("7d", week, Some("2026-12-24T16:00:00Z")),
                win("7d-fable", fable, Some("2026-12-24T16:00:00Z")),
            ],
            disabled: None,
        }
    }

    #[test]
    fn levels() {
        let now = t(NOW);
        assert_eq!(level(&data(35.0, 46.0, 12.0), now), Level::Ok);
        // The 5h window alone never warns.
        assert_eq!(level(&data(95.0, 46.0, 12.0), now), Level::Ok);
        assert_eq!(level(&data(35.0, 80.0, 12.0), now), Level::Warning);
        // The Fable week warns at 90, not at 80.
        assert_eq!(level(&data(35.0, 46.0, 85.0), now), Level::Ok);
        assert_eq!(level(&data(35.0, 46.0, 90.0), now), Level::Warning);
        assert_eq!(level(&data(100.0, 46.0, 12.0), now), Level::Critical);
        assert_eq!(level(&data(35.0, 46.0, 100.0), now), Level::Critical);
    }

    #[test]
    fn reset_windows_do_not_alert() {
        // Everything reset: old percentages are history.
        assert_eq!(
            level(&data(100.0, 90.0, 95.0), t("2026-12-25T00:00:00Z")),
            Level::Ok
        );
        // Only the 5h window reset: the weekly warning stays.
        assert_eq!(
            level(&data(100.0, 85.0, 10.0), t("2026-12-20T01:00:00Z")),
            Level::Warning
        );
    }

    #[test]
    fn unknown_reset_counts_only_within_the_window_length() {
        let seen = Some(t("2026-12-19T10:00:00Z"));
        let d = ClaudeData {
            last_seen: seen,
            windows: vec![win("5h", 100.0, None), win("7d", 85.0, None)],
            disabled: None,
        };
        assert_eq!(level(&d, t("2026-12-19T14:00:00Z")), Level::Critical);
        assert_eq!(level(&d, t("2026-12-19T16:00:00Z")), Level::Warning);
        assert_eq!(level(&d, t("2026-12-27T10:00:00Z")), Level::Ok);
    }

    #[test]
    fn renders_the_status_line() {
        let text = render(&data(35.0, 46.0, 12.0), t(NOW), &kzt());
        assert_eq!(
            text,
            "Claude Code: session 35% (resets 05:20), week 46% (resets Dec 24 21:00), Fable week 12%\n"
        );
    }

    #[test]
    fn fable_shows_its_reset_when_it_differs() {
        let mut d = data(35.0, 46.0, 12.0);
        d.windows[2].resets_at = Some(t("2026-12-23T16:00:00Z"));
        let text = render(&d, t(NOW), &kzt());
        assert!(
            text.contains("Fable week 12% (resets Dec 23 21:00)"),
            "{text}"
        );
    }

    #[test]
    fn renders_reset_last_seen_and_levels() {
        let now = t("2026-12-22T09:00:00Z");
        let text = render(&data(35.0, 46.0, 12.0), now, &kzt());
        assert!(
            text.contains("session 0% since reset at Dec 20 05:20"),
            "{text}"
        );
        assert!(text.contains("week 46% (resets Dec 24 21:00)"), "{text}");
        assert!(text.contains("last seen 2 days ago"), "{text}");
        let recent = render(&data(35.0, 46.0, 12.0), t("2026-12-19T23:00:00Z"), &kzt());
        assert!(!recent.contains("last seen"), "{recent}");

        let warn = render(&data(35.0, 84.0, 12.0), t(NOW), &kzt());
        assert!(
            warn.contains("WARNING: the 7-day Claude Code window is over 80%"),
            "{warn}"
        );
        let fable = render(&data(35.0, 46.0, 92.0), t(NOW), &kzt());
        assert!(
            fable.contains("WARNING: the Fable week Claude Code window is over 90%"),
            "{fable}"
        );
        let crit = render(&data(100.0, 10.0, 10.0), t(NOW), &kzt());
        assert!(crit.contains("CRITICAL"), "{crit}");
    }

    #[test]
    fn alert_texts() {
        let now = t(NOW);
        assert_eq!(
            alert_body(&data(35.0, 84.0, 12.0), Level::Warning, now, &kzt()),
            "7-day limit at 84% (resets Thu 21:00)."
        );
        assert_eq!(
            alert_body(&data(35.0, 46.0, 93.0), Level::Warning, now, &kzt()),
            "Fable week limit at 93% (resets Thu 21:00)."
        );
        assert_eq!(
            alert_body(&data(100.0, 10.0, 10.0), Level::Critical, now, &kzt()),
            "5-hour limit reached at 100% (resets Sun 05:20)."
        );
    }

    #[test]
    fn cycle_start_follows_the_weekly_reset() {
        let today = "2026-12-19".parse().unwrap();
        assert_eq!(
            cycle_start(&data(1.0, 1.0, 1.0), today).day,
            "2026-12-17".parse().unwrap()
        );
        let unknown = ClaudeData {
            last_seen: None,
            windows: vec![win("7d", 1.0, None)],
            disabled: None,
        };
        assert_eq!(cycle_start(&unknown, today).day, today);
    }

    #[test]
    fn labels_and_slugs() {
        assert_eq!(slug("Sonnet 4.5"), "sonnet-4-5");
        assert_eq!(slug("  All Models "), "all-models");
        assert_eq!(slug("()"), "");
        assert_eq!(long_label("7d-fable"), "Fable week");
        assert_eq!(long_label("7d-sonnet-4-5"), "Sonnet 4 5 week");
    }
}
