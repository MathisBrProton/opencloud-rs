# Builds the Windows release package from target\release (after cargo build --release):
# dist\opencloud-rs-windows-x64.zip and dist\SHA256SUMS.txt, the two files attached to each
# GitHub release and used by the automatic updates.
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts/package-release.ps1
$ErrorActionPreference = "Stop"
$repo = Split-Path -Parent $PSScriptRoot
$release = Join-Path $repo "target\release"
$dist = Join-Path $repo "dist"
$stage = Join-Path $dist "package"
Remove-Item $dist -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force -Path $stage | Out-Null

$files = @(
    (Join-Path $release "opencloud-rs-app.exe"),
    (Join-Path $release "opencloud-rs-ui.exe"),
    (Join-Path $release "opencloud-rs.exe"),
    (Join-Path $release "opencloud_rs_thumb.dll"),
    (Join-Path $repo "scripts\install-windows.ps1"),
    (Join-Path $repo "scripts\uninstall-windows.ps1"),
    (Join-Path $repo "assets\opencloud-rs-256.png")
)
foreach ($f in $files) {
    if (-not (Test-Path $f)) { throw "Fichier manquant : $f" }
    Copy-Item $f $stage
}
$zip = Join-Path $dist "opencloud-rs-windows-x64.zip"
Compress-Archive -Path (Join-Path $stage "*") -DestinationPath $zip
$hash = (Get-FileHash -Algorithm SHA256 $zip).Hash.ToLower()
Set-Content -Path (Join-Path $dist "SHA256SUMS.txt") -Value "$hash  opencloud-rs-windows-x64.zip" -Encoding ascii -NoNewline
Remove-Item $stage -Recurse -Force
Write-Host "Paquet : $zip"
Write-Host "SHA-256 : $hash"
