# Runs the whole test suite: lint, unit and integration tests (mock server), then the
# end-to-end scenarios against a throw-away OpenCloud server (Docker in WSL, data in RAM).
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File testenv/run-tests.ps1
#   ... -Filter office      only the end-to-end scenarios whose name contains "office"
#   ... -KeepServer         leave the server running afterwards (faster next run)
param(
    [string]$Filter = "",
    [switch]$KeepServer,
    [string]$Toolchain = "+1.99.1-x86_64-pc-windows-gnu"
)

$ErrorActionPreference = "Stop"
$repo = Split-Path -Parent $PSScriptRoot
Set-Location $repo
$failed = @()

function Step($name, [scriptblock]$cmd) {
    Write-Host "`n=== $name ===" -ForegroundColor Cyan
    & $cmd
    if ($LASTEXITCODE -ne 0) { $script:failed += $name; Write-Host "ECHEC : $name" -ForegroundColor Red }
}

Step "clippy" { cargo $Toolchain clippy --workspace --all-targets -- -D warnings }
Step "tests unitaires et d'integration" { cargo $Toolchain test --workspace }

Step "serveur OpenCloud de test" { & "$PSScriptRoot\opencloud-test.ps1" restart }
if ($failed -notcontains "serveur OpenCloud de test") {
    $testArgs = @("test", "-p", "oc-core", "--test", "e2e_opencloud")
    if ($Filter) { $testArgs += $Filter }
    $testArgs += @("--", "--ignored", "--test-threads=4")
    Step "scenarios bout en bout (OpenCloud reel)" { cargo $Toolchain @testArgs }
    if (-not $KeepServer) { & "$PSScriptRoot\opencloud-test.ps1" stop | Out-Null }
}

if ($failed.Count -gt 0) {
    Write-Host "`nEchecs : $($failed -join ', ')" -ForegroundColor Red
    exit 1
}
Write-Host "`nTout est vert." -ForegroundColor Green
