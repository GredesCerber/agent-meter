//! agent-meter: a local-first monitor for what AI coding agents cost.
//!
//! Subcommands are wired up here; the collectors, storage and forecast
//! arrive in later steps (see docs/STATUS.md).

mod billing;
mod collect;
mod forecast;
mod github;
mod secret;
mod status;
mod store;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use anyhow::Result;
use chrono::{DateTime, Utc};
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

    /// SQLite database file. Defaults to $AGENT_METER_DB, then the per-user data dir.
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
            if notify {
                println!("notifications arrive in step 3");
            }
            run_collect(&open_store()?)?;
            Ok(0)
        }
        Command::Status => run_status(&open_store()?),
        Command::Report { .. } => {
            eprintln!("agent-meter report: not implemented yet (see docs/STATUS.md for the plan)");
            Ok(1)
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
    Ok(())
}

fn run_status(store: &Store) -> Result<u8> {
    let now = Utc::now();
    let (start, end) = billing::cycle_for(now.date_naive());
    let collected_at = store
        .get_meta(collect::COLLECTED_AT_KEY)?
        .and_then(|s| s.parse::<DateTime<Utc>>().ok());
    let repo_costs = store.repo_costs(start, end)?;
    let daily = store.daily_costs(start, end)?;
    let (text, code) = status::render(&status::StatusInput {
        now,
        cycle_start: start,
        cycle_end: end,
        repo_costs: &repo_costs,
        daily: &daily,
        public_repos: store.repo_count(false)?,
        private_repos: store.repo_count(true)?,
        collected_at,
    });
    print!("{text}");
    Ok(code)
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
