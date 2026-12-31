# agent-meter

[![CI](https://github.com/GredesCerber/agent-meter/actions/workflows/ci.yml/badge.svg)](https://github.com/GredesCerber/agent-meter/actions/workflows/ci.yml)
[Русская версия](README.ru.md)

> **No longer developed** (closed on 2026-12-25). The last release is [0.2.0](https://github.com/GredesCerber/agent-meter/releases/tag/v0.2.0). Later fixes are only in `main`, listed in the [changelog](CHANGELOG.md) as 0.2.1 (unreleased). This page describes `main`: 0.2.0 has no `BLOCKED` state and no `Last collect problem` lines, bills a GitHub job that never got a runner as a full minute, and does not remove old limit snapshots.

**Know before you hit the limit.**

![agent-meter status](docs/demo-status.svg)

*Demo data*

AI coding agents run into rolling usage limits at the worst moment, and the free GitHub Actions minutes are gone by the 19th. agent-meter is a small local tool that shows your live Claude Code, Codex and Antigravity limits, forecasts when the GitHub Actions budget will run out, and sends a Windows toast while there is still time to react.

It spends **zero tokens**. Every source is read from something that never calls a model (see [Why it costs nothing](#why-it-costs-nothing)). It is about now and what comes next: weekly history is the job of another tool.

## Install

Download the zip (Windows) or tar.gz (Linux) of 0.2.0 from the [Releases page](https://github.com/GredesCerber/agent-meter/releases) and put `agent-meter` on your `PATH`. Or build `main` from source, with the later fixes:

```
cargo install --git https://github.com/GredesCerber/agent-meter --locked
```

Then:

```
agent-meter collect           # fetch fresh data from all sources
agent-meter status            # show limits, forecasts and the exit code
agent-meter schedule install  # collect and alert automatically (Windows)
```

The Windows exe needs the Visual C++ runtime, which many computers already have. If Windows says that `VCRUNTIME140.dll` was not found, install the X64 package from [Microsoft's page](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist).

The Windows exe is not code-signed, so SmartScreen may warn the first time you run it. Each release lists SHA-256 checksums next to the files. The state and history of the project are in [docs/STATUS.md](docs/STATUS.md).

## What it tracks

| Source | What | Where the data comes from |
|---|---|---|
| Claude Code | Live 5-hour session, weekly and per-model weekly (for example Fable) limits, with alerts | The official `claude -p /usage` command (local, no model call) |
| Codex | Live 5-hour and weekly limits, free rate-limit resets and when they expire, with alerts | The official `codex app-server` (`account/rateLimits/read`); the session logs under `~/.codex/sessions` only as a fallback |
| Google Antigravity | Quota (per limit bucket, with alerts) plus daily activity (conversations, agent steps) | Quota: the official `agy usage --json` (Antigravity CLI 1.5.22 or newer, installed and signed in). Activity: `~/.gemini/antigravity/conversation_summaries.db`, opened read-only; titles and paths are never read |
| GitHub Actions | Cost this billing cycle per repository, in dollars and Linux-equivalent minutes, and a forecast of when the free budget runs out | GitHub REST API (job timings) |

## How it works

```
 claude /usage ─────┐
 codex app-server ──┤
 agy usage ─────────┼─> agent-meter collect ─> SQLite snapshots ─> forecast ─> status / Windows toast
 Antigravity DB ────┤
 GitHub API ────────┘
```

- **Local-first.** Everything stays on your machine: no server, no account, no telemetry. Private repository names never leave the laptop.
- **One binary.** Written in Rust; nothing to install besides the exe (plus the CLIs you already use and, on Windows, the Visual C++ runtime).
- **Honest numbers.** When a figure is an estimate it says so; when a source goes quiet it shows "last seen", never a fake zero.

## Why it costs nothing

- **Claude Code:** `/usage` is a slash command the CLI answers by itself, locally, with no model call. agent-meter starts it with every tool and MCP server disabled and checks the reply on every run: if it ever reports a cost or a model turn, or stops looking like a usage report, the source switches itself off, shows a toast and stays off until you run `agent-meter enable claude`.
- **Codex:** the app-server is asked for exactly three things (`initialize`, `initialized`, `account/rateLimits/read`; anything else is refused in code) and is stopped right after the answer. No conversation is started.
- **Antigravity:** `agy usage --json` only reports the quota; the activity comes from a local file.
- **GitHub:** read-only REST calls.

## Usage

```
agent-meter collect [--notify]            # fetch fresh data from all sources; --notify raises a Windows toast
agent-meter collect --source codex        # only some sources (github, codex, antigravity, claude; repeatable)
agent-meter status                        # GitHub, Codex, Antigravity and Claude Code sections, forecast and exit code
agent-meter enable claude                 # switch Claude Code back on after the cost guard stopped it
agent-meter schedule install [--every N]  # run `collect --notify` every N minutes (default 60, min 15)
agent-meter schedule remove               # delete the scheduled task
agent-meter schedule status               # show the scheduled task
```

`collect` needs a GitHub token: it reads `GH_TOKEN`, or falls back to `gh auth token`. A repository whose API calls fail is skipped and listed on stderr; the rest is still collected.

**GitHub Actions cost:** each job on a GitHub-hosted runner in a private repository is rounded up to a whole minute. A job that never got a runner (no runner, no steps) costs nothing. That is what GitHub creates when it refuses to start jobs, usually because the included minutes or a spending budget are used up; `status` then shows `BLOCKED: GitHub is refusing to start jobs (...)` until a later job starts normally. A single job without a runner can also be a GitHub outage, so `BLOCKED` needs a second sign: such jobs in two different runs with no normal start in between, or 80% of the budget used; before that `status` only mentions the job. **A false alarm is still possible:** a longer outage looks exactly the same, and the alarm then stays until the next job on a GitHub-hosted runner in a private repository has started and finished. The billing page is the final word. Meanwhile the exit code is `3`, and `collect --notify` shows a toast about it (once, then every 24 hours) in place of the budget alert. GitHub lists at most 1000 runs per repository and cycle here; when more runs than that appear between two collects, `collect` and `status` warn until the end of the cycle that some are missing.

Sources are independent: if one fails (no token, unreadable file) the error goes to stderr, the others are still collected and `collect` exits with `1`. A missing Antigravity database is reported as "not installed"; a locked one as "data unavailable", and neither fails the run. A missing Antigravity CLI is reported as "not available" and does not fail the run either. `status` ends with the last collect problem of every source, for example `Last collect problem, codex (2 h ago): ...`, until that source is collected without one.

**Claude Code limits:** `collect` runs `claude -p /usage --output-format json --no-session-persistence --strict-mcp-config --model haiku --tools ""` from `~/.agent-meter` with no window and a 60-second limit (the whole process tree is killed on a timeout), and reads only the `Current session` and `Current week (...)` lines of the answer. Those become the windows `5h`, `7d` and, for a model-specific week, `7d-<model>` (for example `7d-fable`). The reset times are read as local time. The rest of the answer is ignored and never stored. The CLI is found via `AGENT_METER_CLAUDE_PATH`, then `PATH`, then `~/.local/bin` (an npm `.cmd` shim works too). `status` shows `Claude Code: session 35% (resets 05:20), week 46% (resets Dec 24 21:00), Fable week 12%`, with "last seen" when the data is older than 6 hours. The alert is a warning when the live all-models week reaches 80% (the Fable week: 90%) and critical when any live window reaches 100%; the session window alone never warns. A failed call (timeout, sign-in problem) is an ordinary error and does not switch the source off; only the cost guard does.

**Codex limits:** `collect` asks the official app-server (`AGENT_METER_CODEX_PATH`, else `codex` on `PATH`, an npm `.cmd` shim included) for the 5-hour and weekly windows, the plan and the free rate-limit resets, in at most 20 seconds. When a free reset is available, `status` adds `1 free full reset available (expires Dec 26)`, and a toast says so once per reset when it will expire in under 48 hours. If the app-server cannot be read, the session logs (`~/.codex/sessions/**/*.jsonl`, or `$CODEX_HOME/sessions`) are read instead, incrementally (a cursor per file, only complete lines), and `status` says "from session logs". A snapshot is stored only when a window's percentage or reset time changes (the moving reset time of an unused 5-hour window does not count). `status` shows the latest value per window with local times, and "0% since reset" when a window has reset with no session since. There is no forecast for these windows; the alert is a warning when the weekly window reaches 80% and critical at 100% or when Codex reports the limit as reached (the 5-hour window alone never warns). agent-meter never writes to the Codex folder itself; the app-server it starts may refresh Codex's own sign-in.

**Antigravity:** conversations are counted on the local day they were last modified, so a conversation that keeps being used moves to its latest day. The quota is not stored on disk, so it comes from the official CLI: `agy usage --json` (run with no window and a 120-second limit; it can take about a minute). Set `ANTIGRAVITY_CLI_PATH` if `agy` is not on `PATH` (on Windows `%LOCALAPPDATA%\agy\bin\agy.exe` is tried automatically). `status` shows one entry per limit bucket with its reset time; a snapshot is stored only when a bucket changes. The alert is a warning when a live bucket reaches 80% used and critical at 100%. Activity and quota are collected independently: if one fails the other is still stored.

**Exit codes of `status`:** `0` fine, `1` error or no data yet, `2` warning, `3` critical; with several sources it is the worst level of all of them. For GitHub, warning means 80% or more used or projected to run out this cycle, critical means the budget is used up or GitHub is refusing to start jobs.

**Token totals:** `status` also shows one line per agent, for example `Claude Code tokens: today 1.2M · 7 days 9.8M (opus 61%, sonnet 30%, haiku 9%)`, under that agent's limit line. They are read for free from local files only: Claude Code transcripts (`~/.claude/projects`, or `$CLAUDE_CONFIG_DIR/projects`, including subagent transcripts) and the Codex session logs (`~/.codex/sessions`). Only token counts, model names and timestamps are kept (40 days, per local day and model); no text, paths or session ids are stored. The number is input + output + cache writes for Claude Code and uncached input + output for Codex; **cache reads are not counted** (they dominate and are cheap) but are stored separately. Each Claude message is counted once even when it appears on several lines or in several transcripts. Models are shown by family (opus, sonnet, haiku); the top three plus "other". `collect --source claude-tokens` and `--source codex-tokens` read just these files (`--source claude` only asks `claude -p /usage` for the limits). Token lines never change exit codes or alerts, and are left out when there is no data.

**Where the data lives:** `~/.agent-meter/agent-meter.db` (SQLite). Override it with `--db <file>` or the `AGENT_METER_DB` environment variable. `collect` removes limit snapshots older than 40 days, but always keeps the newest one of every window.

**Alerts:** with `--notify`, a Windows toast appears when the level of a source rises (fine to warning, warning to critical), once per level per billing cycle (for Codex: per weekly window; GitHub and Codex are tracked separately), plus a reminder every 24 hours while the level stays at warning or critical. A new billing cycle starts afresh. `schedule install` registers a Task Scheduler task that runs only while you are logged on, with no visible window; use `--dry-run` to see the exact `schtasks` command first. Install it from a stable location (`cargo install --path .`), not from `target/`. On other systems, run `agent-meter collect --notify` from cron.

## Building

```
cargo build --release
```

Requires Rust 1.100 (pinned in `rust-toolchain.toml`).

## License

[MIT](LICENSE)
