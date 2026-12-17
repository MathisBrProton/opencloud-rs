# Builds the Windows release package from target\release (after cargo build --release):
# dist\OpenCloudRS-Setup.exe (the one file people download: it carries everything below),
# dist\opencloud-rs-windows-x64.zip (used by the automatic updates) and dist\SHA256SUMS.txt.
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

# The installer, with the same files inside.
$env:OC_SETUP_PAYLOAD = $stage
try {
    cargo +1.99.1-x86_64-pc-windows-gnu build --release -p oc-setup
    if ($LASTEXITCODE -ne 0) { throw "Compilation de l'installateur impossible" }
} finally {
    Remove-Item Env:\OC_SETUP_PAYLOAD
}
$setup = Join-Path $dist "OpenCloudRS-Setup.exe"
Copy-Item (Join-Path $release "opencloud-rs-setup.exe") $setup

$sums = foreach ($f in @($setup, $zip)) {
    "$((Get-FileHash -Algorithm SHA256 $f).Hash.ToLower())  $(Split-Path -Leaf $f)"
}
Set-Content -Path (Join-Path $dist "SHA256SUMS.txt") -Value ($sums -join "`n") -Encoding ascii -NoNewline
Remove-Item $stage -Recurse -Force
Write-Host "Installateur : $setup"
Write-Host "Paquet : $zip"
$sums | ForEach-Object { Write-Host $_ }
