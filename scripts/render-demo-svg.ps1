# Regenerates docs/demo-status.svg from the built-in demo data (`status --demo`).
# Run from anywhere; needs the Rust toolchain.
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    cargo test regenerate_demo_svg -- --ignored
} finally {
    Pop-Location
}
