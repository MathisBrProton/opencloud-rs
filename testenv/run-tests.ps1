# Runs the whole test suite: lint, unit and integration tests (mock server), then the
# end-to-end suites against a throw-away OpenCloud server (Docker in WSL, data in RAM):
# business scenarios, fault injection and Windows virtual files.
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File testenv/run-tests.ps1
#   ... -Filter office      only the end-to-end tests whose name contains "office"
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
    # Business scenarios, fault injection (own binary: short timeouts), Windows virtual files.
    $suites = @(
        @{ Name = "scenarios metier"; Crate = "oc-core"; Test = "e2e_opencloud"; Threads = 4 },
        @{ Name = "pannes (reseau, serveur, arret brutal)"; Crate = "oc-core"; Test = "e2e_faults"; Threads = 3 },
        @{ Name = "fichiers virtuels (VFS Windows)"; Crate = "oc-vfs-win"; Test = "e2e_vfs"; Threads = 2 }
    )
    foreach ($s in $suites) {
        $testArgs = @("test", "-p", $s.Crate, "--test", $s.Test)
        if ($Filter) { $testArgs += $Filter }
        $testArgs += @("--", "--ignored", "--test-threads=$($s.Threads)")
        Step "bout en bout : $($s.Name)" { cargo $Toolchain @testArgs }
    }
    if (-not $KeepServer) { & "$PSScriptRoot\opencloud-test.ps1" stop | Out-Null }
}

if ($failed.Count -gt 0) {
    Write-Host "`nEchecs : $($failed -join ', ')" -ForegroundColor Red
    exit 1
}
Write-Host "`nTout est vert." -ForegroundColor Green
