//! agent-meter: a local-first monitor for what AI coding agents cost.
//!
//! Subcommands are wired up here; the collectors, storage and forecast
//! arrive in later steps (see docs/STATUS.md).

mod alert;
mod billing;
mod collect;
mod forecast;
mod github;
mod notify;
mod schedule;
mod secret;
mod status;
mod store;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use anyhow::Result;
use chrono::{DateTime, Utc};
use clap::builder::RangedU64ValueParser;
use clap::{Parser, Subcommand};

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

#[derive(Debug, Subcommand)]
enum Command {
    /// Fetch fresh usage from GitHub Actions, Codex and Claude Code into local history
    Collect {
        /// Show a desktop notification when a threshold is crossed
        #[arg(long)]
        notify: bool,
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
        Command::Collect { notify } => {
            let store = open_store()?;
            run_collect(&store)?;
            if notify {
                run_alerts(&store, notify::platform().as_ref())?;
            }
            Ok(0)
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

fn run_collect(store: &Store) -> Result<()> {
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
            collected_at: store
                .get_meta(collect::COLLECTED_AT_KEY)?
                .and_then(|s| s.parse::<DateTime<Utc>>().ok()),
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
    let data = StatusData::load(store)?;
    let (text, code) = status::render(&data.input());
    print!("{text}");
    Ok(code)
}

fn run_alerts(store: &Store, notifier: &dyn notify::Notifier) -> Result<()> {
    let data = StatusData::load(store)?;
    if let Some(eval) = status::evaluate(&data.input()) {
        alert::apply(
            store,
            notifier,
            eval.level,
            &eval.forecast,
            data.cycle_start,
            data.now,
        )?;
    }
    Ok(())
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
        assert!(matches!(cli.command, Command::Collect { notify: true }));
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
