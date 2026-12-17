param(
    [switch]$AddToPath,
    [switch]$Launch,
    [switch]$NoAutostart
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

# Arrêter l'application installée avant de remplacer ses fichiers (exécutables verrouillés),
# d'abord proprement via l'IPC, puis de force si elle ne s'arrête pas.
$installedCli = Join-Path $installDir "opencloud-rs.exe"
$running = Get-Process -Name "opencloud-rs-app", "opencloud-rs-ui", "opencloud-rs" -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -and $_.Path.StartsWith($installDir, [StringComparison]::OrdinalIgnoreCase) }
if ($running) {
    if (Test-Path $installedCli) {
        & $installedCli quit 2>$null | Out-Null
    }
    $running | ForEach-Object { $_.WaitForExit(10000) | Out-Null }
    $running | Where-Object { -not $_.HasExited } | ForEach-Object {
        Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue
        $_.WaitForExit(5000) | Out-Null  # Les fichiers restent verrouillés tant qu'il tourne.
    }
}

# Restes d'installations précédentes (DLL encore chargées par l'Explorateur à l'époque).
Get-ChildItem -Path $installDir -Filter "*.old" -ErrorAction SilentlyContinue |
    Remove-Item -Force -ErrorAction SilentlyContinue

foreach ($b in $binaries) {
    Copy-Item -Force -Path (Join-Path $releaseDir $b) -Destination (Join-Path $installDir $b)
}

$thumbSrc = Join-Path $releaseDir "opencloud_rs_thumb.dll"
$thumbDst = Join-Path $installDir "opencloud-rs-thumb.dll"
if (Test-Path $thumbSrc) {
    if (Test-Path $thumbDst) {
        try {
            Copy-Item -Force -Path $thumbSrc -Destination $thumbDst -ErrorAction Stop
        } catch {
            # DLL chargée par l'Explorateur : on ne peut que la renommer. Nom unique, car une
            # ancienne copie .old peut elle-même être encore chargée.
            $oldName = "opencloud-rs-thumb.{0}.dll.old" -f (Get-Date -Format "yyyyMMddHHmmssfff")
            Rename-Item -Path $thumbDst -NewName $oldName -ErrorAction Stop
            Copy-Item -Force -Path $thumbSrc -Destination $thumbDst
        }
    } else {
        Copy-Item -Force -Path $thumbSrc -Destination $thumbDst
    }
    & (Join-Path $installDir "opencloud-rs.exe") thumbnails install
    if ($LASTEXITCODE -ne 0) {
        throw "Enregistrement du fournisseur de miniatures en échec (code $LASTEXITCODE)."
    }
}

$startMenuDir = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs"
$shortcutPath = Join-Path $startMenuDir "OpenCloud RS.lnk"
$wsh = New-Object -ComObject WScript.Shell
$shortcut = $wsh.CreateShortcut($shortcutPath)
$shortcut.TargetPath = Join-Path $installDir "opencloud-rs-app.exe"
$shortcut.WorkingDirectory = $installDir
$shortcut.Description = "OpenCloud RS — Client de synchronisation natif Rust"
$shortcut.IconLocation = (Join-Path $installDir "opencloud-rs-app.exe") + ",0"
$shortcut.Save()

# Désinstalleur, et entrée dans Paramètres > Applications > Applications installées.
$uninstaller = Join-Path $installDir "uninstall.ps1"
Copy-Item -Force -Path (Join-Path $PSScriptRoot "uninstall-windows.ps1") -Destination $uninstaller
$appExe = Join-Path $installDir "opencloud-rs-app.exe"
$sizeKb = [int]((Get-ChildItem $installDir -File | Measure-Object Length -Sum).Sum / 1KB)
$uninstallKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\OpenCloudRS"
New-Item -Path $uninstallKey -Force | Out-Null
$ps = "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe"
$entries = @{
    DisplayName          = "OpenCloud RS"
    DisplayIcon          = "$appExe,0"
    DisplayVersion       = (Get-Item $appExe).VersionInfo.ProductVersion
    Publisher            = "OpenCloud RS"
    Comments             = "Client de synchronisation natif pour OpenCloud (non officiel)"
    InstallLocation      = $installDir
    InstallDate          = (Get-Date -Format "yyyyMMdd")
    UninstallString      = "`"$ps`" -NoProfile -ExecutionPolicy Bypass -File `"$uninstaller`""
    QuietUninstallString = "`"$ps`" -NoProfile -ExecutionPolicy Bypass -File `"$uninstaller`" -Quiet"
}
foreach ($k in $entries.Keys) { Set-ItemProperty -Path $uninstallKey -Name $k -Value $entries[$k] }
foreach ($k in @("NoModify", "NoRepair")) { Set-ItemProperty -Path $uninstallKey -Name $k -Value 1 -Type DWord }
Set-ItemProperty -Path $uninstallKey -Name "EstimatedSize" -Value $sizeKb -Type DWord

# Démarrage avec Windows, comme tout client de synchronisation (sauf -NoAutostart).
if (-not $NoAutostart) {
    & (Join-Path $installDir "opencloud-rs.exe") autostart enable | Out-Null
}

if ($AddToPath) {
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $entries = @($userPath -split ";" | Where-Object { $_ } | ForEach-Object { $_.TrimEnd("\") })
    if ($entries -notcontains $installDir.TrimEnd("\")) {
        $newPath = if ([string]::IsNullOrWhiteSpace($userPath)) { $installDir } else { "$userPath;$installDir" }
        [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
        Write-Host "Ajouté au PATH utilisateur : $installDir"
    }
}

Write-Host "Installé dans : $installDir"
Write-Host "Raccourci Menu Démarrer : $shortcutPath"
Write-Host "Désinstallation : Paramètres > Applications > Applications installées > OpenCloud RS"
Write-Host "Tu peux maintenant lancer 'OpenCloud RS' depuis le Menu Démarrer."

if ($Launch) {
    Start-Process -FilePath (Join-Path $installDir "opencloud-rs-app.exe")
}
