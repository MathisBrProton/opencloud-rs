param(
    [switch]$AddToPath,
    [switch]$Launch
)

$ErrorActionPreference = "Stop"

$repoRoot = Split-Path -Parent $PSScriptRoot
$releaseDir = Join-Path $repoRoot "target\release"
$installDir = Join-Path $env:LOCALAPPDATA "Programs\OpenCloudRS"

$binaries = @("opencloud-rs-app.exe", "opencloud-rs-ui.exe", "opencloud-rs.exe")
foreach ($b in $binaries) {
    $src = Join-Path $releaseDir $b
    if (-not (Test-Path $src)) {
        throw "Binaire manquant : $src. Lance d'abord 'cargo +1.99.1-x86_64-pc-windows-gnu build --release'."
    }
}

New-Item -ItemType Directory -Force -Path $installDir | Out-Null
foreach ($b in $binaries) {
    Copy-Item -Force -Path (Join-Path $releaseDir $b) -Destination (Join-Path $installDir $b)
}

$startMenuDir = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs"
$shortcutPath = Join-Path $startMenuDir "OpenCloud RS.lnk"
$wsh = New-Object -ComObject WScript.Shell
$shortcut = $wsh.CreateShortcut($shortcutPath)
$shortcut.TargetPath = Join-Path $installDir "opencloud-rs-app.exe"
$shortcut.WorkingDirectory = $installDir
$shortcut.Description = "OpenCloud RS — Client de synchronisation natif Rust"
$shortcut.Save()

if ($AddToPath) {
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if ($userPath -notlike "*$installDir*") {
        $newPath = if ([string]::IsNullOrWhiteSpace($userPath)) { $installDir } else { "$userPath;$installDir" }
        [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
        Write-Host "Ajouté au PATH utilisateur : $installDir"
    }
}

Write-Host "Installé dans : $installDir"
Write-Host "Raccourci Menu Démarrer : $shortcutPath"
Write-Host "Tu peux maintenant lancer 'OpenCloud RS' depuis le Menu Démarrer."

if ($Launch) {
    Start-Process -FilePath (Join-Path $installDir "opencloud-rs-app.exe")
}
