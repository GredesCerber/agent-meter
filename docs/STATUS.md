# Status

Updated: 2026-12-19, Claude

## Goal
Build agent-meter v1: a local dashboard that shows GitHub Actions minutes for every repository of the account plus Claude Code and Codex limit usage, forecasts when each budget runs out, and warns early.

## Plan (draft, waiting for review and approval)

**Goal in one line:** one command collects usage from GitHub, Claude Code and Codex, keeps a history, forecasts exhaustion and raises an alert before a budget is crossed.

**v1 includes**
- GitHub Actions: minutes used this billing month, per repository and per workflow, with the OS multiplier (Linux x1, Windows x2, macOS x10). Only private repositories count toward the 2,000 free minutes; public ones are shown as free.
- Claude Code: 5-hour and 7-day limit usage (% and reset time) over time; token usage per project from local session logs.
- Codex: 5-hour and weekly limit usage from local session logs.
- Forecast: projected month-end minutes and the date each budget hits 80% / 100%, from the recent burn rate.
- Alerts: Windows toast notification and a non-zero exit code / summary line for scripts; thresholds in a config file.
- Dashboard: a local web page (`agent-meter serve`) with charts and a "top spenders" table; also `agent-meter status` for the terminal.

**v1 leaves out**
- Hosting anything public (usage data and private repo names stay on the laptop).
- Money in currency for API keys (Anthropic/OpenAI API billing), org accounts, multiple users.
- Automatically changing CI (it only recommends, e.g. "repo X: 95% of minutes, add paths-ignore").

**Architecture**
- Rust workspace, one binary `agent-meter`:
  - `collect` - collectors behind one trait (`Source`): `github` (REST via `reqwest`), `claude` (session JSONL + limit snapshots), `codex` (session JSONL). Each returns normalized `Sample { source, scope, metric, value, unit, at }`.
  - Storage: SQLite (`rusqlite`, bundled) in the user's data dir; idempotent upserts so re-runs are safe.
  - `forecast` - pure functions over the stored series (linear burn rate over a sliding window, reset-aware for rolling limits). Unit-tested with fixtures.
  - `serve` - `axum` serves a JSON API and an embedded static dashboard (single-page, TypeScript + a small chart lib, built once and embedded with `include_dir`/`rust-embed`), so the user runs one exe.
  - `notify` - Windows toast; threshold state stored so the same alert is not repeated.
- Why it fits: data is local (logs on the laptop), so a local binary is the natural place; Rust gives a single fast exe with no runtime to install, and it is a portfolio stack the user wants to show. SQLite keeps history without a server. The forecast logic is pure and testable.
- GitHub data path: preferred is the billing usage API (`/users/{user}/settings/billing/usage`, needs a token with the `user` scope or a fine-grained token with "Plan: read"); fallback with today's token is an estimate from workflow runs -> jobs (`started_at`/`completed_at`, runner labels), rounded up per job like GitHub bills. The dashboard labels which one it shows.
- Claude limits: Claude Code only exposes `rate_limits` to the statusline command. v1 adds a tiny "tap": the statusline appends a timestamped snapshot line to a JSONL file that `collect` reads. That edit lives in `agent-config` (see Open questions).
- Scheduling: `agent-meter collect --notify` every 30-60 min via Windows Task Scheduler (registered only with the user's "да").
- CI for this repo: public, so Actions minutes are free; still `paths-ignore` for docs, `cargo fmt --check`, `clippy -D warnings`, `cargo test` on Windows and Linux.

**Steps**
1. Scaffold: Cargo workspace, `rust-toolchain.toml`, CI, README.md + README.ru.md skeleton, fixtures with made-up data.
2. GitHub collector (fallback estimator first, billing API when the token allows) + SQLite storage + `status` command.
3. Codex and Claude collectors (session logs, limit snapshots via the statusline tap).
4. Forecast and alerts (thresholds, dedup, toast), with unit tests on fixtures.
5. Dashboard (`serve`): charts per source, top repositories, forecast lines.
6. Scheduled run on the laptop + README with screenshots (demo data) and a short architecture section in both languages; tag v0.1.0 with a Windows release binary.

**Risks**
- The job-based estimate can differ from GitHub's billed minutes (rounding, cancelled jobs, larger runners); show it as an estimate and compare with the billing page once.
- Claude Code and Codex log formats are undocumented and may change; parsers are tolerant and covered by fixture tests, and a format change produces a visible "source stale" warning instead of wrong numbers.
- Claude limit history exists only from the day the tap is installed.

**Open questions**
- May agent-meter get a token with the `user` scope (or a fine-grained "Plan: read" token) for exact billing numbers, or stay on the estimate?
- May the statusline in `agent-config` append limit snapshots (one line per refresh, rate-limited) for Claude history?
- Alerts: is a Windows toast enough, or also a phone push (e.g. ntfy / Telegram)?

## In progress
- Plan review.

## Decisions
- 2026-12-19 - Public repository GredesCerber/agent-meter, README in English and Russian - portfolio project (user's decision).
- 2026-12-19 - Local-first, no public hosting of usage data - private repository names and usage must not leak.

## Next steps
1. Advisor review of the plan, then the user's approval.
2. Step 1 of the plan.

## Gotchas
- `gh api` in Git Bash: omit the leading slash in the endpoint, or Git Bash rewrites it into a Windows path.
