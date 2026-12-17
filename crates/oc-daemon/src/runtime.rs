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
use oc_protocol::graph::{create_public_link_with, LinkOptions};
use oc_protocol::recovery::{self, TrashItem, VersionInfo};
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
    pub update_status: std::sync::Mutex<oc_core::ipc_types::UpdateStatus>,
    /// Wakes the updater for a check now.
    pub update_now: tokio::sync::Notify,
    /// Signed-in user's name, asked once to the server: (server, name).
    user_name: tokio::sync::Mutex<Option<(String, Option<String>)>>,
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

    /// Name of the signed-in user on `server`, asked once per run (the window shows the
    /// server alone if the server does not answer).
    pub async fn user_name(&self, server: Option<String>) -> Option<String> {
        let server = server?;
        let mut cache = self.user_name.lock().await;
        if let Some((s, name)) = cache.as_ref() {
            if *s == server {
                return name.clone();
            }
        }
        let name = async {
            let tm = self.token_manager(&server).await.ok()?;
            let tok = tm.access_token().await.ok()?;
            oc_protocol::graph::my_display_name(&self.http, &server, &tok).await.ok()
        }
        .await
        .filter(|n| !n.trim().is_empty());
        *cache = Some((server, name.clone()));
        name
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
            update_status: Default::default(),
            update_now: tokio::sync::Notify::new(),
            user_name: tokio::sync::Mutex::new(None),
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

        // The Explorer menu follows the synced folders (it only shows inside them).
        // Rewritten once per run, then only when the folders change (each rewrite makes
        // Explorer reload its menus).
        static MENU_ROOTS: std::sync::Mutex<Option<Vec<PathBuf>>> = std::sync::Mutex::new(None);
        let roots: Vec<PathBuf> = cfg.spaces.iter().map(|s| s.local_path.clone()).collect();
        let changed = MENU_ROOTS.lock().unwrap().replace(roots.clone()).as_ref() != Some(&roots);
        if changed && oc_core::win_integration::is_context_menu_installed() {
            if let Some(cli) = std::env::current_exe().ok().map(|p| p.with_file_name("opencloud-rs.exe")).filter(|p| p.exists()) {
                if let Err(e) = oc_core::win_integration::set_context_menu(true, &cli, &roots) {
                    tracing::warn!("Explorer menu not updated: {e}");
                }
            }
        }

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
            let mut alerts = oc_core::alerts::Notifier::default();
            loop {
                tokio::select! {
                    _ = cancel_fwd.cancelled() => break,
                    res = eng_rx.changed() => {
                        if res.is_err() { break; }
                        let snap = eng_rx.borrow().clone();
                        for n in alerts.on_snapshot(&snap, std::time::Instant::now()) {
                            show_notification(&n);
                        }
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

    /// Settles a conflict as the user chose, then lets the engine send the result.
    pub async fn resolve_conflict(&self, id: i64, choice: Option<oc_core::conflict::ConflictChoice>) -> Result<()> {
        let Some(choice) = choice else {
            self.db.resolve_conflict(id)?;
            return Ok(());
        };
        let record = self.db.get_conflict(id)?.context("conflit inconnu")?;
        let cfg = self.config.read().await.clone();
        let root = cfg
            .spaces
            .iter()
            .find(|s| s.space_id == record.space_id)
            .map(|s| s.local_path.clone())
            .context("l'espace de ce conflit n'est plus synchronisé")?;
        oc_core::conflict::resolve_conflict(&self.db, &root, &record, choice, |p| {
            oc_core::win_integration::move_to_recycle_bin(p)
        })?;
        if let Some(eng) = self.engine.read().await.as_ref() {
            eng.trigger_sync();
        }
        Ok(())
    }

    /// The synced space holding `local_path`, the path relative to it, and an access token.
    async fn locate(&self, local_path: &str) -> Result<(SpaceSyncConfig, String, String, String)> {
        let cfg = self.config.read().await.clone();
        let account = cfg.account.as_ref().context("aucun compte configuré")?;
        let abs = std::fs::canonicalize(local_path).with_context(|| format!("introuvable : {local_path}"))?;
        let (space, rel_path) = cfg
            .spaces
            .iter()
            .find_map(|sp: &SpaceSyncConfig| {
                let abs_root = std::fs::canonicalize(&sp.local_path).ok()?;
                let rel = abs.strip_prefix(abs_root).ok()?;
                Some((sp.clone(), rel.to_string_lossy().replace('\\', "/")))
            })
            .context("ce fichier ne se trouve pas dans un dossier synchronisé")?;
        let tok = self.token_manager(&account.server_url).await?.access_token().await?;
        Ok((space, rel_path, tok, account.server_url.clone()))
    }

    async fn file_id(&self, space: &SpaceSyncConfig, rel_path: &str, tok: &str) -> Result<String> {
        let info = oc_protocol::webdav::propfind(&self.http, tok, &space.dav_url, rel_path, 0).await?;
        info.into_iter()
            .next()
            .map(|i| i.remote_id)
            .filter(|id| !id.is_empty())
            .context("identifiant du fichier inconnu sur le serveur")
    }

    pub async fn create_share_for_path(&self, local_path: &str, options: LinkOptions) -> Result<String> {
        let (space, rel_path, tok, server_url) = self.locate(local_path).await?;
        let url = create_public_link_with(&self.http, &server_url, &tok, &space.space_id, &rel_path, &options).await?;
        let _ = oc_core::win_integration::copy_to_clipboard(&url);
        Ok(url)
    }

    pub async fn list_versions(&self, local_path: &str) -> Result<Vec<VersionInfo>> {
        let (space, rel, tok, _) = self.locate(local_path).await?;
        let id = self.file_id(&space, &rel, &tok).await?;
        Ok(recovery::list_versions(&self.http, &tok, &space.dav_url, &id).await?)
    }

    /// Downloads an earlier version next to the temporary files, named after the original
    /// (`rapport (version du 12-03 14h05).docx`), to open it without restoring it.
    pub async fn open_version(&self, local_path: &str, key: &str) -> Result<PathBuf> {
        let (space, rel, tok, _) = self.locate(local_path).await?;
        let id = self.file_id(&space, &rel, &tok).await?;
        let versions = recovery::list_versions(&self.http, &tok, &space.dav_url, &id).await?;
        let v = versions.iter().find(|v| v.key == key).context("version introuvable")?;
        let when = chrono::DateTime::from_timestamp(v.modified_unix, 0)
            .map(|d| d.with_timezone(&chrono::Local).format("%d-%m-%Y %Hh%M").to_string())
            .unwrap_or_default();
        let name = rel.rsplit('/').next().unwrap_or("fichier");
        let file_name = match name.rsplit_once('.') {
            Some((stem, ext)) if !stem.is_empty() => format!("{stem} (version du {when}).{ext}"),
            _ => format!("{name} (version du {when})"),
        };
        let dir = std::env::temp_dir().join("opencloud-rs-versions");
        tokio::fs::create_dir_all(&dir).await?;
        let path = dir.join(file_name);
        let mut f = tokio::fs::File::create(&path).await?;
        recovery::download_version(&self.http, &tok, &space.dav_url, &id, key, &mut f).await?;
        Ok(path)
    }

    pub async fn restore_version(&self, local_path: &str, key: &str) -> Result<()> {
        let (space, rel, tok, _) = self.locate(local_path).await?;
        let id = self.file_id(&space, &rel, &tok).await?;
        recovery::restore_version(&self.http, &tok, &space.dav_url, &id, key, &rel).await?;
        if let Some(eng) = self.engine.read().await.as_ref() {
            eng.trigger_sync();
        }
        Ok(())
    }

    pub async fn list_trash(&self, local_path: &str) -> Result<Vec<TrashItem>> {
        let (space, _, tok, _) = self.locate(local_path).await?;
        Ok(recovery::list_trash(&self.http, &tok, &space.dav_url, &space.space_id).await?)
    }

    /// Restores a deleted item at its place, or next to it (`nom (restauré).ext`) if the place
    /// is taken; its folders are recreated if they are gone. Returns the local path.
    pub async fn restore_trash(&self, local_path: &str, key: &str, original_location: &str) -> Result<PathBuf> {
        let (space, _, tok, _) = self.locate(local_path).await?;
        if !oc_protocol::is_safe_rel_path(original_location) {
            anyhow::bail!("emplacement refusé : {original_location}");
        }
        let alt = |n: u32| -> String {
            let (dir, name) = match original_location.rsplit_once('/') {
                Some((d, f)) => (format!("{d}/"), f),
                None => (String::new(), original_location),
            };
            let suffix = if n == 1 { "restauré".to_string() } else { format!("restauré {n}") };
            match name.rsplit_once('.') {
                Some((stem, ext)) if !stem.is_empty() => format!("{dir}{stem} ({suffix}).{ext}"),
                _ => format!("{dir}{name} ({suffix})"),
            }
        };
        let mut target = original_location.to_string();
        for attempt in 0..6u32 {
            match recovery::restore_trash_item(&self.http, &tok, &space.dav_url, &space.space_id, key, &target).await {
                Ok(()) => {
                    if let Some(eng) = self.engine.read().await.as_ref() {
                        eng.trigger_sync();
                    }
                    return Ok(space.local_path.join(target.replace('/', std::path::MAIN_SEPARATOR_STR)));
                }
                Err(oc_protocol::ProtocolError::PreconditionFailed { .. }) => target = alt(attempt + 1),
                // Its folder was deleted too: recreated, then tried again.
                Err(oc_protocol::ProtocolError::HttpStatus { status: 409, .. }) if attempt == 0 => {
                    let mut acc = String::new();
                    for seg in target.split('/').rev().skip(1).collect::<Vec<_>>().into_iter().rev() {
                        acc = if acc.is_empty() { seg.to_string() } else { format!("{acc}/{seg}") };
                        let _ = oc_protocol::webdav::mkcol(&self.http, &tok, &space.dav_url, &acc).await;
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        anyhow::bail!("aucun nom libre pour restaurer {original_location}")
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

/// Shows a Windows notification through a short-lived `opencloud-rs notify` process: the
/// WinRT libraries a notification needs are never loaded into this long-running app.
pub fn show_notification(n: &oc_core::alerts::Notification) {
    tracing::info!("notification: {} — {}", n.title, n.body);
    let Some(cli) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(if cfg!(windows) { "opencloud-rs.exe" } else { "opencloud-rs" })))
        .filter(|p| p.exists())
    else {
        return;
    };
    let mut cmd = std::process::Command::new(cli);
    cmd.args(["notify", "--title", &n.title, "--body", &n.body, "--open", n.target.uri()]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    if let Err(e) = cmd.spawn() {
        tracing::warn!("notification not shown: {e}");
    }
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
