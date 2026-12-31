# Changelog

All notable changes to this project are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project follows
[Semantic Versioning](https://semver.org/).

## [0.2.1] - unreleased

Merged into `main` on 2026-12-24 but never released: the project was closed on 2026-12-25. To get these changes, build from source.

### Fixed

- GitHub Actions jobs that never got a runner now cost nothing. When a private account runs out of included minutes, GitHub creates jobs that end at once without a runner; each was billed as a full minute, so the estimate and the forecast were wrong exactly while the account was blocked. Jobs cancelled in the queue are covered too.
- Jobs already stored by 0.2.0 or older are corrected: finished runs of the current cycle with billed, unsuccessful jobs are fetched once more (at most 100 runs per collect). If that request fails, new data is still stored and the run is tried again next time.
- Jobs on your own runner are free also when their label does not say `self-hosted` (successful jobs stored by 0.2.0 keep their cost until the cycle ends).
- An idle Codex 5-hour window (0% used) reports a reset time that moves with the clock; it no longer adds a database row on every collect.
- An alert is no longer repeated when the reported reset time jitters across midnight UTC.

### Added

- `status` says `BLOCKED` when GitHub is refusing to start jobs (jobs without a runner in two different runs, or one when 80% of the budget is used), until a later job starts normally. Meanwhile it exits with `3`, and `collect --notify` shows a toast.
- `status` shows the last collect problem of every source, so failures of the hidden scheduled task are visible. These problems do not change the exit code.
- A warning, on stderr and in `status`, when more runs appeared between two collects than the 1000 GitHub lists at most, so that some are missing from the estimate.
- Limit snapshots older than 40 days (except the newest one of every window) and the read positions of log files deleted long ago are removed on `collect`.

### Compatibility

- The database gets one new column on first use. Existing databases keep working, and 0.2.0 can still open an upgraded one.

## [0.2.0] - 2026-12-22

### Changed

- chrono replaced by jiff (chrono is unmaintained, RUSTSEC-2026-0543). Stored data and output formats are unchanged.
- A Claude Code reset time that falls in the hour a DST change skips is now shown moved forward instead of being dropped.
- If the system time zone cannot be determined, agent-meter warns on stderr and shows times and local days in UTC instead of failing.
- On Windows the local time zone now comes from the Windows zone name plus the IANA time zone database bundled in the binary (Windows' own rule tables and the "adjust for daylight saving time" switch are not used), and the `TZ` environment variable is honoured. Displayed times and local token/activity days follow that zone.
- Building from source now needs Rust 1.100 (was 1.99); rustup installs the pinned toolchain automatically.

## [0.1.0] - 2026-12-20

First public release.

### Added

- Live limits for **Claude Code** (5-hour session, weekly and per-model weekly windows, read from the official `claude -p /usage` command).
- Live limits for **Codex** (5-hour and weekly windows, plan, free rate-limit resets and when they expire, read from the official `codex app-server`; the session logs are only a fallback).
- **Google Antigravity** quota per limit bucket (official `agy usage --json`) and daily activity from the local database.
- **GitHub Actions** cost per private repository for the billing cycle, in dollars and Linux-equivalent minutes, with a forecast of when the free budget runs out.
- `status` command with a combined view, a forecast and exit codes (`0` fine, `1` error or no data, `2` warning, `3` critical).
- Windows toast alerts (`collect --notify`): once per level per cycle, plus a 24-hour reminder while a warning or critical level lasts.
- `schedule install | remove | status` to run `collect --notify` from Windows Task Scheduler.
- Cost guard for Claude Code: the source switches itself off if `/usage` ever reports a cost or a model turn; `enable claude` turns it back on.
- Token totals (today and 7 days, with the share per model) for Claude Code and Codex, read for free from local transcripts and session logs.

### Scope

agent-meter is about live limits and early alerts. It keeps no usage history and has no report command; it spends no tokens.

[0.2.1]: https://github.com/GredesCerber/agent-meter/compare/v0.2.0...main
[0.2.0]: https://github.com/GredesCerber/agent-meter/releases/tag/v0.2.0
[0.1.0]: https://github.com/GredesCerber/agent-meter/releases/tag/v0.1.0
