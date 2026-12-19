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
| Claude Code | 5-hour and 7-day limit usage, with alerts | A JSONL file your statusline appends to (see [Feeding Claude Code limits](#feeding-claude-code-limits)) |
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
agent-meter collect --source codex        # only some sources (github, codex, antigravity, claude; repeatable)
agent-meter status                        # GitHub, Codex, Antigravity and Claude Code sections, forecast and exit code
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

## Feeding Claude Code limits

Claude Code passes the plan limits (5-hour and 7-day usage) only to the statusline command, so agent-meter reads a small file that your statusline appends to: `~/.agent-meter/claude-limits.jsonl` (override the path with the `AGENT_METER_CLAUDE_LIMITS` environment variable). This format is a stable contract, one JSON object per line:

```json
{"ts":"2026-12-20T01:02:03.456Z","five_hour":{"used_percentage":12.5,"resets_at":null},"seven_day":{"used_percentage":40,"resets_at":null}}
```

- `ts` (required): when the numbers were observed, an ISO 8601 UTC timestamp.
- `five_hour`, `seven_day`: either may be missing or `null`. `used_percentage` is a number from 0 up; a window without it is ignored.
- `resets_at`: optional; missing, `null`, unix seconds or an ISO 8601 string are all accepted. When it is unknown, a window counts as current only while it was seen within its own length (5 hours, 7 days).
- Malformed lines are skipped (and counted in the `collect` output), never fatal. Append whole lines; a half-written last line is picked up on the next run.

Write a line when the numbers change and at least every 5 minutes. A minimal Node statusline that does it, wrapped in try/catch so it can never break your prompt:

```js
// statusline.js: Claude Code runs it and passes JSON on stdin (rate_limits holds the plan limits).
const fs = require('fs');
const os = require('os');
const path = require('path');

const FILE = process.env.AGENT_METER_CLAUDE_LIMITS ||
  path.join(os.homedir(), '.agent-meter', 'claude-limits.jsonl');
const EVERY_MS = 5 * 60 * 1000;
let input = '';
process.stdin.on('data', (c) => (input += c));
process.stdin.on('end', () => {
  try {
    const rl = JSON.parse(input).rate_limits || {};
    const pick = (w) => (w ? { used_percentage: w.used_percentage, resets_at: w.resets_at ?? null } : undefined);
    const rec = { five_hour: pick(rl.five_hour), seven_day: pick(rl.seven_day) };
    const key = JSON.stringify(rec);
    const marker = path.join(os.tmpdir(), 'agent-meter-claude-last.json');
    let last = {};
    try { last = JSON.parse(fs.readFileSync(marker, 'utf8')); } catch {}
    if (rec.five_hour || rec.seven_day) {
      if (last.key !== key || Date.now() - last.at > EVERY_MS) {
        fs.mkdirSync(path.dirname(FILE), { recursive: true });
        fs.appendFileSync(FILE, JSON.stringify({ ts: new Date().toISOString(), ...rec }) + '\n');
        fs.writeFileSync(marker, JSON.stringify({ key, at: Date.now() }));
      }
    }
  } catch {} // never break the statusline
  // ...print your normal statusline text here
});
```

`agent-meter collect --source claude` reads the file incrementally; `status` shows `Claude Code: 5h 12% (resets 03:00), 7d 40% (resets 2026-12-24 10:00)`, with "last seen" when the data is older than 6 hours. Without the file it says `Claude Code: no data yet (statusline tap not installed; see README)`, which is not an error. The alert is a warning when a live 7-day window reaches 80% and critical when any live window reaches 100% (the 5-hour window alone never warns).

## Building

```
cargo build --release
```

Requires Rust 1.99 (pinned in `rust-toolchain.toml`).

## License

[MIT](LICENSE)
