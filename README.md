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

## Planned commands

```
agent-meter collect --notify   # fetch fresh data, alert on crossed thresholds
agent-meter status             # terminal summary; non-zero exit when a threshold is crossed
agent-meter report -o out.html # self-contained HTML report with charts
```

## Building

```
cargo build --release
```

Requires Rust 1.99 (pinned in `rust-toolchain.toml`).

## License

[MIT](LICENSE)
