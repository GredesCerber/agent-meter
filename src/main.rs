//! agent-meter: live limits and early alerts for AI coding agents.
//!
//! Subcommands are wired up here; see docs/STATUS.md for the plan.

mod agy;
mod alert;
mod antigravity;
mod billing;
mod claude;
mod codex;
mod codex_rpc;
mod collect;
mod demo;
mod forecast;
mod github;
mod jsonl;
mod notify;
mod proc;
mod schedule;
mod secret;
mod status;
mod store;
mod time;
mod tokens;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use anyhow::{Context, Result};
use clap::builder::RangedU64ValueParser;
use clap::{Parser, Subcommand, ValueEnum};
use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;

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

    /// Render `status` from made-up sample data (used for the README picture).
    #[arg(long, hide = true, global = true)]
    demo: bool,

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
    /// Token totals from the local Claude Code transcripts (free)
    ClaudeTokens,
    /// Token totals from the local Codex session logs (free)
    CodexTokens,
}

impl Source {
    const ALL: [Source; 6] = [
        Source::Github,
        Source::Codex,
        Source::Antigravity,
        Source::Claude,
        Source::ClaudeTokens,
        Source::CodexTokens,
    ];

    fn name(self) -> &'static str {
        match self {
            Source::Github => "github",
            Source::Codex => "codex",
            Source::Antigravity => "antigravity",
            Source::Claude => "claude",
            Source::ClaudeTokens => "claude-tokens",
            Source::CodexTokens => "codex-tokens",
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

/// A source the cost guard can switch off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum EnableTarget {
    Claude,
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
    /// Switch a source back on after its cost guard stopped it
    Enable {
        /// The source to re-enable
        #[arg(value_enum)]
        source: EnableTarget,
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
    if cli.demo {
        anyhow::ensure!(
            matches!(cli.command, Command::Status),
            "--demo only works with `status`"
        );
        let (text, code) = demo::render();
        print!("{text}");
        return Ok(code);
    }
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
        Command::Enable { source } => {
            let store = open_store()?;
            match source {
                EnableTarget::Claude => {
                    if claude::enable(&store)? {
                        println!("Claude Code: re-enabled; the next collect calls /usage again");
                    } else {
                        println!("Claude Code was not disabled");
                    }
                }
            }
            Ok(0)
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
            Source::ClaudeTokens => collect_tokens(store, tokens::CLAUDE),
            Source::CodexTokens => collect_tokens(store, tokens::CODEX),
        };
        all_ok &= finish_source(store, *source, result);
    }
    if let Err(e) = collect::prune(store, Timestamp::now()) {
        eprintln!("agent-meter: warning: removing old rows: {e:#}");
    }
    all_ok
}

/// Report the outcome of one source on stderr and remember it for `status`: a
/// scheduled run has no visible stderr. Returns false when the source failed.
fn finish_source(store: &Store, source: Source, result: Collected) -> bool {
    let (ok, problem) = match result {
        Ok(problem) => (true, problem),
        Err(e) => {
            eprintln!("agent-meter: error: {}: {e:#}", source.name());
            (false, Some(format!("{e:#}")))
        }
    };
    if let Err(e) =
        collect::record_problem(store, source.name(), Timestamp::now(), problem.as_deref())
    {
        eprintln!("agent-meter: warning: {}: {e:#}", source.name());
    }
    ok
}

/// What collecting a source gives: `Err` when it failed, `Ok(Some(..))` when it
/// worked but something worth showing in `status` is missing.
type Collected = Result<Option<String>>;

fn collect_github(store: &Store) -> Collected {
    let started = Instant::now();
    let now = Timestamp::now();
    let (cycle_start, _) = billing::cycle_for(time::utc_date(now));
    let client = github::Client::new(github::token()?);
    let summary = collect::collect(&client, store, cycle_start, &Prices::default(), now)?;
    println!(
        "Collected GitHub Actions since {}: {} private repos scanned, {} public skipped, \
         {} runs ({} unchanged, {} checked again), {} jobs stored; {} API calls in {:.1}s",
        time::day_key(cycle_start),
        summary.private_scanned,
        summary.public_repos,
        summary.runs_seen,
        summary.runs_skipped,
        summary.runs_rechecked,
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
    let problem = summary.problem();
    if let Some(p) = &problem {
        eprintln!("agent-meter: warning: github: {p}");
    }
    Ok(problem)
}

/// The official app-server first; the session logs only if it cannot be read.
fn collect_codex(store: &Store) -> Collected {
    let started = Instant::now();
    let now = Timestamp::now();
    let dir = codex::sessions_dir().context("cannot determine the Codex folder")?;
    let app_server = codex_rpc::reader();
    let reader = app_server
        .as_ref()
        .map(|r| r as &dyn codex_rpc::LimitsReader);
    let mut problem = None;
    match codex::collect_preferred(store, reader, &dir, now)? {
        codex::Collected::Live { new_snapshots } => {
            collect::set_collected(store, codex::SOURCE, now)?;
            println!(
                "Collected Codex limits from the app-server: {new_snapshots} new snapshots ({} stored) in {:.1}s",
                store.snapshot_count(codex::SOURCE)?,
                started.elapsed().as_secs_f64()
            );
        }
        codex::Collected::Logs {
            live_error,
            summary: s,
        } => {
            collect::set_collected(store, codex::SOURCE, now)?;
            eprintln!(
                "agent-meter: warning: Codex app-server not read ({live_error}); using the session logs"
            );
            println!(
                "Collected Codex limits from session logs: {} of {} files read, {} events, {} new snapshots ({} stored) in {:.1}s",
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
            // Without the CLI the logs are the normal source, not a problem.
            if app_server.is_some() {
                problem = Some(format!("app-server not read: {live_error}"));
            }
        }
    }
    Ok(problem)
}

/// `claude -p /usage`: no model call, so no tokens (guarded on every run).
fn collect_claude(store: &Store) -> Collected {
    let started = Instant::now();
    let now = Timestamp::now();
    let Some(runner) = claude::runner() else {
        println!("Claude Code: CLI not found (set AGENT_METER_CLAUDE_PATH), skipped");
        return Ok(None);
    };
    let tz = time::system_zone()?;
    match claude::collect(store, &runner, notify::platform().as_ref(), now, &tz)? {
        claude::Outcome::Skipped(reason) => {
            println!("Claude Code: disabled ({reason}); re-enable with `agent-meter enable claude`")
        }
        claude::Outcome::Disabled(reason) => {
            eprintln!("agent-meter: warning: {}", claude::disabled_text(&reason))
        }
        claude::Outcome::Collected {
            windows,
            new_snapshots,
        } => {
            collect::set_collected(store, claude::SOURCE, now)?;
            println!(
                "Collected Claude Code limits: {windows} windows, {new_snapshots} new snapshots ({} stored) in {:.1}s",
                store.snapshot_count(claude::SOURCE)?,
                started.elapsed().as_secs_f64()
            );
        }
    }
    Ok(None)
}

/// Token totals from local logs. A problem is a warning only: tokens never
/// make collect fail or raise alerts.
fn collect_tokens(store: &Store, source: &str) -> Collected {
    let started = Instant::now();
    let (label, dir) = if source == tokens::CLAUDE {
        ("Claude Code", tokens::claude_dir())
    } else {
        ("Codex", codex::sessions_dir())
    };
    let Some(dir) = dir else {
        let problem = "cannot determine the folder";
        eprintln!("agent-meter: warning: {label} tokens: {problem}");
        return Ok(Some(problem.to_string()));
    };
    let result = time::system_zone().and_then(|tz| {
        if source == tokens::CLAUDE {
            tokens::collect_claude(store, &dir, Timestamp::now(), &tz)
        } else {
            tokens::collect_codex(store, &dir, Timestamp::now(), &tz)
        }
    });
    match result {
        Ok(s) => {
            println!(
                "Collected {label} tokens: {} of {} files read, {} new records, {} duplicates skipped in {:.1}s",
                s.files_read,
                s.files_total,
                s.records,
                s.duplicates,
                started.elapsed().as_secs_f64()
            );
            if s.files_failed == 0 {
                return Ok(None);
            }
            let problem = format!("{} {label} files could not be read", s.files_failed);
            eprintln!("agent-meter: warning: {problem}");
            Ok(Some(problem))
        }
        Err(e) => {
            eprintln!("agent-meter: warning: {label} tokens: {e:#}");
            Ok(Some(format!("{e:#}")))
        }
    }
}

/// Activity (local database) and quota (official CLI), independently: one
/// failing does not drop the other. Both are reported; any failure is an error.
fn collect_antigravity(store: &Store) -> Collected {
    let activity = collect_antigravity_activity(store);
    antigravity_outcome(activity, collect_antigravity_quota(store))
}

fn antigravity_outcome(activity: Collected, quota: Result<()>) -> Collected {
    let failed = activity.is_err() || quota.is_err();
    let mut problems = Vec::new();
    match activity {
        Ok(warning) => problems.extend(warning),
        Err(e) => problems.push(format!("activity: {e:#}")),
    }
    if let Err(e) = quota {
        problems.push(format!("quota: {e:#}"));
    }
    if failed {
        anyhow::bail!("{}", collect::join_problems(&problems));
    }
    Ok(problems.pop())
}

fn collect_antigravity_activity(store: &Store) -> Collected {
    let now = Timestamp::now();
    let db = antigravity::db_path().context("cannot determine the home directory")?;
    let tz = time::system_zone()?;
    match antigravity::collect(store, &db, now, &tz)? {
        antigravity::Outcome::NotInstalled => println!("Antigravity: not installed, skipped"),
        antigravity::Outcome::Unavailable(why) => {
            eprintln!("agent-meter: warning: Antigravity data unavailable: {why}");
            return Ok(Some(format!("activity unavailable: {why}")));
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
    Ok(None)
}

fn collect_antigravity_quota(store: &Store) -> Result<()> {
    let started = Instant::now();
    let agy = agy::runner();
    let runner = agy.as_ref().map(|a| a as &dyn agy::UsageRunner);
    match agy::collect_quota(store, runner, Timestamp::now())? {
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
    now: Timestamp,
    cycle_start: Date,
    cycle_end: Date,
    repo_costs: Vec<(String, f64)>,
    daily: Vec<(Date, f64)>,
    public_repos: i64,
    private_repos: i64,
    collected_at: Option<Timestamp>,
    refusals: Option<store::Refusals>,
    codex: Option<codex::CodexData>,
    codex_collected: bool,
    antigravity: Option<antigravity::AntigravityData>,
    claude: Option<claude::ClaudeData>,
    claude_tokens: Option<tokens::Totals>,
    codex_tokens: Option<tokens::Totals>,
    /// What went wrong in the last collect, per source.
    problems: Vec<(String, collect::Problem)>,
}

impl StatusData {
    fn load(store: &Store, tz: &TimeZone) -> Result<Self> {
        let now = Timestamp::now();
        let (cycle_start, cycle_end) = billing::cycle_for(time::utc_date(now));
        let today = time::local_date(now, tz);
        Ok(Self {
            now,
            cycle_start,
            cycle_end,
            repo_costs: store.repo_costs(cycle_start, cycle_end)?,
            daily: store.daily_costs(cycle_start, cycle_end)?,
            public_repos: store.repo_count(false)?,
            private_repos: store.repo_count(true)?,
            collected_at: collect::get_collected(store, "github")?,
            refusals: store.refusals(cycle_start, cycle_end)?,
            codex: codex::load(store)?,
            codex_collected: collect::get_collected(store, codex::SOURCE)?.is_some(),
            antigravity: antigravity::load(store, today)?,
            claude: claude::load(store)?,
            // A token problem must not hide the limits: it just shows no line.
            claude_tokens: tokens::load(store, tokens::CLAUDE, today).unwrap_or(None),
            codex_tokens: tokens::load(store, tokens::CODEX, today).unwrap_or(None),
            problems: collect::problems(store, &Source::ALL.map(Source::name))?,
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
            refusals: self.refusals,
        }
    }
}

fn run_status(store: &Store) -> Result<u8> {
    let tz = time::system_zone()?;
    let (text, code) = render_status(&StatusData::load(store, &tz)?, &tz);
    print!("{text}");
    Ok(code)
}

/// The sections of all sources, then what went wrong in the last collect. The
/// problems do not change the exit code: it describes the limits.
fn render_status(data: &StatusData, tz: &TimeZone) -> (String, u8) {
    let (mut text, code) = render_sources(data, tz);
    if !data.problems.is_empty() {
        text.push('\n');
    }
    for (source, p) in &data.problems {
        text.push_str(&format!(
            "Last collect problem, {source} ({}): {}\n",
            status::age(data.now.duration_since(p.at)),
            p.message
        ));
    }
    (text, code)
}

/// GitHub, Codex, Antigravity, then Claude Code. The exit code is the worst level
/// across sources; 1 when no source has any data.
fn render_sources(data: &StatusData, tz: &TimeZone) -> (String, u8) {
    let mut sections: Vec<String> = Vec::new();
    let mut code = 0;
    let mut any_data = false;
    if data.collected_at.is_some() {
        let (text, c) = status::render(&data.input());
        sections.push(text);
        code = code.max(c);
        any_data = true;
    }
    // Token lines go right under their source's limit text and never touch
    // `code` or `any_data`.
    let codex_tokens = data
        .codex_tokens
        .as_ref()
        .map(|t| tokens::render_line("Codex", t, false));
    let claude_tokens = data
        .claude_tokens
        .as_ref()
        .map(|t| tokens::render_line("Claude Code", t, true));
    let mut token_only: Vec<String> = Vec::new();
    if let Some(c) = &data.codex {
        let mut text = codex::render(c, data.now, tz);
        text.push_str(codex_tokens.as_deref().unwrap_or(""));
        sections.push(text);
        code = code.max(forecast::level_code(codex::level(c, data.now)));
        any_data = true;
    } else if data.codex_collected {
        let mut text = "Codex: no rate-limit data found in the session logs\n".to_string();
        text.push_str(codex_tokens.as_deref().unwrap_or(""));
        sections.push(text);
    } else {
        token_only.extend(codex_tokens.clone());
    }
    if let Some(a) = &data.antigravity {
        sections.push(antigravity::render(a, data.now, tz));
        code = code.max(forecast::level_code(antigravity::level(a, data.now)));
        any_data |= a.has_data();
    }
    if let Some(c) = &data.claude {
        let mut text = claude::render(c, data.now, tz);
        text.push_str(claude_tokens.as_deref().unwrap_or(""));
        sections.push(text);
        code = code.max(forecast::level_code(claude::level(c, data.now)));
        any_data = true;
    } else if any_data {
        // Not an error and not a threshold: nothing collected yet.
        let mut text = format!("{}\n", claude::NO_DATA);
        text.push_str(claude_tokens.as_deref().unwrap_or(""));
        sections.push(text);
    } else {
        token_only.extend(claude_tokens.clone());
    }
    if !any_data {
        // Only token totals (or nothing): the exit code stays "no limit data".
        if !token_only.is_empty() {
            return (token_only.concat(), 1);
        }
        return (
            "No data yet: run `agent-meter collect` first.\n".to_string(),
            1,
        );
    }
    if !token_only.is_empty() {
        sections.push(token_only.concat());
    }
    (sections.join("\n"), code)
}

/// The budget alert, or while GitHub refuses to start jobs the alert about
/// that instead: it says more than an estimate.
fn alert_github(store: &Store, notifier: &dyn notify::Notifier, data: &StatusData) -> Result<()> {
    let Some(eval) = status::evaluate(&data.input()) else {
        return Ok(());
    };
    let refused = data
        .refusals
        .filter(|_| status::is_blocked(&data.input(), &eval.forecast));
    // Also run when nothing is blocked, so that the next block is news again.
    alert::apply_keyed(
        store,
        notifier,
        alert::BLOCKED_STATE_KEY,
        alert::TITLE,
        refused.map_or(forecast::Level::Ok, |_| forecast::Level::Critical),
        &|_| alert::blocked_body(refused.map_or(0, |r| r.count)),
        data.cycle_start,
        data.now,
    )?;
    if refused.is_none() {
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

/// Show toasts for the selected sources; problems are reported on stderr and
/// never stop the other sources.
fn run_alerts(store: &Store, notifier: &dyn notify::Notifier, sources: &[Source]) {
    let loaded = time::system_zone().and_then(|tz| Ok((StatusData::load(store, &tz)?, tz)));
    let (data, tz) = match loaded {
        Ok(d) => d,
        Err(e) => {
            eprintln!("agent-meter: error: alerts: {e:#}");
            return;
        }
    };
    if sources.contains(&Source::Github)
        && let Err(e) = alert_github(store, notifier, &data)
    {
        eprintln!("agent-meter: error: github alert: {e:#}");
    }
    if sources.contains(&Source::Codex)
        && let Some(c) = &data.codex
    {
        let today = time::local_date(data.now, &tz);
        if let Err(e) = alert::apply_keyed(
            store,
            notifier,
            alert::CODEX_STATE_KEY,
            alert::CODEX_TITLE,
            codex::level(c, data.now),
            &|level| codex::alert_body(c, level, data.now, &tz),
            codex::cycle_start(c, today),
            data.now,
        ) {
            eprintln!("agent-meter: error: codex alert: {e:#}");
        }
        // Free resets that are about to expire: once per credit (keyed by expiry).
        for (key, text) in codex::expiring_credits(c, data.now, &tz) {
            if let Err(e) =
                alert::apply_once(store, notifier, &key, alert::CODEX_TITLE, &text, data.now)
            {
                eprintln!("agent-meter: error: codex credit alert: {e:#}");
            }
        }
    }
    if sources.contains(&Source::Antigravity)
        && let Some(q) = data.antigravity.as_ref().and_then(|a| a.quota.as_ref())
    {
        let today = time::local_date(data.now, &tz);
        if let Err(e) = alert::apply_keyed(
            store,
            notifier,
            alert::ANTIGRAVITY_STATE_KEY,
            alert::ANTIGRAVITY_TITLE,
            agy::level(q, data.now),
            &|level| agy::alert_body(q, level, data.now, &tz),
            agy::cycle_start(q, data.now, today),
            data.now,
        ) {
            eprintln!("agent-meter: error: antigravity alert: {e:#}");
        }
    }
    if sources.contains(&Source::Claude)
        && let Some(c) = &data.claude
    {
        let today = time::local_date(data.now, &tz);
        if let Err(e) = alert::apply_keyed(
            store,
            notifier,
            alert::CLAUDE_STATE_KEY,
            alert::CLAUDE_TITLE,
            claude::level(c, data.now),
            &|level| claude::alert_body(c, level, data.now, &tz),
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
            refusals: None,
            codex: None,
            codex_collected: false,
            antigravity: None,
            claude: None,
            claude_tokens: None,
            codex_tokens: None,
            problems: vec![],
        }
    }

    #[derive(Default)]
    struct Toasts(std::cell::RefCell<Vec<String>>);
    impl notify::Notifier for Toasts {
        fn notify(&self, _: &str, body: &str) -> Result<()> {
            self.0.borrow_mut().push(body.to_string());
            Ok(())
        }
    }

    #[test]
    fn a_block_raises_its_own_toast_once() {
        let store = Store::open_in_memory().unwrap();
        let toasts = Toasts::default();
        let at = |now: &str, used: f64, runs: Option<i64>| {
            let mut data = empty_data(now);
            data.collected_at = Some(data.now);
            data.daily = vec![("2026-12-18".parse().unwrap(), used)];
            data.refusals = runs.map(|runs_since_start| store::Refusals {
                count: 4,
                last: "2026-12-19T09:30:00Z".parse().unwrap(),
                runs_since_start,
            });
            alert_github(&store, &toasts, &data).unwrap();
            toasts.0.borrow_mut().drain(..).collect::<Vec<_>>()
        };
        let one = |got: Vec<String>, start: &str| {
            assert!(got.len() == 1 && got[0].starts_with(start), "{got:?}");
        };
        let blocked = "GitHub is refusing to start jobs";
        // The budget was announced first: the block is still news.
        one(at("2026-12-19T09:00:00Z", 12.5, None), "Budget used up");
        one(at("2026-12-19T10:00:00Z", 12.5, Some(2)), blocked);
        assert!(at("2026-12-19T11:00:00Z", 12.5, Some(2)).is_empty());
        one(at("2026-12-20T10:00:00Z", 12.5, Some(2)), blocked);
        // Jobs start again, later a new block: news again, at any estimate.
        assert!(at("2026-12-20T11:00:00Z", 0.1, Some(0)).is_empty());
        assert!(at("2026-12-20T11:30:00Z", 0.1, Some(1)).is_empty());
        one(at("2026-12-20T12:00:00Z", 0.1, Some(2)), blocked);
    }

    #[test]
    fn both_antigravity_problems_are_reported() {
        let err = |m: &'static str| anyhow::anyhow!(m);
        assert_eq!(antigravity_outcome(Ok(None), Ok(())).unwrap(), None);
        let warn = || Ok(Some("activity unavailable: locked".to_string()));
        assert_eq!(
            antigravity_outcome(warn(), Ok(())).unwrap().unwrap(),
            "activity unavailable: locked"
        );
        let both = antigravity_outcome(warn(), Err(err("timed out"))).unwrap_err();
        assert_eq!(
            both.to_string(),
            "activity unavailable: locked; quota: timed out"
        );
        // A long first problem does not push the second one out.
        let long = Ok(Some("x".repeat(500)));
        let both = antigravity_outcome(long, Err(err("timed out"))).unwrap_err();
        let store = Store::open_in_memory().unwrap();
        finish_source(&store, Source::Antigravity, Err(both));
        let kept = &collect::problems(&store, &["antigravity"]).unwrap()[0].1;
        assert!(kept.message.ends_with("; quota: timed out"), "{kept:?}");
        let e = antigravity_outcome(Err(err("no home")), Ok(())).unwrap_err();
        assert_eq!(e.to_string(), "activity: no home");
    }

    #[test]
    fn collect_outcomes_are_remembered_for_status() {
        let store = Store::open_in_memory().unwrap();
        let names = Source::ALL.map(Source::name);
        let seen = || -> Vec<(String, String)> {
            collect::problems(&store, &names)
                .unwrap()
                .into_iter()
                .map(|(s, p)| (s, p.message))
                .collect()
        };
        assert!(!finish_source(
            &store,
            Source::Codex,
            Err(anyhow::anyhow!("timed out"))
        ));
        // A warning does not fail the collect but is remembered as well.
        assert!(finish_source(
            &store,
            Source::Github,
            Ok(Some("1 repo skipped".into()))
        ));
        assert_eq!(
            seen(),
            vec![
                ("github".to_string(), "1 repo skipped".to_string()),
                ("codex".to_string(), "timed out".to_string()),
            ]
        );
        assert!(finish_source(&store, Source::Codex, Ok(None)));
        assert!(finish_source(&store, Source::Github, Ok(None)));
        assert!(seen().is_empty());
    }

    #[test]
    fn status_shows_collect_problems_without_changing_the_exit_code() {
        let problem = || {
            vec![(
                "codex".to_string(),
                collect::Problem {
                    at: "2026-12-19T16:00:00Z".parse().unwrap(),
                    message: "timed out".into(),
                },
            )]
        };
        let line = "Last collect problem, codex (2 h ago): timed out\n";
        let mut data = empty_data("2026-12-19T18:00:00Z");
        data.problems = problem();
        let (text, code) = render_status(&data, &TimeZone::UTC);
        assert_eq!(code, 1);
        assert!(
            text.starts_with("No data yet") && text.ends_with(line),
            "{text}"
        );
        data.codex = Some(codex_data(10.0));
        let (text, code) = render_status(&data, &TimeZone::UTC);
        assert_eq!(code, 0);
        assert!(text.ends_with(&format!("\n\n{line}")), "{text}");
    }

    fn codex_data(weekly: f64) -> codex::CodexData {
        codex::CodexData {
            from_logs: false,
            credits: Default::default(),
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
        let (text, code) = render_status(&empty_data("2026-12-19T18:00:00Z"), &TimeZone::UTC);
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
        assert_eq!(render_status(&data, &TimeZone::UTC).1, 1);
    }

    #[test]
    fn status_exit_code_is_the_worst_level() {
        let mut data = empty_data("2026-12-19T18:00:00Z");
        data.codex = Some(codex_data(52.0));
        let (text, code) = render_status(&data, &TimeZone::UTC);
        assert_eq!(code, 0);
        assert!(text.starts_with("Codex (plan: plus): weekly 52%"), "{text}");

        data.codex = Some(codex_data(84.0));
        assert_eq!(render_status(&data, &TimeZone::UTC).1, 2);
        data.codex = Some(codex_data(100.0));
        assert_eq!(render_status(&data, &TimeZone::UTC).1, 3);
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
        let (text, code) = render_status(&data, &TimeZone::UTC);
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
        let (text, code) = render_status(&data, &TimeZone::UTC);
        assert_eq!(code, 0);
        assert!(
            text.contains("Antigravity quota: Gemini Models weekly 24% used"),
            "{text}"
        );
        data.antigravity.as_mut().unwrap().quota = Some(quota(85.0));
        assert_eq!(render_status(&data, &TimeZone::UTC).1, 2);
        data.antigravity.as_mut().unwrap().quota = Some(quota(100.0));
        assert_eq!(render_status(&data, &TimeZone::UTC).1, 3);
    }

    #[test]
    fn claude_section_in_status() {
        let mut data = empty_data("2026-12-19T18:00:00Z");
        data.codex = Some(codex_data(10.0));
        // Nothing collected for Claude: a neutral line, the exit code is unchanged.
        let (text, code) = render_status(&data, &TimeZone::UTC);
        assert_eq!(code, 0);
        assert!(text.ends_with(&format!("{}\n", claude::NO_DATA)), "{text}");
        // Only the missing Claude data: still "no data yet" overall.
        assert_eq!(
            render_status(&empty_data("2026-12-19T18:00:00Z"), &TimeZone::UTC).1,
            1
        );

        let claude_data = |seven: f64| claude::ClaudeData {
            last_seen: Some("2026-12-19T17:50:00Z".parse().unwrap()),
            windows: vec![claude::WindowState {
                window: "7d".into(),
                used_pct: seven,
                resets_at: Some("2026-12-24T07:00:00Z".parse().unwrap()),
            }],
            disabled: None,
        };
        data.claude = Some(claude_data(40.0));
        let (text, code) = render_status(&data, &TimeZone::UTC);
        assert_eq!(code, 0);
        assert!(
            text.contains("Claude Code: week 40% (resets Dec 24 07:00)"),
            "{text}"
        );
        data.claude = Some(claude_data(85.0));
        assert_eq!(render_status(&data, &TimeZone::UTC).1, 2);
        data.claude = Some(claude_data(100.0));
        assert_eq!(render_status(&data, &TimeZone::UTC).1, 3);
        // Claude data alone is data.
        let mut only = empty_data("2026-12-19T18:00:00Z");
        only.claude = Some(claude_data(40.0));
        assert_eq!(render_status(&only, &TimeZone::UTC).1, 0);

        // A disabled source is shown (and is not an error or a threshold).
        let mut off = empty_data("2026-12-19T18:00:00Z");
        off.claude = Some(claude::ClaudeData {
            last_seen: None,
            windows: vec![],
            disabled: Some(claude::Disabled {
                reason: "the reply reports a cost of $0.0004".into(),
                at: "2026-12-19T12:00:00Z".parse().unwrap(),
            }),
        });
        let (text, code) = render_status(&off, &TimeZone::UTC);
        assert_eq!(code, 0);
        assert!(
            text.starts_with("Claude Code: disabled (the reply reports a cost of $0.0004)"),
            "{text}"
        );
    }

    #[test]
    fn token_lines_sit_under_their_source_and_do_not_change_the_exit_code() {
        let totals = |today, week| tokens::Totals {
            today,
            week,
            models: vec![("opus".into(), week)],
        };
        let mut data = empty_data("2026-12-19T18:00:00Z");
        data.codex = Some(codex_data(10.0));
        data.codex_tokens = Some(totals(400_000, 3_100_000));
        data.claude_tokens = Some(totals(1_200_000, 9_800_000));
        let (text, code) = render_status(&data, &TimeZone::UTC);
        assert_eq!(code, 0);
        let codex_line = "Codex tokens: today 400k · 7 days 3.1M\n";
        assert!(text.contains(codex_line), "{text}");
        assert!(text.contains("Codex (plan: plus)"), "{text}");
        assert!(
            text.find("Codex (plan").unwrap() < text.find(codex_line).unwrap(),
            "{text}"
        );
        // Claude has no limit data: its token line follows the neutral line.
        assert!(
            text.ends_with(&format!(
                "{}\nClaude Code tokens: today 1.2M · 7 days 9.8M (opus 100%)\n",
                claude::NO_DATA
            )),
            "{text}"
        );
        // Tokens alone are not limit data: still exit 1, but the lines are shown.
        let mut only = empty_data("2026-12-19T18:00:00Z");
        only.claude_tokens = Some(totals(5, 10));
        let (text, code) = render_status(&only, &TimeZone::UTC);
        assert_eq!(code, 1);
        assert!(text.starts_with("Claude Code tokens:"), "{text}");
        // Without totals the line is omitted.
        data.codex_tokens = None;
        assert!(
            !render_status(&data, &TimeZone::UTC)
                .0
                .contains("Codex tokens")
        );
    }

    #[test]
    fn token_sources_are_selectable_and_separate_from_limits() {
        let cli =
            Cli::try_parse_from(["agent-meter", "collect", "--source", "claude-tokens"]).unwrap();
        let Command::Collect { source, .. } = cli.command else {
            panic!("not collect");
        };
        assert_eq!(selected_sources(&source), vec![Source::ClaudeTokens]);
        let cli =
            Cli::try_parse_from(["agent-meter", "collect", "--source", "codex-tokens"]).unwrap();
        let Command::Collect { source, .. } = cli.command else {
            panic!("not collect");
        };
        assert_eq!(selected_sources(&source), vec![Source::CodexTokens]);
    }

    #[test]
    fn enable_takes_a_source_and_report_is_gone() {
        let cli = Cli::try_parse_from(["agent-meter", "enable", "claude"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Enable {
                source: EnableTarget::Claude
            }
        ));
        assert!(Cli::try_parse_from(["agent-meter", "enable", "codex"]).is_err());
        assert!(Cli::try_parse_from(["agent-meter", "enable"]).is_err());
        assert!(Cli::try_parse_from(["agent-meter", "report"]).is_err());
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
