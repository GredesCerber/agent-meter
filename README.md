# agent-meter

[![CI](https://github.com/GredesCerber/agent-meter/actions/workflows/ci.yml/badge.svg)](https://github.com/GredesCerber/agent-meter/actions/workflows/ci.yml)
[Русская версия](README.ru.md)

**Know when your AI agents will run out before they do.**

AI coding agents are cheap until they aren't. They push branches that start CI runs, they keep hitting rolling usage limits, and the free GitHub Actions minutes are gone by the 19th. agent-meter is a small local tool that watches all of it in one place, forecasts when each budget runs out and warns you while there is still time to react.

> Status: early development. The plan and progress are in [docs/STATUS.md](docs/STATUS.md).

## What it tracks

| Source | What | Where the data comes from |
|---|---|---|
| GitHub Actions | Cost this billing cycle per repository, in dollars and Linux-equivalent minutes | GitHub REST API (job timings, or the billing API with a "Plan: read" token) |
| Claude Code | 5-hour and 7-day limit usage | Snapshots written by your statusline command |
| Codex | 5-hour and weekly limit usage, with alerts | `~/.codex/sessions/**/*.jsonl` (or `$CODEX_HOME/sessions`), read incrementally, read-only |
| Google Antigravity | Quota (per limit bucket, with alerts) plus daily activity (conversations, agent steps) | Quota: the official `agy usage --json` (Antigravity CLI 1.5.22 or newer, installed and signed in). Activity: `~/.gemini/antigravity/conversation_summaries.db`, opened read-only; titles and paths are never read |

## How it works

```
 GitHub API ─┐
 Claude tap ─┼─> agent-meter collect ─> SQLite history ─> forecast ─> status / report / Windows toast
 Codex logs ─┤
 Antigravity ┘
```

- **Local-first.** Everything stays on your machine: no server, no account, no telemetry. Private repository names never leave the laptop.
- **One binary.** Written in Rust; nothing to install besides the exe.
- **Honest numbers.** When a figure is an estimate it says so; when a source goes quiet it shows "last seen", never a fake zero.

## Usage

```
agent-meter collect [--notify]            # fetch fresh data from all sources; --notify raises a Windows toast
agent-meter collect --source codex        # only some sources (github, codex, antigravity; repeatable)
agent-meter status                        # GitHub, Codex and Antigravity sections, forecast and exit code
agent-meter schedule install [--every N]  # run `collect --notify` every N minutes (default 60, min 15)
agent-meter schedule remove               # delete the scheduled task
agent-meter schedule status               # show the scheduled task
agent-meter report -o out.html            # HTML report with charts (planned)
```

`collect` needs a GitHub token: it reads `GH_TOKEN`, or falls back to `gh auth token`. A repository whose API calls fail is skipped and listed on stderr; the rest is still collected.

Sources are independent: if one fails (no token, unreadable file) the error goes to stderr, the others are still collected and `collect` exits with `1`. A missing Antigravity database is reported as "not installed"; a locked one as "data unavailable", and neither fails the run. A missing Antigravity CLI is reported as "not available" and does not fail the run either.

**Codex limits:** the logs are read incrementally (a cursor per file, only complete lines), so after the first run a collect takes a fraction of a second. A snapshot is stored only when a window's percentage or reset time changes. `status` shows the latest value per window with local times, and "0% since reset" when a window has reset with no session since. There is no forecast for these windows; the alert is a warning when the weekly window reaches 80% and critical at 100% or when Codex reports the limit as reached (the 5-hour window alone never warns).

**Antigravity:** conversations are counted on the local day they were last modified, so a conversation that keeps being used moves to its latest day. The quota is not stored on disk, so it comes from the official CLI: `agy usage --json` (run with no window and a 120-second limit; it can take about a minute). Set `ANTIGRAVITY_CLI_PATH` if `agy` is not on `PATH` (on Windows `%LOCALAPPDATA%\agy\bin\agy.exe` is tried automatically). `status` shows one entry per limit bucket with its reset time; a snapshot is stored only when a bucket changes. The alert is a warning when a live bucket reaches 80% used and critical at 100%. Activity and quota are collected independently: if one fails the other is still stored.

**Exit codes of `status`:** `0` fine, `1` error or no data yet, `2` warning, `3` critical; with several sources it is the worst level of all of them. For GitHub, warning means 80% or more used or projected to run out this cycle, critical means the budget is used up.

**Where the data lives:** `~/.agent-meter/agent-meter.db` (SQLite). Override it with `--db <file>` or the `AGENT_METER_DB` environment variable.

**Alerts:** with `--notify`, a Windows toast appears when the level of a source rises (fine to warning, warning to critical), once per level per billing cycle (for Codex: per weekly window; GitHub and Codex are tracked separately), plus a reminder every 24 hours while the level stays at warning or critical. A new billing cycle starts afresh. `schedule install` registers a Task Scheduler task that runs only while you are logged on, with no visible window; use `--dry-run` to see the exact `schtasks` command first. Install it from a stable location (`cargo install --path .`), not from `target/`. On other systems, run `agent-meter collect --notify` from cron.

## Building

```
cargo build --release
```

Requires Rust 1.99 (pinned in `rust-toolchain.toml`).

## License

[MIT](LICENSE)
