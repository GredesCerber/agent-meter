//! agent-meter: a local-first monitor for what AI coding agents cost.
//!
//! Subcommands are wired up here; the collectors, storage and forecast
//! arrive in later steps (see docs/STATUS.md).

mod agy;
mod alert;
mod antigravity;
mod billing;
mod claude;
mod codex;
mod collect;
mod forecast;
mod github;
mod jsonl;
mod notify;
mod schedule;
mod secret;
mod status;
mod store;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use anyhow::{Context, Result};
use chrono::{DateTime, Local, TimeZone, Utc};
use clap::builder::RangedU64ValueParser;
use clap::{Parser, Subcommand, ValueEnum};

use crate::billing::Prices;
use crate::github::GithubApi;
use crate::store::Store;

#[derive(Debug, Parser)]
#[command(version, about, long_about = None, propagate_version = true)]
struct Cli {
    /// Config file (thresholds, sources). Defaults to the user config dir.
    #[arg(long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,

    /// SQLite database file. Defaults to $AGENT_METER_DB, then ~/.agent-meter/agent-meter.db.
    #[arg(long, global = true, value_name = "FILE")]
    db: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

/// A place usage data is collected from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Source {
    Github,
    Codex,
    Antigravity,
    Claude,
}

impl Source {
    const ALL: [Source; 4] = [
        Source::Github,
        Source::Codex,
        Source::Antigravity,
        Source::Claude,
    ];

    fn name(self) -> &'static str {
        match self {
            Source::Github => "github",
            Source::Codex => "codex",
            Source::Antigravity => "antigravity",
            Source::Claude => "claude",
        }
    }
}

/// The sources selected with `--source`, or all of them when none was given.
fn selected_sources(requested: &[Source]) -> Vec<Source> {
    Source::ALL
        .into_iter()
        .filter(|s| requested.is_empty() || requested.contains(s))
        .collect()
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Fetch fresh usage from GitHub Actions, Codex and Claude Code into local history
    Collect {
        /// Show a desktop notification when a threshold is crossed
        #[arg(long)]
        notify: bool,
        /// Collect only this source (repeatable); default: all
        #[arg(long, value_enum)]
        source: Vec<Source>,
    },
    /// Print current usage and forecasts; exits non-zero when a threshold is crossed
    Status,
    /// Write a self-contained HTML report with charts
    Report {
        /// Output file
        #[arg(short, long, default_value = "agent-meter-report.html")]
        out: PathBuf,
    },
    /// Run `collect --notify` automatically (Windows Task Scheduler)
    Schedule {
        #[command(subcommand)]
        action: ScheduleAction,
    },
    /// Show a sample notification, to check that toasts work
    #[command(hide = true)]
    NotifyTest,
}

#[derive(Debug, Subcommand)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum ScheduleAction {
    /// Register the scheduled task
    Install {
        /// Minutes between runs
        #[arg(
            long,
            value_name = "MINUTES",
            default_value_t = schedule::DEFAULT_EVERY,
            value_parser = RangedU64ValueParser::<u32>::new().range(u64::from(schedule::MIN_EVERY)..=1439)
        )]
        every: u32,
        /// Print the schtasks command instead of running it
        #[arg(long)]
        dry_run: bool,
    },
    /// Delete the scheduled task
    Remove,
    /// Show the scheduled task
    Status,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("agent-meter: error: {e:#}");
            ExitCode::from(1)
        }
    }
}

fn run(cli: Cli) -> Result<u8> {
    let open_store = || -> Result<Store> {
        let path = store::resolve_db_path(cli.db.clone(), std::env::var_os("AGENT_METER_DB"))?;
        Store::open(&path)
    };
    match cli.command {
        Command::Collect { notify, source } => {
            let store = open_store()?;
            let sources = selected_sources(&source);
            let all_ok = run_collect(&store, &sources);
            if notify {
                run_alerts(&store, notify::platform().as_ref(), &sources);
            }
            Ok(if all_ok { 0 } else { 1 })
        }
        Command::Status => run_status(&open_store()?),
        Command::Report { .. } => {
            eprintln!("agent-meter report: not implemented yet (see docs/STATUS.md for the plan)");
            Ok(1)
        }
        Command::Schedule { action } => schedule::run(&action),
        Command::NotifyTest => {
            notify::platform().notify(alert::TITLE, "Test notification: toasts work.")?;
            Ok(0)
        }
    }
}

/// Collect every selected source; a failing source is reported on stderr and
/// the others still run. Returns false when any source failed.
fn run_collect(store: &Store, sources: &[Source]) -> bool {
    let mut all_ok = true;
    for source in sources {
        let result = match source {
            Source::Github => collect_github(store),
            Source::Codex => collect_codex(store),
            Source::Antigravity => collect_antigravity(store),
            Source::Claude => collect_claude(store),
        };
        if let Err(e) = result {
            all_ok = false;
            eprintln!("agent-meter: error: {}: {e:#}", source.name());
        }
    }
    all_ok
}

fn collect_github(store: &Store) -> Result<()> {
    let started = Instant::now();
    let now = Utc::now();
    let (cycle_start, _) = billing::cycle_for(now.date_naive());
    let client = github::Client::new(github::token()?);
    let summary = collect::collect(&client, store, cycle_start, &Prices::default(), now)?;
    println!(
        "Collected GitHub Actions since {cycle_start}: {} private repos scanned, {} public skipped, \
         {} runs ({} unchanged), {} jobs stored; {} API calls in {:.1}s",
        summary.private_scanned,
        summary.public_repos,
        summary.runs_seen,
        summary.runs_skipped,
        summary.jobs_stored,
        client.calls(),
        started.elapsed().as_secs_f64()
    );
    if !summary.failed.is_empty() {
        eprintln!(
            "agent-meter: warning: {} repos failed and were skipped:",
            summary.failed.len()
        );
        for (repo, err) in &summary.failed {
            eprintln!("  {repo}: {err}");
        }
    }
    Ok(())
}

fn collect_codex(store: &Store) -> Result<()> {
    let started = Instant::now();
    let now = Utc::now();
    let dir = codex::sessions_dir().context("cannot determine the Codex folder")?;
    let s = codex::collect(store, &dir, now)?;
    collect::set_collected(store, codex::SOURCE, now)?;
    println!(
        "Collected Codex limits: {} of {} session files read, {} events, {} new snapshots ({} stored) in {:.1}s",
        s.files_read,
        s.files_total,
        s.events,
        s.rows_stored,
        store.snapshot_count(codex::SOURCE)?,
        started.elapsed().as_secs_f64()
    );
    if s.files_failed > 0 {
        eprintln!(
            "agent-meter: warning: {} Codex session files could not be read",
            s.files_failed
        );
    }
    Ok(())
}

fn collect_claude(store: &Store) -> Result<()> {
    let now = Utc::now();
    let path = claude::limits_path().context("cannot determine the home directory")?;
    match claude::collect(store, &path, now)? {
        claude::Outcome::NoFile => println!("{}", claude::NO_DATA),
        claude::Outcome::Collected(s) => {
            collect::set_collected(store, claude::SOURCE, now)?;
            println!(
                "Collected Claude Code limits: {} events, {} new snapshots ({} stored)",
                s.events,
                s.rows_stored,
                store.snapshot_count(claude::SOURCE)?
            );
            if s.malformed > 0 {
                eprintln!(
                    "agent-meter: warning: {} malformed lines skipped in {}",
                    s.malformed,
                    path.display()
                );
            }
        }
    }
    Ok(())
}

/// Activity (local database) and quota (official CLI), independently: one
/// failing does not drop the other. Both are reported; any failure is an error.
fn collect_antigravity(store: &Store) -> Result<()> {
    let activity = collect_antigravity_activity(store);
    if let Err(e) = &activity {
        eprintln!("agent-meter: error: antigravity activity: {e:#}");
    }
    let quota = collect_antigravity_quota(store);
    if let Err(e) = &quota {
        eprintln!("agent-meter: error: antigravity quota: {e:#}");
    }
    if activity.is_err() || quota.is_err() {
        anyhow::bail!("Antigravity collect incomplete");
    }
    Ok(())
}

fn collect_antigravity_activity(store: &Store) -> Result<()> {
    let now = Utc::now();
    let db = antigravity::db_path().context("cannot determine the home directory")?;
    match antigravity::collect(store, &db, now, &Local)? {
        antigravity::Outcome::NotInstalled => println!("Antigravity: not installed, skipped"),
        antigravity::Outcome::Unavailable(why) => {
            eprintln!("agent-meter: warning: Antigravity data unavailable: {why}");
        }
        antigravity::Outcome::Collected {
            conversations,
            days,
        } => {
            collect::set_collected(store, antigravity::SOURCE, now)?;
            println!(
                "Collected Antigravity activity: {conversations} conversations, {days} active days"
            );
        }
    }
    Ok(())
}

fn collect_antigravity_quota(store: &Store) -> Result<()> {
    let started = Instant::now();
    let agy = agy::runner();
    let runner = agy.as_ref().map(|a| a as &dyn agy::UsageRunner);
    match agy::collect_quota(store, runner, Utc::now())? {
        agy::QuotaOutcome::NotAvailable => {
            println!("Antigravity quota: CLI not installed, skipped");
        }
        agy::QuotaOutcome::Collected {
            buckets,
            new_snapshots,
        } => println!(
            "Collected Antigravity quota: {buckets} limits, {new_snapshots} new snapshots in {:.1}s",
            started.elapsed().as_secs_f64()
        ),
    }
    Ok(())
}

/// Everything `status` and the alerts need, read from the store.
struct StatusData {
    now: DateTime<Utc>,
    cycle_start: chrono::NaiveDate,
    cycle_end: chrono::NaiveDate,
    repo_costs: Vec<(String, f64)>,
    daily: Vec<(chrono::NaiveDate, f64)>,
    public_repos: i64,
    private_repos: i64,
    collected_at: Option<DateTime<Utc>>,
    codex: Option<codex::CodexData>,
    codex_collected: bool,
    antigravity: Option<antigravity::AntigravityData>,
    claude: Option<claude::ClaudeData>,
}

impl StatusData {
    fn load(store: &Store) -> Result<Self> {
        let now = Utc::now();
        let (cycle_start, cycle_end) = billing::cycle_for(now.date_naive());
        Ok(Self {
            now,
            cycle_start,
            cycle_end,
            repo_costs: store.repo_costs(cycle_start, cycle_end)?,
            daily: store.daily_costs(cycle_start, cycle_end)?,
            public_repos: store.repo_count(false)?,
            private_repos: store.repo_count(true)?,
            collected_at: collect::get_collected(store, "github")?,
            codex: codex::load(store)?,
            codex_collected: collect::get_collected(store, codex::SOURCE)?.is_some(),
            antigravity: antigravity::load(store, now.with_timezone(&Local).date_naive())?,
            claude: claude::load(store)?,
        })
    }

    fn input(&self) -> status::StatusInput<'_> {
        status::StatusInput {
            now: self.now,
            cycle_start: self.cycle_start,
            cycle_end: self.cycle_end,
            repo_costs: &self.repo_costs,
            daily: &self.daily,
            public_repos: self.public_repos,
            private_repos: self.private_repos,
            collected_at: self.collected_at,
        }
    }
}

fn run_status(store: &Store) -> Result<u8> {
    let (text, code) = render_status(&StatusData::load(store)?, &Local);
    print!("{text}");
    Ok(code)
}

/// GitHub, Codex, Antigravity, then Claude Code. The exit code is the worst level
/// across sources; 1 when no source has any data.
fn render_status<Tz: TimeZone>(data: &StatusData, tz: &Tz) -> (String, u8)
where
    Tz::Offset: std::fmt::Display,
{
    let mut sections: Vec<String> = Vec::new();
    let mut code = 0;
    let mut any_data = false;
    if data.collected_at.is_some() {
        let (text, c) = status::render(&data.input());
        sections.push(text);
        code = code.max(c);
        any_data = true;
    }
    if let Some(c) = &data.codex {
        sections.push(codex::render(c, data.now, tz));
        code = code.max(forecast::level_code(codex::level(c, data.now)));
        any_data = true;
    } else if data.codex_collected {
        sections.push("Codex: no rate-limit data found in the session logs\n".to_string());
    }
    if let Some(a) = &data.antigravity {
        sections.push(antigravity::render(a, data.now, tz));
        code = code.max(forecast::level_code(antigravity::level(a, data.now)));
        any_data |= a.has_data();
    }
    if let Some(c) = &data.claude {
        sections.push(claude::render(c, data.now, tz));
        code = code.max(forecast::level_code(claude::level(c, data.now)));
        any_data = true;
    } else if any_data {
        // Not an error and not a threshold: the tap simply is not set up.
        sections.push(format!("{}\n", claude::NO_DATA));
    }
    if !any_data {
        return (
            "No data yet: run `agent-meter collect` first.\n".to_string(),
            1,
        );
    }
    (sections.join("\n"), code)
}

/// Show toasts for the selected sources; problems are reported on stderr and
/// never stop the other sources.
fn run_alerts(store: &Store, notifier: &dyn notify::Notifier, sources: &[Source]) {
    let data = match StatusData::load(store) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("agent-meter: error: alerts: {e:#}");
            return;
        }
    };
    if sources.contains(&Source::Github)
        && let Some(eval) = status::evaluate(&data.input())
        && let Err(e) = alert::apply(
            store,
            notifier,
            eval.level,
            &eval.forecast,
            data.cycle_start,
            data.now,
        )
    {
        eprintln!("agent-meter: error: github alert: {e:#}");
    }
    if sources.contains(&Source::Codex)
        && let Some(c) = &data.codex
    {
        let today = data.now.with_timezone(&Local).date_naive();
        if let Err(e) = alert::apply_keyed(
            store,
            notifier,
            alert::CODEX_STATE_KEY,
            alert::CODEX_TITLE,
            codex::level(c, data.now),
            &|level| codex::alert_body(c, level, data.now, &Local),
            codex::cycle_start(c, today),
            data.now,
        ) {
            eprintln!("agent-meter: error: codex alert: {e:#}");
        }
    }
    if sources.contains(&Source::Antigravity)
        && let Some(q) = data.antigravity.as_ref().and_then(|a| a.quota.as_ref())
    {
        let today = data.now.with_timezone(&Local).date_naive();
        if let Err(e) = alert::apply_keyed(
            store,
            notifier,
            alert::ANTIGRAVITY_STATE_KEY,
            alert::ANTIGRAVITY_TITLE,
            agy::level(q, data.now),
            &|level| agy::alert_body(q, level, data.now, &Local),
            agy::cycle_start(q, data.now, today),
            data.now,
        ) {
            eprintln!("agent-meter: error: antigravity alert: {e:#}");
        }
    }
    if sources.contains(&Source::Claude)
        && let Some(c) = &data.claude
    {
        let today = data.now.with_timezone(&Local).date_naive();
        if let Err(e) = alert::apply_keyed(
            store,
            notifier,
            alert::CLAUDE_STATE_KEY,
            alert::CLAUDE_TITLE,
            claude::level(c, data.now),
            &|level| claude::alert_body(c, level, data.now, &Local),
            claude::cycle_start(c, today),
            data.now,
        ) {
            eprintln!("agent-meter: error: claude alert: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_collect_with_notify() {
        let cli = Cli::try_parse_from(["agent-meter", "collect", "--notify"]).unwrap();
        assert!(matches!(cli.command, Command::Collect { notify: true, .. }));
    }

    #[test]
    fn collect_sources_are_repeatable_and_default_to_all() {
        let all = Cli::try_parse_from(["agent-meter", "collect"]).unwrap();
        let Command::Collect { source, .. } = all.command else {
            panic!("not collect");
        };
        assert_eq!(selected_sources(&source), Source::ALL.to_vec());

        let two = Cli::try_parse_from([
            "agent-meter",
            "collect",
            "--source",
            "codex",
            "--source",
            "antigravity",
        ])
        .unwrap();
        let Command::Collect { source, .. } = two.command else {
            panic!("not collect");
        };
        assert_eq!(
            selected_sources(&source),
            vec![Source::Codex, Source::Antigravity]
        );
        assert!(Cli::try_parse_from(["agent-meter", "collect", "--source", "gemini"]).is_err());
        let claude = Cli::try_parse_from(["agent-meter", "collect", "--source", "claude"]).unwrap();
        let Command::Collect { source, .. } = claude.command else {
            panic!("not collect");
        };
        assert_eq!(selected_sources(&source), vec![Source::Claude]);
    }

    fn empty_data(now: &str) -> StatusData {
        StatusData {
            now: now.parse().unwrap(),
            cycle_start: "2026-12-01".parse().unwrap(),
            cycle_end: "2027-01-01".parse().unwrap(),
            repo_costs: vec![],
            daily: vec![],
            public_repos: 0,
            private_repos: 0,
            collected_at: None,
            codex: None,
            codex_collected: false,
            antigravity: None,
            claude: None,
        }
    }

    fn codex_data(weekly: f64) -> codex::CodexData {
        codex::CodexData {
            plan: Some("plus".into()),
            reached: None,
            last_seen: Some("2026-12-19T17:00:00Z".parse().unwrap()),
            windows: vec![codex::WindowState {
                window: "weekly".into(),
                used_pct: weekly,
                resets_at: Some("2026-12-24T12:08:00Z".parse().unwrap()),
            }],
        }
    }

    #[test]
    fn status_without_any_data_exits_1() {
        let (text, code) = render_status(&empty_data("2026-12-19T18:00:00Z"), &Utc);
        assert_eq!(code, 1);
        assert!(text.contains("agent-meter collect"));
        // "Not installed" is not data either.
        let mut data = empty_data("2026-12-19T18:00:00Z");
        data.antigravity = Some(antigravity::AntigravityData {
            state: antigravity::State::NotInstalled,
            today: "2026-12-19".parse().unwrap(),
            days: vec![],
            quota: None,
        });
        assert_eq!(render_status(&data, &Utc).1, 1);
    }

    #[test]
    fn status_exit_code_is_the_worst_level() {
        let mut data = empty_data("2026-12-19T18:00:00Z");
        data.codex = Some(codex_data(52.0));
        let (text, code) = render_status(&data, &Utc);
        assert_eq!(code, 0);
        assert!(text.starts_with("Codex (plan: plus): weekly 52%"), "{text}");

        data.codex = Some(codex_data(84.0));
        assert_eq!(render_status(&data, &Utc).1, 2);
        data.codex = Some(codex_data(100.0));
        assert_eq!(render_status(&data, &Utc).1, 3);
    }

    #[test]
    fn status_orders_sections_github_codex_antigravity() {
        let mut data = empty_data("2026-12-19T18:00:00Z");
        data.collected_at = Some("2026-12-19T17:50:00Z".parse().unwrap());
        data.codex = Some(codex_data(10.0));
        data.antigravity = Some(antigravity::AntigravityData {
            state: antigravity::State::Ok,
            today: "2026-12-19".parse().unwrap(),
            days: vec![("2026-12-19".parse().unwrap(), 2, 14)],
            quota: None,
        });
        let (text, code) = render_status(&data, &Utc);
        assert_eq!(code, 0);
        let (g, c, a) = (
            text.find("GitHub Actions").unwrap(),
            text.find("Codex (plan").unwrap(),
            text.find("Antigravity: today 2 conversations").unwrap(),
        );
        assert!(g < c && c < a, "{text}");
    }

    #[test]
    fn antigravity_quota_sets_the_exit_code() {
        let quota = |used: f64| agy::QuotaData {
            state: agy::QuotaState::Ok,
            checked: Some("2026-12-19T17:50:00Z".parse().unwrap()),
            buckets: vec![agy::BucketState {
                id: "gemini-weekly".into(),
                group: "Gemini Models".into(),
                label: "weekly".into(),
                used_pct: used,
                resets_at: Some("2026-12-21T21:09:00Z".parse().unwrap()),
            }],
        };
        let mut data = empty_data("2026-12-19T18:00:00Z");
        data.antigravity = Some(antigravity::AntigravityData {
            state: antigravity::State::NotInstalled,
            today: "2026-12-19".parse().unwrap(),
            days: vec![],
            quota: Some(quota(24.0)),
        });
        let (text, code) = render_status(&data, &Utc);
        assert_eq!(code, 0);
        assert!(
            text.contains("Antigravity quota: Gemini Models weekly 24% used"),
            "{text}"
        );
        data.antigravity.as_mut().unwrap().quota = Some(quota(85.0));
        assert_eq!(render_status(&data, &Utc).1, 2);
        data.antigravity.as_mut().unwrap().quota = Some(quota(100.0));
        assert_eq!(render_status(&data, &Utc).1, 3);
    }

    #[test]
    fn claude_section_in_status() {
        let mut data = empty_data("2026-12-19T18:00:00Z");
        data.codex = Some(codex_data(10.0));
        // No tap: a neutral line, the exit code is unchanged.
        let (text, code) = render_status(&data, &Utc);
        assert_eq!(code, 0);
        assert!(text.ends_with(&format!("{}\n", claude::NO_DATA)), "{text}");
        // Only the missing tap: still "no data yet" overall.
        assert_eq!(
            render_status(&empty_data("2026-12-19T18:00:00Z"), &Utc).1,
            1
        );

        let claude_data = |seven: f64| claude::ClaudeData {
            last_seen: Some("2026-12-19T17:50:00Z".parse().unwrap()),
            windows: vec![claude::WindowState {
                window: "7d".into(),
                used_pct: seven,
                resets_at: Some("2026-12-24T07:00:00Z".parse().unwrap()),
                seen: "2026-12-19T17:50:00Z".parse().unwrap(),
            }],
        };
        data.claude = Some(claude_data(40.0));
        let (text, code) = render_status(&data, &Utc);
        assert_eq!(code, 0);
        assert!(
            text.contains("Claude Code: 7d 40% (resets 2026-12-24 07:00)"),
            "{text}"
        );
        data.claude = Some(claude_data(85.0));
        assert_eq!(render_status(&data, &Utc).1, 2);
        data.claude = Some(claude_data(100.0));
        assert_eq!(render_status(&data, &Utc).1, 3);
        // Claude data alone is data.
        let mut only = empty_data("2026-12-19T18:00:00Z");
        only.claude = Some(claude_data(40.0));
        assert_eq!(render_status(&only, &Utc).1, 0);
    }

    #[test]
    fn report_has_default_output() {
        let cli = Cli::try_parse_from(["agent-meter", "report"]).unwrap();
        match cli.command {
            Command::Report { out } => assert_eq!(out, PathBuf::from("agent-meter-report.html")),
            other => panic!("unexpected command: {other:?}"),
        }
    }
}

#[cfg(test)]
mod schedule_cli_tests {
    use super::*;

    #[test]
    fn schedule_install_defaults_and_minimum() {
        let cli = Cli::try_parse_from(["agent-meter", "schedule", "install"]).unwrap();
        match cli.command {
            Command::Schedule {
                action: ScheduleAction::Install { every, dry_run },
            } => assert_eq!((every, dry_run), (60, false)),
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(
            Cli::try_parse_from(["agent-meter", "schedule", "install", "--every", "5"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["agent-meter", "schedule", "install", "--every", "15"]).is_ok()
        );
    }
}
