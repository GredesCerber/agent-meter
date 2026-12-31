# Status

Updated: 2026-12-31, Claude

**Closed on 2026-12-25:** the user does not use agent-meter. No further work is planned.
- 0.2.1 is merged in `main` (a29a9d3, CI green) but not released: there is no `v0.2.1` tag, the latest release is v0.2.0.
- The laptop still has 0.2.0 and its data in `~/.agent-meter`. The hourly scheduled task `agent-meter` is disabled, not removed; `Enable-ScheduledTask -TaskName agent-meter` turns it back on.
- Documentation only, in a draft PR (2026-12-31): the READMEs say that the project is closed and that 0.2.0 is the last release, the changelog marks 0.2.1 as unreleased (#15), and the Visual C++ runtime that the Windows exe needs is named (#16). No code or build change. If there is ever another release, link the C runtime in first (`target-feature=+crt-static` for `x86_64-pc-windows-msvc`, as in blotfolk).

## Goal
History (the project is closed, see above). Scope since 2026-12-20: live limits + early alerts with zero tokens spent (Claude Code via `claude -p /usage`, Codex via app-server, Antigravity via `agy usage --json`, GitHub Actions run-out forecast). Until 2026-12-25 the user wants as much portfolio value as possible: polish and known limits (v0.2.0 went out on 2026-12-22).
(The original v1 plan below is history; the narrowing decision of 2026-12-20 supersedes its report/tap parts.)

## Plan (approved 2026-12-19)

**Goal in one line:** one command collects usage from GitHub, Claude Code and Codex, keeps a history, forecasts exhaustion and raises an alert before a budget is crossed.

**v1 includes**
- GitHub Actions: estimated cost this billing cycle, per repository, in dollars and Linux-equivalent minutes. Only private repositories on GitHub-hosted standard runners count toward the free minutes; public repos and self-hosted runners are shown as free.
- Month-end forecast and the date the budget hits 80% / 100%, from the recent burn rate.
- Alerts: Windows toast and a non-zero exit code for scripts; thresholds in a config file; the same alert is not repeated.
- Codex: 5-hour and weekly limit usage from local session logs (threshold alerts, history).
- Claude Code: 5-hour and 7-day limit usage, from snapshots the statusline writes (the "tap").
- Google Antigravity (added 2026-12-19 at the user's request): activity per day (conversations, agent steps) from its local `conversation_summaries.db`, read-only. Quota percentages are not stored on disk (see Open questions). Gemini CLI: same treatment if it gets installed (not installed now).
- `agent-meter status` in the terminal and `agent-meter report`, which writes one self-contained HTML file with charts.

**v1 leaves out**
- Public hosting of usage data (private repo names and usage stay on the laptop).
- A web server / SPA dashboard (a static HTML report gives the same view without a Node build).
- Claude token usage per project; forecasts for the 5-hour windows (thresholds are enough there).
- API-key billing in money, org accounts, several users; automatic CI changes (it only recommends).

**Architecture**
- Rust, one binary `agent-meter` with subcommands `collect`, `status`, `report`.
- Sources behind one trait; storage in SQLite (`rusqlite`, bundled) with per-source tables and natural keys, so re-runs are idempotent: Actions jobs keyed by job id + run attempt; limit snapshots keyed by source + window + timestamp, with `resets_at`.
- Forecast and alert rules are pure functions, unit-tested on made-up fixtures.
- GitHub token at runtime from `GH_TOKEN` or `gh auth token`; nothing stored. Default is the job-based estimate (works with the current token). Optional exact mode: a separate fine-grained token with "Plan: read" for the billing usage API, never widening the gh token to the `user` scope.
- Estimator rules: jobs with `filter=all` (re-runs count), time from `started_at` to `completed_at` rounded up to the minute per job, skipped jobs 0, cancelled jobs count the time they ran, self-hosted free; OS multipliers and the current free-plan rules to be checked against GitHub docs in step 2.
- Claude tap: the statusline appends one line to a JSONL file only on change or every N minutes, atomically, inside try/catch. The JSONL schema is documented in the README, so anyone's statusline can feed it. The edit is made by the `agent-config` session.
- Missing data is shown as "last seen at", never as zero (no session open, usage from another device).
- Scheduling: `agent-meter collect --notify` every 30-60 minutes via Windows Task Scheduler.
- Why it fits: the data lives on the laptop, so a local exe is the natural place; Rust gives one fast binary with no runtime to install and is the stack the user wants in the portfolio; SQLite keeps history without a server.
- CI (public repo, minutes are free): `cargo fmt --check`, `clippy -D warnings`, `cargo test` on Windows and Linux; `paths-ignore` for docs.

**Steps**
1. Scaffold: Cargo project, `rust-toolchain.toml`, CI, README.md + README.ru.md skeleton, fixtures with made-up data.
2. GitHub estimator + SQLite + forecast + `status` with a threshold exit code. Acceptance: the estimate for 1-19 December matches the minutes on the GitHub billing page within a few percent.
3. Scheduled run on the laptop + Windows toast with dedup.
4. Codex collector, then the Antigravity activity collector.
5. Claude tap (brief for the `agent-config` session) + Claude collector.
6. `report` HTML, README in both languages with screenshots on demo data, release v0.1.0 with a Windows binary.

**Risks**
- The estimate can differ from billed minutes (rounding, larger runners, pricing changes); it is labelled as an estimate and checked against the billing page in step 2.
- Claude Code and Codex log formats are undocumented and may change; parsers are tolerant, fixture-tested, and a broken source shows as "stale" instead of wrong numbers.
- Claude limit history starts on the day the tap is installed.

**Open questions**
- Exact mode: create a fine-grained token with "Plan: read" later, or stay on the estimate?


## In progress
Nothing. The release of v0.2.1 was cancelled when the project was closed. Old feature branches on origin are merged leftovers.

## Done recently
- 2026-12-23 Merged PR #13 (squash 06aefef): unstarted GitHub jobs cost 0, `BLOCKED` with exit code and toast, pruning, collect problems in `status`, alert jitter, 1000-run warning.
- 2026-12-22 Released v0.2.0 (user's "да"; PR #12, squash f38254b): https://github.com/GredesCerber/agent-meter/releases/tag/v0.2.0. The downloaded files were checked: both checksums match, the Windows exe reports 0.2.0, `status --demo` exits 2. The laptop runs 0.2.0 from `~/.agent-meter` (`status` reads the existing database).
- 2026-12-22 chrono replaced by jiff 1.1 (PR #11, squash 1e6fabe): `src/time.rs` with characterization tests, deny.toml ignore removed, unknown zone -> UTC with a warning. Checked: old and new binary print identical `status` on a DB copy; WSL CI passed on 3ca6359; GitHub CI green; installed on the laptop, scheduled run exit 0.
- 2026-12-21 Dependency hardening (practices review, plan approved by the user): Rust pinned to 1.100.1; `.cargo/config.toml` `[registry] global-min-publish-age = "3 days"` (respected from Cargo 1.100; checked: a fresh resolve skips smallvec 1.16.7, published 45 h earlier); `deny.toml` + cargo-deny in CI via `scripts/ci.sh` (Linux job; covers the Windows target too); release profile `panic = "abort"`; `scripts/check.ps1` fast check for the Stop hook. GitHub Actions pinned by commit SHA. Full CI passed locally in WSL (ci-wsl.ps1, commit e445fce: fmt, clippy, 158 tests, cargo-deny) before the push.
- 2026-12-20 Released v0.1.0: https://github.com/GredesCerber/agent-meter/releases/tag/v0.1.0 (Windows zip + Linux tar.gz with sha256; the downloaded Windows exe was checked: checksum matches, `--version` 0.1.0, `status --demo` exit 2). The laptop runs 0.1.0 from `~/.agent-meter`.
- 2026-12-20 Release prep v0.1.0: hidden `status --demo` (made-up data), `docs/demo-status.svg` (regenerate: `cargo test regenerate_demo_svg -- --ignored`), CHANGELOG, `release.yml` (tag `v*` -> Windows zip + Linux tar.gz + sha256 on the GitHub release).
- 2026-12-20 Token totals (today / 7 days, model shares) for Claude Code (transcripts, deduped by message id) and Codex (session logs: input - cached + output), sources `claude-tokens` / `codex-tokens`; cache reads stored but not in the headline.
- 2026-12-20 Narrowed to live limits and alerts: Claude Code via `claude -p /usage` (no session persistence, no tools/MCP, haiku, cost guard that disables the source if it ever reaches the model), Codex via the official app-server `account/rateLimits/read` (session logs as fallback) incl. free reset credits, `report` removed.
- 2026-12-20 Step 5: Claude Code limits from `~/.agent-meter/claude-limits.jsonl`, written by the user's statusline tap (made by the agent-config session, agent-config commit 74a7e7b); shared JSONL cursor code in `src/jsonl.rs`; the file format is documented in the README as a public contract.
- 2026-12-20 Step 4b: Antigravity quota from the official `agy usage --json` (snapshots, status line, alerts at 80%/100%). Antigravity CLI 1.6.1 installed by its official script (reviewed before running) to `%LOCALAPPDATA%\agy\bin`; it shares the desktop app's Google sign-in. One `agy usage` call takes 7-60 s.
- 2026-12-20 Step 4a: Codex limits (incremental session-log reading) and Antigravity daily activity (read-only local index), per-source state and alerts, `collect --source` (PR #4). Installed; the hourly task collects all three sources.
- 2026-12-20 Step 3: `collect --notify` with Windows toasts (once per level per cycle + daily reminder), per-repo error tolerance, `schedule install|remove|status`. Installed on the user's laptop: exe via `cargo install --path . --root ~/.agent-meter`, hourly task `agent-meter`; first scheduled run succeeded and sent the warning alert.
- 2026-12-19 Step 2: GitHub estimator, SQLite, forecast, `status` (PR #2). Live check: the estimate matched the GitHub billing page within a few percent.
- 2026-12-19 Step 1: scaffold, CI, bilingual README (PR #1).

## Known limits of the GitHub estimator (fix later)
- Runs are listed by `created >= cycle start`: re-runs in this cycle of runs created earlier are missed; runs still in progress at cycle end are never refetched.
- Filtered run listings are capped at 1000 results by GitHub: there is a warning, but the older runs are not fetched (splitting the cycle into date ranges would do it).
- Not verified on a real "re-run failed jobs" run that `filter=all` cannot double-count copied jobs.
- Larger runners are priced as standard; archived repos are still scanned; ~2 s per API call (a full collect takes minutes) - investigate before scheduling.
- A refused job is recognised by its missing runner; an outage looks the same. `BLOCKED` therefore needs refusals in two runs without a normal start in between, or 80% of the budget used; a longer outage can still raise a false alarm.
- Runs that 0.2.0 already missed at the 1000 cap in the current cycle are not reported; the warning covers gaps from the upgrade on.
- Not proven: jobs that are free on private repositories (Dependabot, Pages) may still start during a block and would then end `BLOCKED` too early.
- Rechecks of old runs stop after 5 failures in a row; five runs that always fail would hold up older ones until the end of the cycle.
- Whether a Free account is blocked or charged at 100% depends on the account's spending limit; not checked.

## Known limits of the Codex / Antigravity collectors (fix later)
- A scheduled run killed by its time limit leaves no stored problem; only the age of the data shows it.
- An "unavailable" Antigravity DB (e.g. locked) hides previously collected activity in `status`.

## Open questions
- GUI toolkit question from the practices review (Tauri vs Slint/egui): agent-meter has no GUI and does not use the Tauri framework; `tauri-winrt-notification` is only a toast library. Nothing to switch unless a tray UI is wanted.

## Decisions
- 2026-12-19 - Public repository GredesCerber/agent-meter, README in English and Russian - portfolio project (user's decision).
- 2026-12-19 - Local-first, no public hosting of usage data - private repository names and usage must not leak.
- 2026-12-19 - Alerts: a Windows toast is enough (user).
- 2026-12-19 (superseded 2026-12-20) - Antigravity quota % via its local language server, approved by the user: the session token is read from the running process on each `collect`, held in memory only (a redacting wrapper type, never logged, printed or stored), sent only to 127.0.0.1 and only to a port owned by that same process; off by default, enabled in config. Antigravity writes no quota to disk, so there is no token-free way.
- 2026-12-19 - GitHub's Free plan now counts included Actions compute in money ($12 per cycle; Linux $0.006, Windows $0.010, macOS $0.062 per minute, each job rounded up to a whole minute; docs.github.com). agent-meter computes dollars and shows Linux-equivalent minutes ($12 = 2000 min); the old x2/x10 multipliers are gone.
- 2026-12-19 - The forecast shows its pace (last 7 days and month to date) and runs from the day of the last collect; data older than 24 h is flagged STALE.
- 2026-12-19 - Exit codes: 0 ok, 1 error or no data, 2 warning (>= 80% used or projected >= 100%), 3 budget used up.
- 2026-12-20 - Data lives in `~/.agent-meter/` (DB, installed exe), like `~/.codex` and `~/.claude`; `%LOCALAPPDATA%` is avoided because the Claude desktop app sees a private copy of folders it creates there.
- 2026-12-20 - The scheduled task runs `conhost.exe --headless` (no window flashing), only while the user is logged on (toasts need the session), runs on battery, catches up after sleep, 15-minute time limit. The user approved registering it.
- 2026-12-20 - Research: Antigravity also has an official `agy usage --json` (Antigravity CLI v1.5.22+, docs: antigravity.google/docs/cli/commands/usage) that prints per-model-group quota and reset times; third-party tools moved to it from the local-server/CSRF-token route. Preferred over reading the token if the user agrees.
- 2026-12-20 - Antigravity quota comes only from `agy usage --json`; agent-meter never reads Antigravity tokens (user's choice). Output: `command.data.groups[].buckets[]` with `id`, `window`, `remaining_fraction`, `reset_time`.
- 2026-12-20 - Claude limits come from a statusline tap (the only place Claude Code exposes them); the edit lives in agent-config and was approved by the user there.
- 2026-12-20 - Scope narrowed (user): agent-meter = live limits + early alerts, zero tokens spent. Weekly token/minute history stays in the Sunday cleanup report (agent-config session's advice). Supersedes the HTML report in the Plan and the statusline-tap decision.
- 2026-12-20 - Claude limits from `claude -p /usage --output-format json` (checked: total_cost_usd 0, num_turns 0); Codex from `codex app-server` with a hard allowlist of three JSON-RPC methods (initialize, initialized, account/rateLimits/read).
- 2026-12-21 - Supply chain: new crate versions must be at least 3 days old (Cargo `global-min-publish-age`); `Cargo.lock` committed and every cargo command in CI uses `--locked`; cargo-deny gates licenses (permissive list; MPL-2.0 allowed only for `option-ext`, file-level copyleft, unmodified), sources (crates.io only) and RustSec advisories. No cargo-audit, cargo-vet, Miri, SBOM or PGO.
- 2026-12-21 - `scripts/ci.sh` is the full CI (GitHub Linux job and local WSL via the agent setup's ci-wsl.ps1); `scripts/check.ps1` is the fast check run by the Stop hook - changing it needs the user's "да".
- 2026-12-22 - chrono replaced by jiff 1.1 (user's request). All stored and displayed time formats live in `src/time.rs`, pinned by characterization tests written on chrono first; instant arithmetic uses SignedDuration (Span with day units on timestamps would panic under panic = "abort"). Unknown system zone -> warning + UTC.
- 2026-12-22 - Until 2026-12-25 the agent may merge this wave's PRs into main without a separate "да" once checks are green (user, via the dispatcher chat); releases and anything that deploys still need the user's "да".
- 2026-12-19 - Static HTML report instead of a web server in v1 - same screenshots, far less code (advisor review).

- 2026-12-23 - A job without a runner and without steps never started and costs 0. Older rows carry no runner data, so nothing is guessed: finished runs of the current cycle with billed, unsuccessful jobs are fetched once more (100 per collect), older cycles stay as they are.
- 2026-12-23 - `jobs.started` is a nullable column and the schema version stays 1, so v0.2.0 can still open an upgraded database.
- 2026-12-23 - Limit snapshots are kept for 40 days plus the newest per window; a cursor is dropped only when its file is gone and older than 40 days, so nothing can be counted twice.
- 2026-12-23 - Alert cycles are compared by the exact reset time with a tolerance of one hour, or by the UTC day as before.
- 2026-12-23 - While GitHub refuses to start jobs, `status` exits with 3 and `collect --notify` shows a separate toast (user).

## Next steps
None (closed). If the project is reopened: decide on releasing 0.2.1 first, then the known limits above.

## Waiting for the user's "да"
- Any release or tag, 0.2.1 included.
- Changing GitHub token scopes, the scheduled task, or the agent setup (agent-config).

## Agreements with the user
- The agent squash-merges its own PRs once CI is green (2026-12-19); until 2026-12-25 this also covers the current wave without a separate "да".
- Before a push: full CI in WSL (`ci-wsl.ps1`); before a PR: fresh-context review; advisor at the checkpoints in the global rules.
- No tokens may be spent by the tool itself; never run `claude -p /usage` from Git Bash.

## Gotchas
- Local CI in WSL: system packages and rustup come from the agent setup's `wsl-setup.ps1` (no sudo password needed); `ci-wsl.ps1` sources `~/.cargo/env`. Project-specific extra: `cargo install --locked cargo-deny` (done 2026-12-21). `scripts/ci.sh` must not call sudo.
- Build from PowerShell, not Git Bash: Git Bash's coreutils `link` shadows the MSVC `link.exe`.
- `gh api` in Git Bash: omit the leading slash in the endpoint, or Git Bash rewrites it into a Windows path.
