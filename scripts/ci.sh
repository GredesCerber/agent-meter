#!/usr/bin/env bash
# Full CI for agent-meter: the same script runs in GitHub Actions (.github/workflows/ci.yml)
# and locally in WSL (agent-config/scripts/ci-wsl.ps1). Needs the toolchain from
# rust-toolchain.toml (rustup installs it) and cargo-deny on PATH.
set -euo pipefail
cd "$(dirname "$0")/.."
# rustup installed without editing the shell profile (e.g. in WSL) keeps its tools here
if [ -d "$HOME/.cargo/bin" ]; then export PATH="$HOME/.cargo/bin:$PATH"; fi

echo "== toolchain"
rustup show active-toolchain || rustup toolchain install
cargo --version

echo "== fmt"
cargo fmt --all --check

echo "== clippy"
cargo clippy --all-targets --locked -- -D warnings

echo "== test"
cargo test --all-targets --locked

echo "== cargo-deny (licenses, sources, RustSec advisories)"
cargo deny --locked check

echo "== ci.sh: all checks passed"
