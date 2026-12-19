# agent-meter

A local-first monitor for what AI coding agents cost: GitHub Actions minutes across all repositories of an account, Claude Code and Codex plan limits. It forecasts when a limit will run out and warns before the bill or the lockout comes. Public portfolio project.

## Run and test
- Not built yet. The planned stack and commands are in `docs/STATUS.md`, section Plan.
- Runtime: Rust stable (pinned in `rust-toolchain.toml` once the crate exists).

## Layout
- `docs/STATUS.md` - current state, plan, decisions.

## Conventions
- Code, commits, issues and PRs in English. Conventional Commits.
- README in two languages: `README.md` (English) and `README.ru.md` (Russian), kept in sync.
- The repository is public: never commit tokens, real usage snapshots, private repository names, local paths or personal data. Test fixtures use made-up data.
- Work on a branch, merge through a PR.

## Approval in this project
- Changing the GitHub token scopes (`gh auth refresh -s user`), registering scheduled tasks on the laptop, and editing the agent setup (`agent-config`, statusline, hooks) need the user's explicit "да". The agent setup belongs to the `agent-config` project.

## More
- Current state and next steps: `docs/STATUS.md`.
- Work folder (logs, test output, drafts): `C:\dev\work\agent-meter\`
