//! Automatic updates: a check 2 minutes after start then every 12 hours (or when asked); a
//! newer release is downloaded, checked (SHA-256), then installed while nothing is being
//! transferred, by the installer of the new package, which restarts the app.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use oc_core::engine::EngineState;
use oc_protocol::update::{self, ReleaseInfo};

use crate::runtime::DaemonRuntime;

const FIRST_CHECK: Duration = Duration::from_secs(120);
const CHECK_EVERY: Duration = Duration::from_secs(12 * 3600);
/// Longest wait for a quiet moment before installing anyway at the next check.
const IDLE_WAIT: Duration = Duration::from_secs(3600);

pub fn spawn_updater(rt: Arc<DaemonRuntime>) {
    tokio::spawn(async move {
        let mut wait = FIRST_CHECK;
        loop {
            tokio::select! {
                _ = rt.app_cancel.cancelled() => return,
                _ = tokio::time::sleep(wait) => {}
                _ = rt.update_now.notified() => {}
            }
            wait = CHECK_EVERY;
            if let Err(e) = check_and_install(&rt).await {
                tracing::warn!("update: {e:#}");
                let mut s = rt.update_status.lock().unwrap();
                s.last_error = Some(format!("{e:#}"));
                s.installing = false;
            }
        }
    });
}

async fn check_and_install(rt: &Arc<DaemonRuntime>) -> Result<()> {
    let cfg = rt.config.read().await.update.clone();
    let token = update::load_token();
    let found = update::check_latest(update::GITHUB_API, &cfg.repo, token.as_deref(), env!("CARGO_PKG_VERSION"))
        .await
        .map_err(|e| match e {
            oc_protocol::ProtocolError::Unauthorized => anyhow::anyhow!("jeton GitHub refusé"),
            e => e.into(),
        })?;
    {
        let mut s = rt.update_status.lock().unwrap();
        s.last_check_unix = chrono::Utc::now().timestamp();
        s.last_error = None;
        s.available = found.as_ref().map(|r| r.version.clone());
    }
    let Some(release) = found else {
        if token.is_none() {
            tracing::info!("update: no release visible (a GitHub token is needed if the repository is private)");
        }
        return Ok(());
    };
    tracing::info!("update: version {} available", release.version);
    if !cfg.enabled {
        return Ok(());
    }
    wait_until_quiet(rt).await;
    install(rt, &release, token.as_deref()).await
}

/// Waits (at most `IDLE_WAIT`) until no pass runs and nothing is transferred.
async fn wait_until_quiet(rt: &DaemonRuntime) {
    let mut rx = rt.status_rx.clone();
    let quiet = |s: &oc_core::engine::EngineSnapshot| {
        matches!(s.state, EngineState::Idle | EngineState::Paused) && s.active_transfers == 0
    };
    let _ = tokio::time::timeout(IDLE_WAIT, async {
        while !quiet(&rx.borrow_and_update().clone()) {
            if rx.changed().await.is_err() {
                return;
            }
        }
    })
    .await;
}

async fn install(rt: &DaemonRuntime, release: &ReleaseInfo, token: Option<&str>) -> Result<()> {
    rt.update_status.lock().unwrap().installing = true;
    let dir = oc_core::config::AppConfig::default_db_path()
        .parent()
        .map(|d| d.join("updates").join(&release.version))
        .context("dossier de données inconnu")?;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    let package = update::download_verified(release, token, &dir).await?;
    let unpacked = dir.join("package");
    expand(&package, &unpacked).await?;
    let installer = unpacked.join("install-windows.ps1");
    if !installer.exists() || !unpacked.join("opencloud-rs-app.exe").exists() {
        anyhow::bail!("paquet incomplet : {}", unpacked.display());
    }
    tracing::info!("update: installing version {}", release.version);
    crate::runtime::show_notification(&oc_core::alerts::Notification {
        title: format!("Mise à jour vers la version {}", release.version),
        body: "OpenCloud RS redémarre dans un instant.".into(),
        target: oc_core::alerts::Target::Activity,
    });
    // The installer stops this app, replaces the files and starts the new version.
    let mut cmd = std::process::Command::new(powershell());
    cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden", "-File"])
        .arg(&installer)
        .arg("-SourceDir")
        .arg(&unpacked)
        .args(["-Update", "-Launch"]);
    detach(&mut cmd);
    cmd.spawn().context("lancement de l'installation")?;
    Ok(())
}

fn powershell() -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(|r| PathBuf::from(r).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .unwrap_or_else(|| PathBuf::from("powershell.exe"))
}

fn detach(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

async fn expand(zip: &Path, dest: &Path) -> Result<()> {
    let mut cmd = std::process::Command::new(powershell());
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", "Expand-Archive -LiteralPath $env:OC_ZIP -DestinationPath $env:OC_DEST -Force"])
        .env("OC_ZIP", zip)
        .env("OC_DEST", dest);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = tokio::task::spawn_blocking(move || cmd.output()).await?.context("décompression du paquet")?;
    if !out.status.success() {
        anyhow::bail!("décompression du paquet : {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(())
}
