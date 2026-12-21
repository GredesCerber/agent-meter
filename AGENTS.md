# agent-meter

Live limits and early alerts for AI coding agents: Claude Code, Codex and Google Antigravity plan limits, and a run-out forecast for GitHub Actions minutes across all repositories of an account. It spends no tokens. Weekly usage history is out of scope (the user's Sunday cleanup report covers it). Public portfolio project.

## Run and test
- Build/run: `cargo run -- <collect|status|enable|schedule>`; test: `cargo test`; lint: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`. All must be green before a push (CI runs them on Ubuntu and Windows).
- Runtime: Rust 1.100.1, pinned in `rust-toolchain.toml` (needed for `global-min-publish-age` in `.cargo/config.toml`).
- Fast check: `pwsh -File scripts/check.ps1` (fmt, clippy, tests; the Stop hook runs it; changing it needs the user's "да"). Full CI: `scripts/ci.sh` (adds `cargo deny check`); locally in WSL via the agent setup's `ci-wsl.ps1`. Before any dependency change run `cargo deny check`.
- Installed copy: `cargo install --path . --root ~/.agent-meter --locked --force` (the hourly task runs `~/.agent-meter/bin/agent-meter.exe`; reinstall after merging changes). Data: `~/.agent-meter/agent-meter.db`.
- On this laptop run cargo from PowerShell, not Git Bash (Git Bash's `link` shadows the MSVC linker).

## Layout
- `src/` - the `agent-meter` binary: `github` (REST client, token), `billing` (prices, rounding), `store` (SQLite), `collect`, `forecast`, `status`, `alert` (dedup rules), `notify` (toasts), `schedule` (Task Scheduler), `secret` (redacting token wrapper); sources `claude` (`claude -p /usage`), `codex` + `codex_rpc` (app-server, session logs as fallback), `agy` + `antigravity`; `proc` (exe lookup, no-window spawn, tree kill), `jsonl` (cursors, snapshots on change).
- Never run `claude -p /usage` from Git Bash: MSYS turns `/usage` into a path and the prompt goes to the model (it cost $0.47 once). The binary spawns it without a shell and has a cost guard.
- `tests/fixtures/` - made-up sample data for parser tests.
- `docs/STATUS.md` - current state, plan, decisions.

## Conventions
- Code, commits, issues and PRs in English. Conventional Commits.
- README in two languages: `README.md` (English) and `README.ru.md` (Russian), kept in sync.
- The repository is public: never commit tokens, real usage snapshots, private repository names, local paths or personal data. Test fixtures use made-up data.
- Work on a branch, merge through a PR. The agent squash-merges its own PRs once CI is green (user, 2026-12-19).

## Approval in this project
- Changing the GitHub token scopes (`gh auth refresh -s user`), registering scheduled tasks on the laptop, and editing the agent setup (`agent-config`, statusline, hooks) need the user's explicit "да". The agent setup belongs to the `agent-config` project.

## More
- Current state and next steps: `docs/STATUS.md`.
- Logs, test output and drafts go to a work folder outside the repository, never into it.
