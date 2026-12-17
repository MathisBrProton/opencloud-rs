use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use oc_core::backend::SyncBackend;
use oc_core::config::{AppConfig, SpaceSyncConfig, SyncMode};
use oc_core::db::SyncDb;
use oc_core::engine::{EngineSnapshot, SyncEngine};
use oc_protocol::auth::TokenManager;
use oc_protocol::{build_best_data_client, build_http_client};
use oc_protocol::graph::create_public_link;
use oc_vfs_win::VfsSyncBackend;
use tokio::sync::{watch, RwLock};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Manages the lifecycle of the background `SyncEngine` + VFS sessions, supporting
/// unauthenticated startup and hot-reloading when config or login changes.
pub struct DaemonRuntime {
    pub http: reqwest::Client,
    pub data_http: RwLock<reqwest::Client>,
    pub config: RwLock<AppConfig>,
    pub db: SyncDb,
    pub engine: RwLock<Option<Arc<SyncEngine>>>,
    /// Serializes start/reload/stop: two reloads at once would start two engines.
    lifecycle: tokio::sync::Mutex<()>,
    /// The one token manager of the daemon: shared so that refreshes are serialized (a refresh
    /// token is single-use on rotation).
    tokens: RwLock<Option<TokenManager>>,
    engine_cancel: RwLock<Option<CancellationToken>>,
    engine_task: RwLock<Option<JoinHandle<()>>>,
    #[cfg(windows)]
    vfs_sessions: std::sync::Mutex<Vec<oc_vfs_win::CfapiSession>>,
    pub app_cancel: CancellationToken,
    pub status_tx: watch::Sender<EngineSnapshot>,
    pub status_rx: watch::Receiver<EngineSnapshot>,
}

impl DaemonRuntime {
    /// The shared token manager for `server_url`, loaded from the keyring on first use.
    pub async fn token_manager(&self, server_url: &str) -> Result<TokenManager> {
        let wanted = oc_protocol::normalize_server_url(server_url)?;
        if let Some(t) = self.tokens.read().await.as_ref().filter(|t| t.server_url() == wanted) {
            return Ok(t.clone());
        }
        let mut guard = self.tokens.write().await;
        if let Some(t) = guard.as_ref().filter(|t| t.server_url() == wanted) {
            return Ok(t.clone());
        }
        let t = TokenManager::from_keyring(self.http.clone(), &wanted)?;
        *guard = Some(t.clone());
        Ok(t)
    }

    pub fn new(cfg: AppConfig, db: SyncDb) -> Result<Arc<Self>> {
        let http = build_http_client()?;
        let (status_tx, status_rx) = watch::channel(EngineSnapshot::default());
        Ok(Arc::new(Self {
            http: http.clone(),
            data_http: RwLock::new(http),
            config: RwLock::new(cfg),
            db,
            engine: RwLock::new(None),
            lifecycle: tokio::sync::Mutex::new(()),
            tokens: RwLock::new(None),
            engine_cancel: RwLock::new(None),
            engine_task: RwLock::new(None),
            #[cfg(windows)]
            vfs_sessions: std::sync::Mutex::new(Vec::new()),
            app_cancel: CancellationToken::new(),
            status_tx,
            status_rx,
        }))
    }

    pub async fn start_or_reload_engine(self: &Arc<Self>) -> Result<()> {
        let _lifecycle = self.lifecycle.lock().await;
        self.stop_engine_locked().await;

        let cfg_path = AppConfig::default_config_path();
        let cfg = AppConfig::load_or_default(&cfg_path)?;
        let previous = std::mem::replace(&mut *self.config.write().await, cfg.clone());

        // A space removed from the configuration (or no longer in VFS mode) stops being a
        // cloud folder in Explorer.
        #[cfg(windows)]
        for old in previous.spaces.iter().filter(|o| o.mode == SyncMode::Vfs) {
            let kept = cfg
                .spaces
                .iter()
                .any(|n| n.mode == SyncMode::Vfs && n.local_path == old.local_path);
            if !kept {
                if let Err(err) = oc_vfs_win::unregister_sync_root(&old.local_path, Some(&old.space_id)) {
                    tracing::warn!("unregister {} failed: {err}", old.local_path.display());
                }
            }
        }
        #[cfg(not(windows))]
        let _ = previous;

        let Some(account) = &cfg.account else {
            let _ = self.status_tx.send(EngineSnapshot::default());
            return Ok(());
        };

        *self.tokens.write().await = None; // Account or login may have changed: reload.
        let tokens = match self.token_manager(&account.server_url).await {
            Ok(t) => t,
            Err(err) => {
                tracing::warn!("no valid keyring token for {}: {err}", account.server_url);
                let _ = self.status_tx.send(EngineSnapshot {
                    state: oc_core::engine::EngineState::Error,
                    last_error: Some("Non connecté : reconnectez-vous depuis l'application".into()),
                    ..Default::default()
                });
                return Ok(());
            }
        };

        let (data_http, http3_active) = build_best_data_client(&account.server_url)
            .await
            .unwrap_or_else(|_| (self.http.clone(), false));
        *self.data_http.write().await = data_http.clone();
        tracing::info!(
            "HTTP transport for {} : {}",
            account.server_url,
            if http3_active { "HTTP/3 (QUIC)" } else { "HTTP/2" }
        );

        let mut engine = SyncEngine::new(
            self.http.clone(),
            cfg.clone(),
            self.db.clone(),
            tokens.clone(),
        )
        .with_data_client(data_http.clone(), http3_active);

        let vfs_roots: Vec<(PathBuf, String, String, String)> = cfg
            .spaces
            .iter()
            .filter(|s| s.mode == SyncMode::Vfs && !s.paused)
            .map(|s| {
                (
                    s.local_path.clone(),
                    s.space_id.clone(),
                    s.dav_url.clone(),
                    s.name.clone(),
                )
            })
            .collect();

        for sp in &cfg.spaces {
            if sp.mode == SyncMode::Vfs {
                let backend: Arc<dyn SyncBackend> =
                    Arc::new(VfsSyncBackend::new(&sp.space_id, engine.echo.clone()));
                engine.set_space_backend(&sp.space_id, backend);
            }
        }

        #[cfg(windows)]
        {
            if !vfs_roots.is_empty() && is_official_opencloud_running() {
                let msg = "OpenCloud Desktop est actuellement ouvert — fermez-le pour éviter tout conflit VFS sur le même dossier.".to_string();
                tracing::warn!("{msg}");
                let _ = self.status_tx.send(EngineSnapshot {
                    state: oc_core::engine::EngineState::Error,
                    last_error: Some(msg),
                    ..Default::default()
                });
                return Ok(());
            }
            let mut sessions = Vec::new();
            let mut space_dav_urls = HashMap::new();
            for (_, sid, dav, _) in &vfs_roots {
                space_dav_urls.insert(sid.clone(), dav.clone());
            }
            let handle = tokio::runtime::Handle::current();
            for (root, sid, _, name) in &vfs_roots {
                let _ = oc_vfs_win::register_sync_root(
                    root,
                    sid,
                    &format!("OpenCloud RS - {name}"),
                );
                match oc_vfs_win::CfapiSession::connect(
                    root,
                    sid,
                    handle.clone(),
                    data_http.clone(),
                    tokens.clone(),
                    space_dav_urls.clone(),
                ) {
                    Ok(sess) => sessions.push(sess),
                    Err(err) => tracing::warn!("VFS connect failed for {}: {err}", root.display()),
                }
            }
            *self.vfs_sessions.lock().unwrap() = sessions;
        }
        #[cfg(not(windows))]
        let _ = vfs_roots;

        let engine = Arc::new(engine);
        let mut eng_rx = engine.subscribe_status();
        let status_tx = self.status_tx.clone();
        let cancel = self.app_cancel.child_token();
        let cancel_fwd = cancel.clone();
        let db_trim = self.db.clone();
        tokio::spawn(async move {
            let mut was_idle = false;
            loop {
                tokio::select! {
                    _ = cancel_fwd.cancelled() => break,
                    res = eng_rx.changed() => {
                        if res.is_err() { break; }
                        let snap = eng_rx.borrow().clone();
                        let is_idle = snap.state == oc_core::engine::EngineState::Idle;
                        let _ = status_tx.send(snap);
                        if is_idle && !was_idle {
                            db_trim.shrink_memory();
                            crate::ipc::trim_working_set();
                        }
                        was_idle = is_idle;
                    }
                }
            }
        });

        let eng_run = engine.clone();
        let cancel_run = cancel.clone();
        let task = tokio::spawn(async move {
            if let Err(err) = eng_run.run_forever(cancel_run).await {
                tracing::error!("sync engine exited with error: {err}");
            }
        });

        *self.engine.write().await = Some(engine);
        *self.engine_cancel.write().await = Some(cancel);
        *self.engine_task.write().await = Some(task);
        Ok(())
    }

    pub async fn stop_engine(&self) {
        let _lifecycle = self.lifecycle.lock().await;
        self.stop_engine_locked().await;
    }

    async fn stop_engine_locked(&self) {
        if let Some(c) = self.engine_cancel.write().await.take() {
            c.cancel();
        }
        if let Some(t) = self.engine_task.write().await.take() {
            let _ = t.await;
        }
        *self.engine.write().await = None;
        #[cfg(windows)]
        {
            self.vfs_sessions.lock().unwrap().clear();
        }
    }

    pub async fn create_share_for_path(&self, local_path: &str) -> Result<String> {
        let cfg = self.config.read().await.clone();
        let account = cfg
            .account
            .as_ref()
            .context("aucun compte configuré")?;
        let abs_file = std::fs::canonicalize(local_path)?;
        let (space, rel_path) = cfg
            .spaces
            .iter()
            .find_map(|sp: &SpaceSyncConfig| {
                let abs_root = std::fs::canonicalize(&sp.local_path).ok()?;
                let rel = abs_file.strip_prefix(abs_root).ok()?;
                Some((sp.clone(), rel.to_string_lossy().replace('\\', "/")))
            })
            .context("ce fichier ne se trouve pas dans un Space synchronisé")?;

        let tok = self.token_manager(&account.server_url).await?.access_token().await?;
        let url = create_public_link(
            &self.http,
            &account.server_url,
            &tok,
            &space.space_id,
            &rel_path,
        )
        .await?;
        let _ = oc_core::win_integration::copy_to_clipboard(&url);
        Ok(url)
    }
}

#[cfg(windows)]
fn is_official_opencloud_running() -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("tasklist")
        .args(["/FI", "IMAGENAME eq opencloud.exe", "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).to_ascii_lowercase().contains("opencloud.exe"))
}

/// Spawns `opencloud-rs-ui.exe` located alongside the current executable.
/// Held while this process runs a sync engine: two engines on the same folders and journal
/// (daemon started twice, `sync` command next to the daemon) would race on every file.
pub struct EngineInstanceGuard {
    #[cfg(windows)]
    handle: windows::Win32::Foundation::HANDLE,
}

impl Drop for EngineInstanceGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        // SAFETY: handle returned by `CreateMutexW`, closed once.
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

/// `None` when another process of this user already runs a sync engine.
pub fn acquire_engine_instance() -> Option<EngineInstanceGuard> {
    #[cfg(windows)]
    {
        use windows::core::HSTRING;
        use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
        use windows::Win32::System::Threading::CreateMutexW;
        let name = HSTRING::from("Local\\OpenCloudRS_SyncEngine");
        // SAFETY: valid NUL-terminated name; the handle is owned by the returned guard.
        let handle = unsafe { CreateMutexW(None, false, &name) }.ok()?;
        let guard = EngineInstanceGuard { handle };
        // SAFETY: reads the error of the `CreateMutexW` call just above.
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            return None;
        }
        Some(guard)
    }
    #[cfg(not(windows))]
    {
        Some(EngineInstanceGuard {})
    }
}

pub fn spawn_ui_window() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let ui_name = if cfg!(windows) {
        "opencloud-rs-ui.exe"
    } else {
        "opencloud-rs-ui"
    };
    let ui_path = exe.parent().map(|p| p.join(ui_name)).unwrap_or_else(|| PathBuf::from(ui_name));
    if ui_path.exists() {
        let _ = std::process::Command::new(ui_path).spawn();
    } else {
        tracing::warn!("UI binary not found at {}", ui_path.display());
    }
}
