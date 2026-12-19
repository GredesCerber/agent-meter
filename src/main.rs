//! agent-meter: a local-first monitor for what AI coding agents cost.
//!
//! Subcommands are wired up here; the collectors, storage and forecast
//! arrive in later steps (see docs/STATUS.md).

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(version, about, long_about = None, propagate_version = true)]
struct Cli {
    /// Config file (thresholds, sources). Defaults to the user config dir.
    #[arg(long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,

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
    let name = match cli.command {
        Command::Collect { .. } => "collect",
        Command::Status => "status",
        Command::Report { .. } => "report",
    };
    eprintln!("agent-meter {name}: not implemented yet (see docs/STATUS.md for the plan)");
    ExitCode::from(2)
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
