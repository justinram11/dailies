# Local CI (P1-T7): the same checks the GitHub workflow would run, on this machine.
#   scripts/ci.ps1                 # everything
#   scripts/ci.ps1 -SkipFrontend   # Rust only
#   scripts/ci.ps1 -SkipRust       # frontend only
# Optional env for extra coverage: DAILIES_FIXTURES (card copy), DAILIES_LLAMA_TEST_MODEL (small GGUF).
param([switch]$SkipRust, [switch]$SkipFrontend)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

# winget installs update PATH in the registry; pick that up in case this shell is older.
$env:Path = [Environment]::GetEnvironmentVariable('Path', 'Machine') + ';' + [Environment]::GetEnvironmentVariable('Path', 'User') + ';' + $env:Path

$results = [System.Collections.Generic.List[object]]::new()
function Step([string]$name, [scriptblock]$cmd) {
    Write-Host "`n==> $name" -ForegroundColor Cyan
    $t = [Diagnostics.Stopwatch]::StartNew()
    & $cmd
    $ok = ($LASTEXITCODE -eq 0)
    $results.Add([pscustomobject]@{ Step = $name; Result = $(if ($ok) { 'pass' } else { 'FAIL' }); Seconds = [math]::Round($t.Elapsed.TotalSeconds, 1) })
    if (-not $ok) { Write-Host "FAILED: $name" -ForegroundColor Red }
}

if (-not $SkipFrontend) {
    Step 'pnpm install' { pnpm -C app install --frozen-lockfile }
    Step 'typecheck' { pnpm -C app typecheck }
    Step 'eslint' { pnpm -C app lint }
    Step 'prettier --check' { pnpm -C app format:check }
    Step 'app tests' { pnpm -C app test }
    # Both bundles; the phone one (app/dist-mobile) is embedded by dailies-service (P12-T4).
    Step 'vite build' { pnpm -C app build }
}
if (-not $SkipRust) {
    Step 'cargo fmt --check' { cargo fmt --all -- --check }
    Step 'cargo clippy -D warnings' { cargo clippy --workspace --all-targets --locked -- -D warnings }
    Step 'cargo test' { cargo test --workspace --locked }
}

Write-Host ''
$results | Format-Table -AutoSize | Out-String | Write-Host
if ($results | Where-Object Result -eq 'FAIL') { exit 1 }
Write-Host 'CI passed.' -ForegroundColor Green
exit 0
