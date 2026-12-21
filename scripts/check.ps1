# Fast check for agent-meter (format, lint, unit tests); exits 0 on pass, well under 2 minutes.
# A Claude Code Stop hook runs it after code changes. Changing this script needs the user's "да".
# The full CI (adds cargo-deny) is scripts/ci.sh.
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path $PSScriptRoot -Parent)

$steps = @(
    @('fmt', 'cargo', @('fmt', '--all', '--check')),
    @('clippy', 'cargo', @('clippy', '--all-targets', '--locked', '--quiet', '--', '-D', 'warnings')),
    @('test', 'cargo', @('test', '--all-targets', '--locked', '--quiet'))
)
foreach ($s in $steps) {
    Write-Host "== $($s[0])"
    & $s[1] @($s[2])
    if ($LASTEXITCODE -ne 0) {
        Write-Host "check.ps1: $($s[0]) failed (exit $LASTEXITCODE)"
        exit 1
    }
}
Write-Host 'check.ps1: all checks passed'
exit 0
