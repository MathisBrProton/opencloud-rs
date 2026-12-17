use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use oc_protocol::auth::TokenManager;
use oc_protocol::sse::{run_sse_loop, RemoteHint};
use oc_protocol::tus::upload_tus;
use oc_protocol::webdav::{delete, mkcol, move_item, propfind, sha1_file, upload_put, DavItem};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch, Notify, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::activity::{ActivityKind, ActivityLog};

use crate::backend::{LocalChangeDecision, LocalSyncBackend, SyncBackend};
use crate::config::{AppConfig, SpaceSyncConfig};
use crate::conflict::preserve_local_conflict;
use crate::db::{SyncDb, SyncedItem};
use crate::ignore::IgnoreRules;
use crate::planner::{plan_3way, scan_local_tree, scan_remote_targeted, SyncAction};
use crate::watcher::{spawn_space_watcher, CoalescedKind, EchoSuppressor, SettledEvent};
use crate::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EngineState {
    Idle,
    Syncing,
    Paused,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineSnapshot {
    pub state: EngineState,
    pub sse_connected: bool,
    #[serde(default)]
    pub http3_active: bool,
    pub active_transfers: usize,
    pub total_synced_ops: u64,
    pub conflict_count: usize,
    pub last_sync_duration_ms: u64,
    pub last_error: Option<String>,
}

impl Default for EngineSnapshot {
    fn default() -> Self {
        Self {
            state: EngineState::Idle,
            sse_connected: false,
            http3_active: false,
            active_transfers: 0,
            total_synced_ops: 0,
            conflict_count: 0,
            last_sync_duration_ms: 0,
            last_error: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SpaceSyncStats {
    pub actions_executed: usize,
    pub propfind_requests: usize,
    pub skipped_unchanged: bool,
}

pub struct SyncEngine {
    pub http: reqwest::Client,
    pub sse_http: reqwest::Client,
    pub config: AppConfig,
    pub db: SyncDb,
    pub tokens: TokenManager,
    pub echo: EchoSuppressor,
    pub backends: HashMap<String, Arc<dyn SyncBackend>>,
    pub activity: ActivityLog,
    paused: Arc<AtomicBool>,
    snapshot_tx: watch::Sender<EngineSnapshot>,
    snapshot_rx: watch::Receiver<EngineSnapshot>,
    manual_trigger: Arc<Notify>,
}

impl SyncEngine {
    pub fn new(http: reqwest::Client, config: AppConfig, db: SyncDb, tokens: TokenManager) -> Self {
        let echo = EchoSuppressor::default();
        let default_backend: Arc<dyn SyncBackend> = Arc::new(LocalSyncBackend::new(echo.clone()));
        let mut backends = HashMap::new();
        for sp in &config.spaces {
            backends.insert(sp.space_id.clone(), default_backend.clone());
        }
        let (snapshot_tx, snapshot_rx) = watch::channel(EngineSnapshot::default());
        Self {
            http: http.clone(),
            sse_http: http,
            config,
            db,
            tokens,
            echo,
            backends,
            activity: ActivityLog::default(),
            paused: Arc::new(AtomicBool::new(false)),
            snapshot_tx,
            snapshot_rx,
            manual_trigger: Arc::new(Notify::new()),
        }
    }

    /// Replaces the WebDAV/TUS data client (e.g. with HTTP/3 QUIC) while keeping SSE on HTTP/2.
    pub fn with_data_client(mut self, data_http: reqwest::Client, http3_active: bool) -> Self {
        self.http = data_http;
        self.update_snapshot(|s| s.http3_active = http3_active);
        self
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
        self.update_snapshot(|s| {
            s.state = if paused {
                EngineState::Paused
            } else {
                EngineState::Idle
            };
        });
        self.activity.push(
            ActivityKind::Info,
            "Système",
            "",
            0,
            if paused {
                "Synchronisation mise en pause"
            } else {
                "Synchronisation reprise"
            },
        );
        if !paused {
            self.trigger_sync();
        }
    }

    pub fn set_space_backend(&mut self, space_id: &str, backend: Arc<dyn SyncBackend>) {
        self.backends.insert(space_id.to_string(), backend);
    }

    pub fn subscribe_status(&self) -> watch::Receiver<EngineSnapshot> {
        self.snapshot_rx.clone()
    }

    pub fn trigger_sync(&self) {
        self.manual_trigger.notify_one();
    }

    /// Runs a single synchronization pass across all active spaces.
    pub async fn sync_all_once(&self, force_full: bool) -> Result<Vec<SpaceSyncStats>> {
        if self.is_paused() {
            return Ok(Vec::new());
        }
        self.update_snapshot(|s| s.state = EngineState::Syncing);
        let t0 = Instant::now();
        let mut all_stats = Vec::new();

        for sp in &self.config.spaces {
            if sp.paused {
                continue;
            }
            match self.sync_space(sp, force_full).await {
                Ok(stats) => all_stats.push(stats),
                Err(err) => {
                    tracing::error!("sync failed for space '{}': {err}", sp.name);
                    let msg = err.to_string();
                    self.activity.push(
                        ActivityKind::Error,
                        &sp.name,
                        "",
                        0,
                        msg.clone(),
                    );
                    self.update_snapshot(|s| {
                        s.state = EngineState::Error;
                        s.last_error = Some(msg.clone());
                    });
                    return Err(err);
                }
            }
        }

        let elapsed = t0.elapsed().as_millis() as u64;
        let conflicts = self.db.unresolved_conflict_count().unwrap_or(0);
        let ops: u64 = all_stats.iter().map(|s| s.actions_executed as u64).sum();

        self.update_snapshot(|s| {
            s.state = EngineState::Idle;
            s.last_sync_duration_ms = elapsed;
            s.total_synced_ops += ops;
            s.conflict_count = conflicts;
            s.last_error = None;
        });

        self.db.shrink_memory();

        Ok(all_stats)
    }

    /// Synchronizes one space using ETag-guided targeted WebDAV diff + 3-way reconciliation.
    pub async fn sync_space(
        &self,
        space: &SpaceSyncConfig,
        force_full: bool,
    ) -> Result<SpaceSyncStats> {
        if !space.local_path.exists() {
            std::fs::create_dir_all(&space.local_path)?;
        }

        let ignore = IgnoreRules::load_for_root(&space.local_path);
        let backend = self
            .backends
            .get(&space.space_id)
            .cloned()
            .unwrap_or_else(|| Arc::new(LocalSyncBackend::new(self.echo.clone())));

        let token = self.tokens.access_token().await?;
        let db_items = self.db.get_all_items(&space.space_id)?;
        let cached_root_etag = self.db.get_space_root_etag(&space.space_id)?;

        let remote_scan = scan_remote_targeted(
            &self.http,
            &token,
            &space.dav_url,
            cached_root_etag.as_deref(),
            &db_items,
            self.config.performance.max_concurrent_transfers,
            force_full,
        )
        .await?;

        let local_tree = scan_local_tree(&space.local_path, &ignore)?;

        // Fast exit if neither remote root ETag nor local tree changed vs baseline.
        let has_local_changes = local_tree.iter().any(|(rel, loc)| {
            match db_items.get(rel) {
                None => true,
                Some(b) => {
                    loc.is_dir != b.is_dir
                        || (!loc.is_dir && (loc.size != b.local_size || loc.mtime_unix != b.local_mtime))
                }
            }
        }) || db_items.keys().any(|k| !local_tree.contains_key(k));

        if remote_scan.unchanged && !has_local_changes {
            return Ok(SpaceSyncStats {
                actions_executed: 0,
                propfind_requests: remote_scan.propfind_requests,
                skipped_unchanged: true,
            });
        }

        let remote_map: HashMap<String, DavItem> = if remote_scan.unchanged {
            // Reconstruct remote map from baseline since remote root ETag did not change.
            db_items
                .values()
                .map(|b| {
                    (
                        b.rel_path.clone(),
                        DavItem {
                            rel_path: b.rel_path.clone(),
                            is_dir: b.is_dir,
                            etag: b.etag.clone(),
                            size: b.local_size,
                            mtime_unix: b.local_mtime,
                            remote_id: b.remote_id.clone(),
                            sha1: b.local_sha1.clone(),
                            permissions: String::new(),
                        },
                    )
                })
                .collect()
        } else {
            remote_scan
                .items
                .into_iter()
                .filter(|(p, _)| !ignore.is_ignored(p))
                .collect()
        };

        // Adopt matching existing local files/dirs into baseline without re-downloading or re-uploading.
        for (rel, loc) in &local_tree {
            if db_items.contains_key(rel) {
                continue;
            }
            let Some(rem) = remote_map.get(rel) else {
                continue;
            };
            if loc.is_dir && rem.is_dir {
                let _ = backend
                    .mark_in_sync(&space.local_path, &space.space_id, &rem.remote_id, rel)
                    .await;
                self.db.upsert_item(&SyncedItem {
                    space_id: space.space_id.clone(),
                    rel_path: rel.clone(),
                    is_dir: true,
                    remote_id: rem.remote_id.clone(),
                    etag: rem.etag.clone(),
                    local_mtime: loc.mtime_unix,
                    local_size: 0,
                    local_sha1: None,
                    sync_state: "synced".into(),
                })?;
            } else if !loc.is_dir && !rem.is_dir && loc.size == rem.size {
                let full_p = space
                    .local_path
                    .join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
                let matches = if backend.is_vfs() {
                    true
                } else if let Some(r_sha1) = &rem.sha1 {
                    sha1_file(&full_p)
                        .await
                        .is_ok_and(|l| l.eq_ignore_ascii_case(r_sha1))
                } else {
                    false
                };
                if matches {
                    let _ = backend
                        .mark_in_sync(&space.local_path, &space.space_id, &rem.remote_id, rel)
                        .await;
                    self.db.upsert_item(&SyncedItem {
                        space_id: space.space_id.clone(),
                        rel_path: rel.clone(),
                        is_dir: false,
                        remote_id: rem.remote_id.clone(),
                        etag: rem.etag.clone(),
                        local_mtime: loc.mtime_unix,
                        local_size: loc.size,
                        local_sha1: rem.sha1.clone(),
                        sync_state: "synced".into(),
                    })?;
                }
            }
        }

        let db_items = self.db.get_all_items(&space.space_id)?;
        let raw_actions = plan_3way(&space.local_path, &db_items, &local_tree, &remote_map).await?;
        let (actions, blocked_deletes) =
            apply_mass_delete_guard(raw_actions, db_items.len(), local_tree.len());
        if let Some(cnt) = blocked_deletes {
            let msg = format!(
                "Sécurité anti-suppression massive : {cnt} suppressions distantes bloquées"
            );
            tracing::error!("{msg}");
            self.activity
                .push(ActivityKind::Error, &space.name, "", 0, msg.clone());
            self.update_snapshot(|s| s.last_error = Some(msg));
        }
        let action_count = actions.len();

        self.execute_actions(space, backend, actions).await?;

        // Refresh root ETag only when no mass-delete safety block occurred.
        if blocked_deletes.is_none() {
            let new_root = propfind(&self.http, &token, &space.dav_url, "", 0).await?;
            if let Some(root_item) = new_root.first() {
                if !root_item.etag.is_empty() {
                    self.db.set_space_root_etag(&space.space_id, &root_item.etag)?;
                }
            } else if !remote_scan.root_etag.is_empty() {
                self.db
                    .set_space_root_etag(&space.space_id, &remote_scan.root_etag)?;
            }
        }

        Ok(SpaceSyncStats {
            actions_executed: action_count,
            propfind_requests: remote_scan.propfind_requests,
            skipped_unchanged: false,
        })
    }

    async fn execute_actions(
        &self,
        space: &SpaceSyncConfig,
        backend: Arc<dyn SyncBackend>,
        actions: Vec<SyncAction>,
    ) -> Result<()> {
        let mut moves = Vec::new();
        let mut dir_creates = Vec::new();
        let mut transfers = Vec::new();
        let mut deletes = Vec::new();

        for a in actions {
            match a {
                SyncAction::MoveRemote { .. } => moves.push(a),
                SyncAction::CreateLocalDir { .. } | SyncAction::CreateRemoteDir { .. } => {
                    dir_creates.push(a);
                }
                SyncAction::DeleteLocal { .. } | SyncAction::DeleteRemote { .. } => {
                    deletes.push(a);
                }
                _ => transfers.push(a),
            }
        }

        // Phase 0: Remote WebDAV MOVEs sequentially before creates/transfers/deletes.
        for a in moves {
            self.execute_single_action(space, &backend, a).await?;
        }

        // Phase 1: Directories sequentially in topological shallowest-first order.
        for a in dir_creates {
            self.execute_single_action(space, &backend, a).await?;
        }

        // Phase 2: File transfers concurrently up to `max_concurrent_transfers`.
        let sem = Arc::new(Semaphore::new(
            self.config.performance.max_concurrent_transfers.max(1),
        ));
        let mut handles = Vec::with_capacity(transfers.len());
        for a in transfers {
            let permit = sem.clone().acquire_owned().await.expect("semaphore closed");
            let sp = space.clone();
            let bk = backend.clone();
            let http = self.http.clone();
            let db = self.db.clone();
            let echo = self.echo.clone();
            let tokens = self.tokens.clone();
            let activity = self.activity.clone();
            let tus_thresh = self.config.performance.tus_threshold_bytes;
            handles.push(tokio::spawn(async move {
                let _permit = permit;
                execute_action_detached(
                    &http,
                    &db,
                    &echo,
                    &tokens,
                    &activity,
                    &sp,
                    &bk,
                    tus_thresh,
                    a,
                )
                .await
            }));
        }
        for h in handles {
            h.await.expect("transfer task panicked")?;
        }

        // Phase 3: Deletes deepest-first.
        for a in deletes {
            self.execute_single_action(space, &backend, a).await?;
        }

        Ok(())
    }

    async fn execute_single_action(
        &self,
        space: &SpaceSyncConfig,
        backend: &Arc<dyn SyncBackend>,
        action: SyncAction,
    ) -> Result<()> {
        execute_action_detached(
            &self.http,
            &self.db,
            &self.echo,
            &self.tokens,
            &self.activity,
            space,
            backend,
            self.config.performance.tus_threshold_bytes,
            action,
        )
        .await
    }

    /// Executes a fast-path targeted local event batch without scanning the entire tree.
    pub async fn handle_local_events(
        &self,
        space: &SpaceSyncConfig,
        events: Vec<SettledEvent>,
    ) -> Result<()> {
        let token = self.tokens.access_token().await?;
        let backend = self
            .backends
            .get(&space.space_id)
            .cloned()
            .unwrap_or_else(|| Arc::new(LocalSyncBackend::new(self.echo.clone())));

        let mut actions = Vec::new();

        for ev in events {
            match ev.kind {
                CoalescedKind::Upsert => {
                    if backend
                        .classify_local_event(&space.local_path, &ev.rel_path)
                        .await?
                        == LocalChangeDecision::SkipInSync
                    {
                        continue;
                    }
                    let meta = backend.local_meta(&space.local_path, &ev.rel_path).await?;
                    let Some(meta) = meta else { continue };
                    let existing = self.db.get_item(&space.space_id, &ev.rel_path)?;
                    if meta.is_dir {
                        if existing.is_none() {
                            actions.push(SyncAction::CreateRemoteDir {
                                rel_path: ev.rel_path,
                            });
                        }
                    } else {
                        let base_etag = existing.map(|b| b.etag);
                        actions.push(SyncAction::UploadFile {
                            rel_path: ev.rel_path,
                            baseline_etag: base_etag,
                        });
                    }
                }
                CoalescedKind::Delete => {
                    if self.db.get_item(&space.space_id, &ev.rel_path)?.is_some() {
                        actions.push(SyncAction::DeleteRemote {
                            rel_path: ev.rel_path,
                        });
                    }
                }
                CoalescedKind::Rename { from_rel_path } => {
                    if self
                        .db
                        .get_item(&space.space_id, &from_rel_path)?
                        .is_some()
                    {
                        actions.push(SyncAction::MoveRemote {
                            from_rel_path,
                            to_rel_path: ev.rel_path,
                        });
                    } else if backend
                        .classify_local_event(&space.local_path, &ev.rel_path)
                        .await?
                        != LocalChangeDecision::SkipInSync
                    {
                        if let Some(meta) = backend.local_meta(&space.local_path, &ev.rel_path).await? {
                            if meta.is_dir {
                                actions.push(SyncAction::CreateRemoteDir {
                                    rel_path: ev.rel_path,
                                });
                            } else {
                                actions.push(SyncAction::UploadFile {
                                    rel_path: ev.rel_path,
                                    baseline_etag: None,
                                });
                            }
                        }
                    }
                }
            }
        }

        if !actions.is_empty() {
            let count = actions.len();
            self.execute_actions(space, backend, actions).await?;
            let new_root = propfind(&self.http, &token, &space.dav_url, "", 0).await?;
            if let Some(root_item) = new_root.first() {
                if !root_item.etag.is_empty() {
                    self.db.set_space_root_etag(&space.space_id, &root_item.etag)?;
                }
            }
            self.update_snapshot(|s| s.total_synced_ops += count as u64);
        }
        Ok(())
    }

    /// Runs the continuous real-time daemon: SSE push stream + OS FS watchers + fallback poll.
    pub async fn run_forever(&self, cancel: CancellationToken) -> Result<()> {
        // Initial sync pass on startup.
        if let Err(err) = self.sync_all_once(false).await {
            tracing::warn!("initial sync pass failed: {err}");
        }

        let (sse_hint_tx, mut sse_hint_rx) = mpsc::channel::<RemoteHint>(256);
        let (sse_status_tx, mut sse_status_rx) = watch::channel(false);

        if let Some(account) = &self.config.account {
            let http = self.sse_http.clone();
            let url = account.server_url.clone();
            let tokens = self.tokens.clone();
            let c = cancel.clone();
            tokio::spawn(async move {
                run_sse_loop(http, url, tokens, sse_hint_tx, sse_status_tx, c).await;
            });
        }

        // Start native FS watchers for all active spaces.
        let (local_tx, mut local_rx) = mpsc::channel::<(String, Vec<SettledEvent>)>(256);
        let mut _watchers = Vec::new();
        for sp in &self.config.spaces {
            if sp.paused {
                continue;
            }
            if !sp.local_path.exists() {
                std::fs::create_dir_all(&sp.local_path)?;
            }
            let ignore = IgnoreRules::load_for_root(&sp.local_path);
            let (sp_tx, mut sp_rx) = mpsc::channel::<Vec<SettledEvent>>(128);
            let w = spawn_space_watcher(
                sp.local_path.clone(),
                ignore,
                self.echo.clone(),
                Duration::from_millis(self.config.performance.debounce_ms),
                sp_tx,
            )?;
            _watchers.push(w);

            let sp_id = sp.space_id.clone();
            let agg_tx = local_tx.clone();
            tokio::spawn(async move {
                while let Some(batch) = sp_rx.recv().await {
                    if agg_tx.send((sp_id.clone(), batch)).await.is_err() {
                        break;
                    }
                }
            });
        }

        let poll_dur = Duration::from_secs(self.config.performance.fallback_poll_secs.max(15));
        let mut fallback_tick = tokio::time::interval(poll_dur);
        fallback_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    tracing::info!("sync engine shutting down");
                    return Ok(());
                }
                Ok(()) = sse_status_rx.changed() => {
                    let connected = *sse_status_rx.borrow();
                    self.update_snapshot(|s| s.sse_connected = connected);
                }
                Some(hint) = sse_hint_rx.recv() => {
                    // Micro-coalesce bursts of SSE events over 40ms, then sync immediately.
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    let mut target_spaces = Vec::new();
                    if let Some(sid) = hint.space_id {
                        target_spaces.push(sid);
                    }
                    while let Ok(more) = sse_hint_rx.try_recv() {
                        if let Some(sid) = more.space_id {
                            target_spaces.push(sid);
                        }
                    }

                    if target_spaces.is_empty() {
                        let _ = self.sync_all_once(false).await;
                    } else {
                        for sp in &self.config.spaces {
                            if !sp.paused && target_spaces.iter().any(|id| id == &sp.space_id) {
                                let _ = self.sync_space(sp, false).await;
                            }
                        }
                    }
                }
                Some((space_id, batch)) = local_rx.recv() => {
                    if !self.is_paused() {
                        if let Some(sp) = self.config.spaces.iter().find(|s| s.space_id == space_id) {
                            if let Err(err) = self.handle_local_events(sp, batch).await {
                                tracing::warn!("local event sync error: {err}");
                            }
                        }
                    }
                }
                _ = self.manual_trigger.notified() => {
                    let _ = self.sync_all_once(false).await;
                }
                _ = fallback_tick.tick() => {
                    let _ = self.sync_all_once(false).await;
                }
            }
        }
    }

    fn update_snapshot(&self, f: impl FnOnce(&mut EngineSnapshot)) {
        let mut cur = self.snapshot_rx.borrow().clone();
        f(&mut cur);
        let _ = self.snapshot_tx.send(cur);
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_action_detached(
    http: &reqwest::Client,
    db: &SyncDb,
    echo: &EchoSuppressor,
    tokens: &TokenManager,
    activity: &ActivityLog,
    space: &SpaceSyncConfig,
    backend: &Arc<dyn SyncBackend>,
    tus_threshold_bytes: u64,
    action: SyncAction,
) -> Result<()> {
    let token = tokens.access_token().await?;

    match action {
        SyncAction::CreateLocalDir { rel_path, item } => {
            backend.ensure_dir(&space.local_path, &rel_path).await?;
            let meta = backend.local_meta(&space.local_path, &rel_path).await?;
            let _ = backend
                .mark_in_sync(&space.local_path, &space.space_id, &item.remote_id, &rel_path)
                .await;
            db.upsert_item(&SyncedItem {
                space_id: space.space_id.clone(),
                rel_path,
                is_dir: true,
                remote_id: item.remote_id,
                etag: item.etag,
                local_mtime: meta.map(|m| m.mtime_unix).unwrap_or(item.mtime_unix),
                local_size: 0,
                local_sha1: None,
                sync_state: "synced".into(),
            })?;
        }
        SyncAction::CreateRemoteDir { rel_path } => {
            mkcol(http, &token, &space.dav_url, &rel_path).await?;
            let info = propfind(http, &token, &space.dav_url, &rel_path, 0).await?;
            let (etag, remote_id) = info
                .first()
                .map(|i| (i.etag.clone(), i.remote_id.clone()))
                .unwrap_or_default();
            let meta = backend.local_meta(&space.local_path, &rel_path).await?;
            let _ = backend
                .mark_in_sync(&space.local_path, &space.space_id, &remote_id, &rel_path)
                .await;
            db.upsert_item(&SyncedItem {
                space_id: space.space_id.clone(),
                rel_path,
                is_dir: true,
                remote_id,
                etag,
                local_mtime: meta.map(|m| m.mtime_unix).unwrap_or(0),
                local_size: 0,
                local_sha1: None,
                sync_state: "synced".into(),
            })?;
        }
        SyncAction::MoveRemote {
            from_rel_path,
            to_rel_path,
        } => {
            ensure_remote_parents(http, db, &token, space, &to_rel_path).await?;

            match move_item(http, &token, &space.dav_url, &from_rel_path, &to_rel_path, true).await
            {
                Ok(()) => {
                    db.rename_subtree(&space.space_id, &from_rel_path, &to_rel_path)?;
                    if let Ok(info) = propfind(http, &token, &space.dav_url, &to_rel_path, 0).await
                    {
                        if let Some(remote_item) = info.into_iter().next() {
                            if let Ok(Some(mut existing)) =
                                db.get_item(&space.space_id, &to_rel_path)
                            {
                                existing.etag = remote_item.etag;
                                if !remote_item.remote_id.is_empty() {
                                    existing.remote_id = remote_item.remote_id.clone();
                                }
                                let _ = db.upsert_item(&existing);
                            }
                            let _ = backend
                                .mark_in_sync(
                                    &space.local_path,
                                    &space.space_id,
                                    &remote_item.remote_id,
                                    &to_rel_path,
                                )
                                .await;
                        }
                    }
                    activity.push(
                        ActivityKind::Info,
                        &space.name,
                        to_rel_path,
                        0,
                        format!("Déplacé depuis {from_rel_path}"),
                    );
                }
                Err(oc_protocol::ProtocolError::NotFound(_)) => {
                    // Source missing on remote: drop stale baseline and upload destination if present locally.
                    db.delete_subtree(&space.space_id, &from_rel_path)?;
                    if backend
                        .classify_local_event(&space.local_path, &to_rel_path)
                        .await?
                        != LocalChangeDecision::SkipInSync
                    {
                        if let Some(meta) = backend.local_meta(&space.local_path, &to_rel_path).await?
                        {
                            let fallback = if meta.is_dir {
                                SyncAction::CreateRemoteDir {
                                    rel_path: to_rel_path,
                                }
                            } else {
                                SyncAction::UploadFile {
                                    rel_path: to_rel_path,
                                    baseline_etag: None,
                                }
                            };
                            Box::pin(execute_action_detached(
                                http,
                                db,
                                echo,
                                tokens,
                                activity,
                                space,
                                backend,
                                tus_threshold_bytes,
                                fallback,
                            ))
                            .await?;
                        }
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        SyncAction::DownloadFile { item } => {
            let (sha1, mtime) = backend
                .download_item(http, &token, &space.dav_url, &space.local_path, &item)
                .await?;
            let target = space
                .local_path
                .join(item.rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
            if !tokio::fs::try_exists(&target).await.unwrap_or(false) {
                return Err(crate::CoreError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("downloaded item missing on disk: {}", target.display()),
                )));
            }
            let rel = item.rel_path.clone();
            let sz = item.size;
            db.upsert_item(&SyncedItem {
                space_id: space.space_id.clone(),
                rel_path: item.rel_path,
                is_dir: false,
                remote_id: item.remote_id,
                etag: item.etag,
                local_mtime: mtime,
                local_size: item.size,
                local_sha1: sha1,
                sync_state: "synced".into(),
            })?;
            activity.push(
                ActivityKind::Download,
                &space.name,
                rel,
                sz,
                if backend.is_vfs() {
                    "Placeholder VFS"
                } else {
                    "Téléchargé"
                },
            );
        }
        SyncAction::UploadFile {
            rel_path,
            baseline_etag,
        } => {
            let full_path = space
                .local_path
                .join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
            if !full_path.exists() {
                return Ok(());
            }
            let meta = tokio::fs::metadata(&full_path).await?;
            let size = meta.len();
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or_else(|| chrono::Utc::now().timestamp());
            let sha1 = sha1_file(&full_path).await?;

            // Ensure parent directories exist remotely, skipping those already tracked in SQLite.
            ensure_remote_parents(http, db, &token, space, &rel_path).await?;

            let mut upload_res = if size > tus_threshold_bytes {
                upload_tus(
                    http,
                    &token,
                    &space.dav_url,
                    &rel_path,
                    &full_path,
                    mtime,
                    Some(&sha1),
                    tus_threshold_bytes,
                )
                .await
            } else {
                upload_put(
                    http,
                    &token,
                    &space.dav_url,
                    &rel_path,
                    &full_path,
                    mtime,
                    Some(&sha1),
                    baseline_etag.as_deref(),
                )
                .await
            };

            // Fallback: if remote parent was deleted out-of-band (409), recreate parents and retry once.
            if matches!(
                upload_res,
                Err(oc_protocol::ProtocolError::HttpStatus { status: 409, .. })
            ) && size <= tus_threshold_bytes
            {
                force_create_remote_parents(http, &token, &space.dav_url, &rel_path).await;
                upload_res = upload_put(
                    http,
                    &token,
                    &space.dav_url,
                    &rel_path,
                    &full_path,
                    mtime,
                    Some(&sha1),
                    baseline_etag.as_deref(),
                )
                .await;
            }

            match upload_res {
                Ok(maybe_etag) => {
                    let (etag, remote_id) = match maybe_etag {
                        Some(e) if !e.is_empty() => (e, String::new()),
                        _ => propfind(http, &token, &space.dav_url, &rel_path, 0)
                            .await
                            .ok()
                            .and_then(|v| {
                                v.into_iter()
                                    .next()
                                    .map(|i| (i.etag, i.remote_id))
                            })
                            .unwrap_or_default(),
                    };
                    let rel_copy = rel_path.clone();
                    let _ = backend
                        .mark_in_sync(&space.local_path, &space.space_id, &remote_id, &rel_copy)
                        .await;
                    db.upsert_item(&SyncedItem {
                        space_id: space.space_id.clone(),
                        rel_path,
                        is_dir: false,
                        remote_id,
                        etag,
                        local_mtime: mtime,
                        local_size: size,
                        local_sha1: Some(sha1),
                        sync_state: "synced".into(),
                    })?;
                    activity.push(
                        ActivityKind::Upload,
                        &space.name,
                        rel_copy,
                        size,
                        "Envoyé",
                    );
                }
                Err(oc_protocol::ProtocolError::PreconditionFailed { .. }) => {
                    // Remote changed concurrently! Preserve local conflict copy and download remote.
                    let remote_items = propfind(http, &token, &space.dav_url, &rel_path, 0).await?;
                    if let Some(remote_item) = remote_items.into_iter().next() {
                        preserve_local_conflict(
                            db,
                            echo,
                            &space.space_id,
                            &space.local_path,
                            &rel_path,
                            "412 If-Match precondition failed during upload",
                        )
                        .await?;
                        let (dl_sha1, dl_mtime) = backend
                            .download_item(
                                http,
                                &token,
                                &space.dav_url,
                                &space.local_path,
                                &remote_item,
                            )
                            .await?;
                        db.upsert_item(&SyncedItem {
                            space_id: space.space_id.clone(),
                            rel_path: remote_item.rel_path,
                            is_dir: false,
                            remote_id: remote_item.remote_id,
                            etag: remote_item.etag,
                            local_mtime: dl_mtime,
                            local_size: remote_item.size,
                            local_sha1: dl_sha1,
                            sync_state: "synced".into(),
                        })?;
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        SyncAction::DeleteLocal { rel_path } => {
            backend.delete_local(&space.local_path, &rel_path).await?;
            db.delete_subtree(&space.space_id, &rel_path)?;
            activity.push(
                ActivityKind::Delete,
                &space.name,
                rel_path,
                0,
                "Supprimé en local",
            );
        }
        SyncAction::DeleteRemote { rel_path } => {
            delete(http, &token, &space.dav_url, &rel_path).await?;
            db.delete_subtree(&space.space_id, &rel_path)?;
            activity.push(
                ActivityKind::Delete,
                &space.name,
                rel_path,
                0,
                "Supprimé sur le serveur",
            );
        }
        SyncAction::ResolveConflict { item, reason } => {
            let rel_copy = item.rel_path.clone();
            preserve_local_conflict(
                db,
                echo,
                &space.space_id,
                &space.local_path,
                &item.rel_path,
                &reason,
            )
            .await?;
            let (sha1, mtime) = backend
                .download_item(http, &token, &space.dav_url, &space.local_path, &item)
                .await?;
            db.upsert_item(&SyncedItem {
                space_id: space.space_id.clone(),
                rel_path: item.rel_path,
                is_dir: false,
                remote_id: item.remote_id,
                etag: item.etag,
                local_mtime: mtime,
                local_size: item.size,
                local_sha1: sha1,
                sync_state: "synced".into(),
            })?;
            activity.push(
                ActivityKind::Conflict,
                &space.name,
                rel_copy,
                item.size,
                reason,
            );
        }
    }

    Ok(())
}

async fn ensure_remote_parents(
    http: &reqwest::Client,
    db: &SyncDb,
    token: &str,
    space: &SpaceSyncConfig,
    rel_path: &str,
) -> Result<()> {
    let Some((parent, _)) = rel_path.rsplit_once('/') else {
        return Ok(());
    };
    let mut acc = String::new();
    for seg in parent.split('/') {
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(seg);
        if db.get_item(&space.space_id, &acc)?.is_some() {
            continue;
        }
        if mkcol(http, token, &space.dav_url, &acc).await.is_ok() {
            let _ = db.upsert_item(&SyncedItem {
                space_id: space.space_id.clone(),
                rel_path: acc.clone(),
                is_dir: true,
                remote_id: String::new(),
                etag: String::new(),
                local_mtime: 0,
                local_size: 0,
                local_sha1: None,
                sync_state: "synced".into(),
            });
        }
    }
    Ok(())
}

async fn force_create_remote_parents(
    http: &reqwest::Client,
    token: &str,
    dav_url: &str,
    rel_path: &str,
) {
    let Some((parent, _)) = rel_path.rsplit_once('/') else {
        return;
    };
    let mut acc = String::new();
    for seg in parent.split('/') {
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(seg);
        let _ = mkcol(http, token, dav_url, &acc).await;
    }
}

/// Circuit breaker preventing accidental mass remote deletion if local files/placeholders vanish.
pub fn apply_mass_delete_guard(
    actions: Vec<SyncAction>,
    baseline_count: usize,
    local_count: usize,
) -> (Vec<SyncAction>, Option<usize>) {
    let remote_delete_count = actions
        .iter()
        .filter(|a| matches!(a, SyncAction::DeleteRemote { .. }))
        .count();

    let triggered = (remote_delete_count > 25 && remote_delete_count * 5 >= baseline_count)
        || (local_count == 0 && baseline_count > 5 && remote_delete_count > 0);

    if triggered {
        let filtered = actions
            .into_iter()
            .filter(|a| !matches!(a, SyncAction::DeleteRemote { .. }))
            .collect();
        (filtered, Some(remote_delete_count))
    } else {
        (actions, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mass_delete_guard_blocks_runaway_deletes() {
        let actions: Vec<SyncAction> = (0..30)
            .map(|i| SyncAction::DeleteRemote {
                rel_path: format!("f{i}.txt"),
            })
            .collect();
        let (filtered, blocked) = apply_mass_delete_guard(actions, 50, 20);
        assert_eq!(blocked, Some(30));
        assert!(filtered.is_empty());

        // Small intentional deletes (<= 25) are still allowed when local tree is non-empty.
        let small = vec![SyncAction::DeleteRemote {
            rel_path: "one.txt".into(),
        }];
        let (kept, blocked2) = apply_mass_delete_guard(small, 50, 49);
        assert_eq!(blocked2, None);
        assert_eq!(kept.len(), 1);
    }
}
