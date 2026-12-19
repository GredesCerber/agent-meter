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
| Codex | 5-hour and weekly limit usage | Codex session logs |
| Google Antigravity | Daily activity (conversations, agent steps) | Antigravity's local conversation index |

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
agent-meter collect [--notify]            # fetch fresh data; --notify raises a Windows toast
agent-meter status                        # terminal summary with forecast and exit code
agent-meter schedule install [--every N]  # run `collect --notify` every N minutes (default 60, min 15)
agent-meter schedule remove               # delete the scheduled task
agent-meter schedule status               # show the scheduled task
agent-meter report -o out.html            # HTML report with charts (planned)
```

`collect` needs a GitHub token: it reads `GH_TOKEN`, or falls back to `gh auth token`. A repository whose API calls fail is skipped and listed on stderr; the rest is still collected.

**Exit codes of `status`:** `0` fine, `1` error or no data yet, `2` warning (80% or more used, or projected to run out this cycle), `3` budget used up.

**Where the data lives:** `~/.agent-meter/agent-meter.db` (SQLite). Override it with `--db <file>` or the `AGENT_METER_DB` environment variable.

**Alerts:** with `--notify`, a Windows toast appears when the level rises (fine to warning, warning to critical), once per level per billing cycle, plus a reminder every 24 hours while the level stays at warning or critical. A new billing cycle starts afresh. `schedule install` registers a Task Scheduler task that runs only while you are logged on, with no visible window; use `--dry-run` to see the exact `schtasks` command first. Install it from a stable location (`cargo install --path .`), not from `target/`. On other systems, run `agent-meter collect --notify` from cron.

## Building

```
cargo build --release
```

Requires Rust 1.99 (pinned in `rust-toolchain.toml`).

## License

[MIT](LICENSE)
