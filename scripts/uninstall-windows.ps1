# Désinstalle OpenCloud RS (lancé depuis Paramètres > Applications, ou à la main).
# Copié dans le dossier d'installation par install-windows.ps1.
#
#   uninstall.ps1            demande avant de retirer le dossier cloud de l'Explorateur
#   uninstall.ps1 -Quiet     sans question (le dossier cloud reste enregistré)
#   uninstall.ps1 -DryRun    affiche ce qui serait fait, sans rien changer
#
# Ne supprime jamais les fichiers synchronisés ni les réglages (compte, journal, logs).
param(
    [switch]$Quiet,
    [switch]$DryRun
)

$ErrorActionPreference = "Continue"
$installDir = $PSScriptRoot
$cli = Join-Path $installDir "opencloud-rs.exe"
$shortcut = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\OpenCloud RS.lnk"
$uninstallKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\OpenCloudRS"

function Step($label, [scriptblock]$action) {
    if ($DryRun) { Write-Host "[simulation] $label"; return }
    Write-Host $label
    & $action
}

# 1. Arrêter l'app (proprement par l'IPC, puis de force).
Step "Arrêt d'OpenCloud RS" {
    if (Test-Path $cli) { & $cli quit 2>$null | Out-Null }
    $procs = Get-Process -Name "opencloud-rs-app", "opencloud-rs-ui", "opencloud-rs" -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -and $_.Path.StartsWith($installDir, [StringComparison]::OrdinalIgnoreCase) -and $_.Id -ne $PID }
    $procs | ForEach-Object { $_.WaitForExit(10000) | Out-Null }
    $procs | Where-Object { -not $_.HasExited } | ForEach-Object { Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue }
}

# 2. Intégrations Windows.
if (Test-Path $cli) {
    Step "Retrait du démarrage automatique" { & $cli autostart disable | Out-Null }
    Step "Retrait du menu contextuel de l'Explorateur" { & $cli context-menu uninstall | Out-Null }
    Step "Retrait des miniatures des fichiers en ligne" { & $cli thumbnails uninstall | Out-Null }

    $removeRoots = $false
    if (-not $Quiet -and -not $DryRun) {
        $answer = Read-Host ("Retirer aussi le dossier cloud de l'Explorateur ? Les fichiers " +
            "« en ligne seulement » ne seront plus ouvrables, ceux déjà sur l'appareil restent. (o/N)")
        $removeRoots = $answer -match '^(o|oui|y|yes)$'
    }
    if ($removeRoots) {
        Step "Retrait du dossier cloud de l'Explorateur" { & $cli vfs unregister-all }
    } else {
        Write-Host "Dossier cloud laissé enregistré (une réinstallation le retrouve tel quel)."
    }
}

# 3. Raccourci, entrée « Applications installées », PATH.
Step "Retrait du raccourci du menu Démarrer" { Remove-Item $shortcut -Force -ErrorAction SilentlyContinue }
Step "Retrait de l'identité des notifications et du lien opencloud-rs:" {
    Remove-Item "HKCU:\Software\Classes\AppUserModelId\OpenCloudRS" -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item "HKCU:\Software\Classes\opencloud-rs" -Recurse -Force -ErrorAction SilentlyContinue
}
Step "Retrait de l'entrée « Applications installées »" { Remove-Item $uninstallKey -Recurse -Force -ErrorAction SilentlyContinue }
Step "Retrait du dossier d'installation du PATH" {
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if ($userPath) {
        $kept = @($userPath -split ";" | Where-Object { $_ -and $_.TrimEnd("\") -ne $installDir.TrimEnd("\") })
        [Environment]::SetEnvironmentVariable("Path", ($kept -join ";"), "User")
    }
}

# 4. Fichiers du programme. La DLL des miniatures peut rester chargée par l'Explorateur :
#    ce qui ne peut pas être supprimé maintenant l'est à la prochaine ouverture de session.
Step "Suppression de $installDir" {
    Set-Location $env:TEMP
    Remove-Item $installDir -Recurse -Force -ErrorAction SilentlyContinue
    if (Test-Path $installDir) {
        New-ItemProperty -Path "HKCU:\Software\Microsoft\Windows\CurrentVersion\RunOnce" `
            -Name "OpenCloudRSCleanup" -Value "cmd.exe /c rmdir /s /q `"$installDir`"" -Force | Out-Null
        Write-Host "Quelques fichiers encore utilisés par l'Explorateur seront supprimés à la prochaine ouverture de session."
    }
}

Write-Host ""
Write-Host "OpenCloud RS est désinstallé. Conservés :"
Write-Host "  - les fichiers synchronisés ;"
Write-Host "  - les réglages : $env:APPDATA\opencloud-rs ;"
Write-Host "  - le journal et les logs : $env:LOCALAPPDATA\opencloud-rs."
if (-not $Quiet -and -not $DryRun) { Read-Host "Entrée pour fermer" | Out-Null }
