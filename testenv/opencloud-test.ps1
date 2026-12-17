<#
  Windows wrapper for the throwaway OpenCloud test server (runs in Docker inside WSL).

    .\testenv\opencloud-test.ps1 start     # start (or reuse), wait until ready
    .\testenv\opencloud-test.ps1 stop      # remove the container and stop the keep-alive
    .\testenv\opencloud-test.ps1 restart   # fresh, empty server
    .\testenv\opencloud-test.ps1 status

  WSL stops a distribution as soon as no wsl.exe session is open, which kills Docker and the
  container. A hidden "sleep" session keeps it alive while the server is in use.
#>
param(
    [ValidateSet('start', 'stop', 'restart', 'status')]
    [string]$Action = 'start',
    [string]$Distro = $(if ($env:OC_TEST_WSL_DISTRO) { $env:OC_TEST_WSL_DISTRO } else { 'Ubuntu' })
)
$ErrorActionPreference = 'Stop'

$repo = Split-Path -Parent $PSScriptRoot
$wslRepo = (wsl.exe -d $Distro -- wslpath -a ($repo -replace '\\', '/')).Trim()
$pidFile = Join-Path $env:TEMP "opencloud-rs-test-keepalive-$Distro.pid"

function Get-KeepAlive {
    if (Test-Path $pidFile) {
        $id = [int](Get-Content $pidFile -Raw)
        return Get-Process -Id $id -ErrorAction SilentlyContinue | Where-Object { $_.ProcessName -eq 'wsl' }
    }
    return $null
}

function Start-KeepAlive {
    if (-not (Get-KeepAlive)) {
        $p = Start-Process -FilePath wsl.exe -ArgumentList @('-d', $Distro, '--', 'sleep', 'infinity') `
            -WindowStyle Hidden -PassThru
        Set-Content -Path $pidFile -Value $p.Id
    }
}

function Stop-KeepAlive {
    $p = Get-KeepAlive
    if ($p) { Stop-Process -Id $p.Id -Force }
    Remove-Item $pidFile -ErrorAction SilentlyContinue
}

if ($Action -in @('start', 'restart')) { Start-KeepAlive }

wsl.exe -d $Distro --cd $wslRepo -- bash testenv/opencloud-test.sh $Action
$code = $LASTEXITCODE

if ($Action -eq 'stop' -or ($code -ne 0 -and $Action -ne 'status')) { Stop-KeepAlive }
exit $code
