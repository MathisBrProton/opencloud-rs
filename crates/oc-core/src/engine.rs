use std::collections::{HashMap, HashSet};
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
use crate::planner::{
    action_path, detect_remote_renames, local_name_problem, path_depth, plan_3way, scan_local_tree,
    scan_remote_targeted, LocalScan, SyncAction,
};
use crate::watcher::{spawn_space_watcher, CoalescedKind, EchoSuppressor, SettledEvent};
use crate::{CoreError, Result};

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
    /// Items currently failing (waiting for a retry).
    #[serde(default)]
    pub failed_items: usize,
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
            failed_items: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SpaceSyncStats {
    /// Actions that succeeded.
    pub actions_executed: usize,
    pub propfind_requests: usize,
    pub skipped_unchanged: bool,
    /// Actions that failed this pass (recorded for a retry with backoff).
    pub failed: usize,
    /// Actions not attempted because their previous failure is still in backoff.
    pub held_back: usize,
    /// Remote deletions blocked by the mass-delete guard.
    pub blocked_deletes: usize,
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
    /// Remote deletions sent by the watcher recently (time, item count).
    /// Live remote deletions of the last minute, per space (mass-deletion guard).
    recent_live_deletes: Arc<std::sync::Mutex<HashMap<String, DeleteWindow>>>,
    /// Passes in a row that failed as a whole (network, server down...): retried 10 s later,
    /// 3 times at most, like the official client; then only the normal triggers.
    failed_passes: Arc<std::sync::atomic::AtomicU32>,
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
            recent_live_deletes: Default::default(),
            failed_passes: Default::default(),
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
        self.sync_spaces(force_full, None).await
    }

    /// Syncs the active spaces (all, or only `only`), and publishes the outcome in the status.
    async fn sync_spaces(&self, force_full: bool, only: Option<&[String]>) -> Result<Vec<SpaceSyncStats>> {
        if self.is_paused() {
            return Ok(Vec::new());
        }
        self.update_snapshot(|s| s.state = EngineState::Syncing);
        let t0 = Instant::now();
        let mut all_stats = Vec::new();

        // One space failing (even fatally) must not stop the others.
        let mut first_fatal = None;
        let mut problems = Vec::new();
        for sp in &self.config.spaces {
            if sp.paused || only.is_some_and(|ids| !ids.contains(&sp.space_id)) {
                continue;
            }
            match self.sync_space_with_recovery(sp, force_full).await {
                Ok(stats) => {
                    if stats.failed + stats.held_back > 0 {
                        problems.push(format!(
                            "{} : {} élément(s) en erreur, nouvel essai automatique",
                            sp.name,
                            stats.failed + stats.held_back
                        ));
                    }
                    if stats.blocked_deletes > 0 {
                        problems.push(format!(
                            "{} : sécurité anti-suppression massive, {} suppressions distantes bloquées",
                            sp.name, stats.blocked_deletes
                        ));
                    }
                    all_stats.push(stats);
                }
                Err(err) => {
                    tracing::error!("sync failed for space '{}': {err}", sp.name);
                    self.activity
                        .push(ActivityKind::Error, &sp.name, "", 0, err.to_string());
                    problems.push(format!("{} : {err}", sp.name));
                    first_fatal.get_or_insert(err);
                }
            }
        }

        let elapsed = t0.elapsed().as_millis() as u64;
        let roots: Vec<_> = self.config.spaces.iter().map(|s| (s.space_id.clone(), s.local_path.clone())).collect();
        let _ = crate::conflict::forget_vanished_conflicts(&self.db, &roots);
        let conflicts = self.db.unresolved_conflict_count().unwrap_or(0);
        let failed_items = self.db.failure_count().unwrap_or(0);
        let ops: u64 = all_stats.iter().map(|s| s.actions_executed as u64).sum();
        let fatal = first_fatal.is_some();
        if fatal {
            self.failed_passes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        } else {
            self.failed_passes.store(0, std::sync::atomic::Ordering::Relaxed);
        }

        self.update_snapshot(|s| {
            // A pause requested during the pass stays visible.
            s.state = if fatal {
                EngineState::Error
            } else if self.is_paused() {
                EngineState::Paused
            } else {
                EngineState::Idle
            };
            s.last_sync_duration_ms = elapsed;
            s.total_synced_ops += ops;
            s.conflict_count = conflicts;
            s.failed_items = failed_items;
            s.last_error = (!problems.is_empty()).then(|| problems.join("\n"));
        });

        tracing::info!(
            "sync pass done in {elapsed} ms: {ops} actions, {failed_items} failing, {conflicts} conflicts{}",
            if problems.is_empty() { String::new() } else { format!(", problems: {}", problems.join(" | ")) }
        );
        self.db.shrink_memory();

        match first_fatal {
            Some(err) => Err(err),
            None => Ok(all_stats),
        }
    }

    /// `sync_space`, retried once after the two failures that can be repaired on the spot:
    /// a token refused by the server (refreshed), and HTTP/3 breaking (back to TCP).
    async fn sync_space_with_recovery(
        &self,
        space: &SpaceSyncConfig,
        force_full: bool,
    ) -> Result<SpaceSyncStats> {
        let token = self.tokens.access_token().await.ok();
        let res = self.sync_space(space, force_full).await;
        let retry = match &res {
            Err(CoreError::Protocol(oc_protocol::ProtocolError::Unauthorized)) => match &token {
                Some(t) => self.tokens.refresh_rejected(t).await.is_ok(),
                None => false,
            },
            // A network error is retried once at once: pooled connections died with the
            // network change (or HTTP/3 was just given up), a new connection usually works.
            Err(CoreError::Protocol(oc_protocol::ProtocolError::Network(e))) => {
                tracing::warn!("network error, retrying the pass once: {e}");
                oc_protocol::disable_http3();
                self.update_snapshot(|s| s.http3_active = oc_protocol::http3_active());
                tokio::time::sleep(Duration::from_millis(500)).await;
                true
            }
            _ => false,
        };
        match (res, retry) {
            (_, true) => self.sync_space(space, force_full).await,
            (Err(CoreError::Protocol(oc_protocol::ProtocolError::Unauthorized)), false) => Err(
                CoreError::Vfs("Session expirée ou refusée par le serveur : reconnectez-vous".into()),
            ),
            (res, false) => res,
        }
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

        let local_scan = scan_local_tree(&space.local_path, &ignore)?;
        let local_tree = local_scan.entries;
        // Unreadable local paths: their content is unknown, never act on it.
        let local_unknown = LocalScan { entries: HashMap::new(), unreadable: local_scan.unreadable };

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
            // Nothing differs anywhere: a failure due for retry has nothing left to retry
            // (e.g. the file was deleted meanwhile). Dropping it stops the retry timer.
            for (path, (waiting, _)) in self.db.failures(&space.space_id)? {
                if !waiting {
                    self.db.clear_failure(&space.space_id, &path)?;
                }
            }
            return Ok(SpaceSyncStats {
                actions_executed: 0,
                propfind_requests: remote_scan.propfind_requests,
                skipped_unchanged: true,
                failed: 0,
                held_back: 0,
                blocked_deletes: 0,
            });
        }

        let mut remote_map: HashMap<String, DavItem> = if remote_scan.unchanged {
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

        // Remote names that cannot exist on this disk: reported once, never retried in a loop.
        let unusable: Vec<(String, String)> = remote_map
            .keys()
            .filter_map(|p| local_name_problem(p).map(|why| (p.clone(), why)))
            .collect();
        if !unusable.is_empty() {
            let known = self.db.failures(&space.space_id)?;
            for (path, why) in &unusable {
                remote_map.remove(path);
                if unusable.iter().any(|(other, _)| path.starts_with(&format!("{other}/"))) {
                    continue; // Reported through its parent.
                }
                let msg = format!("Non synchronisé : {why}");
                if !known.contains_key(path) {
                    self.activity
                        .push(ActivityKind::Error, &space.name, path.clone(), 0, msg.clone());
                }
                self.db.note_permanent_issue(&space.space_id, path, &msg)?;
            }
        }

        // Apply remote renames/moves locally before planning: download + delete would cost a
        // full transfer, lose local state and, for a case-only rename on Windows (`Report.pdf`
        // vs `report.pdf` are the same file), destroy the file.
        let mut local_tree = local_tree;
        let mut db_items = db_items;
        let mut case_rename_failed = false;
        if !remote_scan.unchanged {
            let mut applied_any = false;
            for _ in 0..8 {
                let renames = detect_remote_renames(&db_items, &local_tree, &remote_map);
                if renames.is_empty() {
                    break;
                }
                let mut applied = false;
                for (from, to) in renames {
                    match self.rename_local(space, &from, &to).await {
                        Ok(()) => applied = true,
                        Err(err) => {
                            case_rename_failed = true;
                            tracing::warn!("local rename {from} -> {to} failed: {err}");
                        }
                    }
                }
                if !applied {
                    break;
                }
                applied_any = true;
                local_tree = scan_local_tree(&space.local_path, &ignore)?.entries;
                db_items = self.db.get_all_items(&space.space_id)?;
            }
            if applied_any {
                tracing::info!("applied remote renames locally for space '{}'", space.name);
            }
            // Depth cap reached (or nothing could be applied): do not record ETags that would
            // hide the remaining renames until the next remote change.
            if !detect_remote_renames(&db_items, &local_tree, &remote_map).is_empty() {
                case_rename_failed = true;
            }
        }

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
                    // Not the remote ETag yet: children may still be unsynced (set after the pass).
                    etag: String::new(),
                    local_mtime: loc.mtime_unix,
                    local_size: 0,
                    local_sha1: None,
                    sync_state: "synced".into(),
                })?;
            } else if !loc.is_dir && !rem.is_dir && loc.size == rem.size {
                let full_p = space
                    .local_path
                    .join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
                // A cloud placeholder that is dehydrated or in sync holds the server content;
                // any other file must prove it by its checksum (same size is not same content).
                let in_sync_placeholder = backend.is_vfs()
                    && backend.classify_local_event(&space.local_path, rel).await.ok()
                        == Some(LocalChangeDecision::SkipInSync);
                let matches = if in_sync_placeholder {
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
            self.activity.push(ActivityKind::Error, &space.name, "", 0, msg);
        }
        // Forget failures about items that exist nowhere any more.
        if !remote_scan.unchanged {
            let unusable_paths: HashSet<&str> = unusable.iter().map(|(p, _)| p.as_str()).collect();
            self.db.prune_failures(&space.space_id, |p| {
                remote_map.contains_key(p)
                    || local_tree.contains_key(p)
                    || db_items.contains_key(p)
                    || unusable_paths.contains(p)
            })?;
        }

        // Nothing under an unreadable local path is touched (it is not "deleted", it is unknown).
        const UNREADABLE_MSG: &str = "Lecture locale impossible (accès refusé ?)";
        for (path, (_, msg)) in self.db.failures(&space.space_id)? {
            if msg == UNREADABLE_MSG && !local_unknown.unreadable.contains(&path) {
                self.db.clear_failure(&space.space_id, &path)?;
            }
        }
        let mut actions = actions;
        for u in &local_unknown.unreadable {
            self.db.note_permanent_issue(&space.space_id, u, UNREADABLE_MSG)?;
        }
        actions.retain(|a| {
            let from = match a {
                SyncAction::MoveRemote { from_rel_path, .. } => Some(from_rel_path.as_str()),
                _ => None,
            };
            !local_unknown.is_unknown(action_path(a)) && !from.is_some_and(|f| local_unknown.is_unknown(f))
        });

        // Items still waiting for their retry time are left alone this pass.
        let waiting: HashSet<String> = self
            .db
            .failures(&space.space_id)?
            .into_iter()
            .filter(|(_, (wait, _))| *wait)
            .map(|(p, _)| p)
            .collect();
        let (actions, held): (Vec<_>, Vec<_>) = actions
            .into_iter()
            .partition(|a| !waiting.contains(action_path(a)));
        let action_count = actions.len();
        // File <-> folder conflicts leave their subtree to the next pass: not complete yet.
        let deferred: Vec<String> = actions
            .iter()
            .filter_map(|a| match a {
                SyncAction::ResolveConflict { item, reason } if reason.starts_with("type") => {
                    Some(item.rel_path.clone())
                }
                _ => None,
            })
            .collect();

        let failed = self.execute_actions(space, backend, actions).await?;
        let failed_count = failed.len();
        let mut incomplete: Vec<String> = failed;
        incomplete.extend(deferred);
        incomplete.extend(held.iter().map(|a| action_path(a).to_string()));
        incomplete.extend(local_unknown.unreadable.iter().cloned());

        // A failing item that needed no action this pass is fine again.
        {
            let still: HashSet<&str> = incomplete.iter().map(String::as_str).collect();
            for (path, _) in self.db.failures(&space.space_id)? {
                if !still.contains(path.as_str()) && !unusable.iter().any(|(u, _)| *u == path) {
                    self.db.clear_failure(&space.space_id, &path)?;
                }
            }
        }

        // Record the ETags *observed by the scan*, never ETags re-read afterwards, which would
        // hide remote changes made by others during the pass. A directory ETag is only trusted
        // once everything under it went through; the root one once the whole pass did.
        if blocked_deletes.is_none() && !case_rename_failed && !remote_scan.unchanged {
            let mut untrusted: HashSet<&str> = HashSet::new();
            for p in &incomplete {
                let mut cur = p.as_str();
                untrusted.insert(cur);
                while let Some((parent, _)) = cur.rsplit_once('/') {
                    untrusted.insert(parent);
                    cur = parent;
                }
            }
            self.db.update_dir_etags(
                &space.space_id,
                remote_map
                    .values()
                    .filter(|r| r.is_dir && !r.etag.is_empty() && !untrusted.contains(r.rel_path.as_str()))
                    .map(|r| (r.rel_path.as_str(), r.etag.as_str())),
            )?;
            if incomplete.is_empty() && !remote_scan.root_etag.is_empty() {
                self.db
                    .set_space_root_etag(&space.space_id, &remote_scan.root_etag)?;
            }
        }

        Ok(SpaceSyncStats {
            actions_executed: action_count - failed_count,
            propfind_requests: remote_scan.propfind_requests,
            skipped_unchanged: false,
            failed: failed_count,
            held_back: held.len(),
            blocked_deletes: blocked_deletes.unwrap_or(0),
        })
    }

    /// Renames `from` to `to` on disk (two steps, as a case-only rename is a no-op on NTFS
    /// otherwise) and moves its SQLite subtree, without echoing the change to the server.
    async fn rename_local(&self, space: &SpaceSyncConfig, from: &str, to: &str) -> Result<()> {
        let resolve = |rel: &str| {
            space
                .local_path
                .join(rel.replace('/', std::path::MAIN_SEPARATOR_STR))
        };
        let src = resolve(from);
        let dst = resolve(to);
        let parent = dst.parent().unwrap_or(&space.local_path).to_path_buf();
        let tmp = parent.join(format!(".oc-rs-tmp.{}", uuid::Uuid::new_v4()));
        for p in [&src, &tmp, &dst] {
            self.echo.suppress(p);
        }
        tokio::fs::create_dir_all(&parent).await?;
        tokio::fs::rename(&src, &tmp).await?;
        if let Err(err) = tokio::fs::rename(&tmp, &dst).await {
            let _ = tokio::fs::rename(&tmp, &src).await;
            return Err(err.into());
        }
        self.db.rename_subtree(&space.space_id, from, to)?;
        self.activity.push(
            ActivityKind::Info,
            &space.name,
            to,
            0,
            format!("Renommé sur le serveur depuis {from}"),
        );
        Ok(())
    }

    /// Runs the actions in dependency order. An item that fails is recorded for a later
    /// retry (with backoff) and does not stop the others; only fatal errors (authentication,
    /// server unreachable, journal) abort the pass. Returns the paths that failed.
    async fn execute_actions(
        &self,
        space: &SpaceSyncConfig,
        backend: Arc<dyn SyncBackend>,
        actions: Vec<SyncAction>,
    ) -> Result<Vec<String>> {
        let failing = self.db.failures(&space.space_id)?;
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
        // Whatever built the list (full plan or watcher fast path): parents before children,
        // children deleted before their parent.
        dir_creates.sort_by_key(|a| path_depth(action_path(a)));
        deletes.sort_by_key(|a| std::cmp::Reverse(path_depth(action_path(a))));

        let mut failed = Vec::new();

        // Phase 0 and 1: remote MOVEs, then directories, sequentially.
        for a in moves.into_iter().chain(dir_creates) {
            let path = action_path(&a).to_string();
            let res = self.execute_single_action(space, &backend, a).await;
            self.settle(space, &failing, &mut failed, path, res)?;
        }
        // What lies under a move or folder that failed waits for the next pass (an upload to a
        // path the server never got would only fail or create a stray copy).
        let blocked: Vec<String> = failed.iter().map(|p| format!("{p}/")).collect();
        let (transfers, deferred): (Vec<_>, Vec<_>) = transfers.into_iter().partition(|a| {
            let p = action_path(a);
            !failed.iter().any(|f| f == p) && !blocked.iter().any(|b| p.starts_with(b.as_str()))
        });
        failed.extend(deferred.iter().map(|a| action_path(a).to_string()));

        // Phase 2: file transfers concurrently up to `max_concurrent_transfers`.
        let sem = Arc::new(Semaphore::new(
            self.config.performance.max_concurrent_transfers.max(1),
        ));
        let mut set = tokio::task::JoinSet::new();
        let mut task_paths = HashMap::new();
        let pending_transfers = transfers.len();
        self.update_snapshot(|s| s.active_transfers = pending_transfers);
        for a in transfers {
            let permit = sem.clone().acquire_owned().await.expect("semaphore closed");
            let path = action_path(&a).to_string();
            let sp = space.clone();
            let bk = backend.clone();
            let http = self.http.clone();
            let db = self.db.clone();
            let echo = self.echo.clone();
            let tokens = self.tokens.clone();
            let activity = self.activity.clone();
            let tus_thresh = self.config.performance.tus_threshold_bytes;
            let handle = set.spawn(async move {
                let _permit = permit;
                execute_action_detached(
                    &http, &db, &echo, &tokens, &activity, &sp, &bk, tus_thresh, a,
                )
                .await
            });
            task_paths.insert(handle.id(), path);
        }
        while let Some(joined) = set.join_next_with_id().await {
            let (path, res) = match joined {
                Ok((id, res)) => (task_paths.remove(&id).unwrap_or_default(), res),
                Err(err) => (
                    task_paths.remove(&err.id()).unwrap_or_default(),
                    Err(CoreError::Vfs(format!("transfer task failed: {err}"))),
                ),
            };
            let left = set.len();
            self.update_snapshot(|s| s.active_transfers = left);
            if let Err(fatal) = self.settle(space, &failing, &mut failed, path, res) {
                set.abort_all();
                while set.join_next().await.is_some() {}
                self.update_snapshot(|s| s.active_transfers = 0);
                return Err(fatal);
            }
        }

        // Phase 3: deletes, deepest first.
        for a in deletes {
            let path = action_path(&a).to_string();
            let res = self.execute_single_action(space, &backend, a).await;
            self.settle(space, &failing, &mut failed, path, res)?;
        }

        Ok(failed)
    }

    /// Books the outcome of one action: clears a previous failure, records a new one, or
    /// returns the error when it is fatal for the whole pass.
    fn settle(
        &self,
        space: &SpaceSyncConfig,
        failing: &HashMap<String, (bool, String)>,
        failed: &mut Vec<String>,
        path: String,
        res: Result<()>,
    ) -> Result<()> {
        match res {
            Ok(()) => {
                if failing.contains_key(&path) {
                    self.db.clear_failure(&space.space_id, &path)?;
                }
                Ok(())
            }
            Err(err) if err.is_fatal() => Err(err),
            Err(err) => {
                let msg = err.to_string();
                let tries = self
                    .db
                    .record_failure(&space.space_id, &path, &msg, err.is_transient())?;
                tracing::warn!("'{path}' failed (attempt {tries}): {msg}");
                self.activity
                    .push(ActivityKind::Error, &space.name, path.clone(), 0, msg);
                failed.push(path);
                Ok(())
            }
        }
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
        let backend = self
            .backends
            .get(&space.space_id)
            .cloned()
            .unwrap_or_else(|| Arc::new(LocalSyncBackend::new(self.echo.clone())));

        let mut actions = Vec::new();

        for ev in events {
            if crate::conflict::is_conflict_copy(&ev.rel_path) && ev.kind != CoalescedKind::Delete {
                continue; // Conflict copies stay on this device.
            }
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
                        // Same size and time as last synced: nothing new to send.
                        if existing.as_ref().is_some_and(|b| {
                            !b.is_dir && b.local_size == meta.size && b.local_mtime == meta.mtime_unix
                        }) {
                            continue;
                        }
                        let base_etag = existing.map(|b| b.etag);
                        actions.push(SyncAction::UploadFile {
                            rel_path: ev.rel_path,
                            baseline_etag: base_etag,
                        });
                    }
                }
                CoalescedKind::Delete => {
                    // Safe-save (Office...) puts the file back right after "deleting" it: only a
                    // path still absent now is a deletion.
                    if let Some(meta) = backend.local_meta(&space.local_path, &ev.rel_path).await? {
                        let existing = self.db.get_item(&space.space_id, &ev.rel_path)?;
                        if meta.is_dir {
                            if existing.is_none() {
                                actions.push(SyncAction::CreateRemoteDir { rel_path: ev.rel_path });
                            }
                        } else if backend
                            .classify_local_event(&space.local_path, &ev.rel_path)
                            .await?
                            != LocalChangeDecision::SkipInSync
                            && !existing.as_ref().is_some_and(|b| {
                                !b.is_dir && b.local_size == meta.size && b.local_mtime == meta.mtime_unix
                            })
                        {
                            actions.push(SyncAction::UploadFile {
                                rel_path: ev.rel_path,
                                baseline_etag: existing.map(|b| b.etag),
                            });
                        }
                        continue;
                    }
                    if self.db.get_item(&space.space_id, &ev.rel_path)?.is_some() {
                        actions.push(SyncAction::DeleteRemote {
                            rel_path: ev.rel_path,
                        });
                    }
                }
                CoalescedKind::Rename { from_rel_path } => {
                    if let Some(from) = self.db.get_item(&space.space_id, &from_rel_path)? {
                        let meta = backend.local_meta(&space.local_path, &ev.rel_path).await?;
                        // Edited and renamed within the same burst: move, then send the content.
                        let edited = meta.as_ref().is_some_and(|m| {
                            !m.is_dir && (m.size != from.local_size || m.mtime_unix != from.local_mtime)
                        });
                        actions.push(SyncAction::MoveRemote {
                            from_rel_path,
                            to_rel_path: ev.rel_path.clone(),
                        });
                        if edited {
                            actions.push(SyncAction::UploadFile {
                                rel_path: ev.rel_path,
                                baseline_etag: Some(from.etag),
                            });
                        }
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

        // Same mass-deletion guard as a full pass, counting everything under deleted folders.
        if actions.iter().any(|a| matches!(a, SyncAction::DeleteRemote { .. })) {
            let all = self.db.get_all_items(&space.space_id)?;
            // Each synced item counted once, even when a folder and its children are both in
            // the batch.
            let roots: Vec<String> = actions
                .iter()
                .filter_map(|a| match a {
                    SyncAction::DeleteRemote { rel_path } => Some(format!("{rel_path}/")),
                    _ => None,
                })
                .collect();
            let doomed = all
                .keys()
                .filter(|k| {
                    let k = format!("{k}/");
                    roots.iter().any(|r| k.starts_with(r.as_str()))
                })
                .count();
            // Counted over a sliding window too: a deletion spread over several batches is
            // still one mass deletion.
            let now = Instant::now();
            let recent = {
                let mut w = self.recent_live_deletes.lock().expect("deletes window poisoned");
                let w = w.entry(space.space_id.clone()).or_default();
                w.retain(|(t, _)| now.duration_since(*t) < Duration::from_secs(60));
                w.iter().map(|(_, n)| n).sum::<usize>()
            };
            let total = doomed + recent;
            // Many items, or a whole small space emptied at once.
            let whole_space = all.len() > 5 && total >= all.len() + recent;
            if (total > 25 && total * 5 >= all.len() + recent) || whole_space {
                actions.retain(|a| !matches!(a, SyncAction::DeleteRemote { .. }));
                let msg = format!(
                    "Sécurité anti-suppression massive : {doomed} suppressions distantes bloquées"
                );
                tracing::error!("{msg}");
                self.activity.push(ActivityKind::Error, &space.name, "", 0, msg.clone());
                self.update_snapshot(|s| s.last_error = Some(msg));
            } else {
                self.recent_live_deletes
                    .lock()
                    .expect("deletes window poisoned")
                    .entry(space.space_id.clone())
                    .or_default()
                    .push((now, doomed));
            }
        }

        if !actions.is_empty() {
            let count = actions.len();
            // No root ETag update here: re-reading it now would also mark as "seen" any
            // remote change made by others since the last scan. The next pass checks it.
            let failed = self.execute_actions(space, backend, actions).await?;
            let failed_items = self.db.failure_count().unwrap_or(0);
            self.update_snapshot(|s| {
                s.total_synced_ops += (count - failed.len()) as u64;
                s.failed_items = failed_items;
            });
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
        // While the server pushes its changes (SSE) and the watchers report local ones, the
        // full pass is only a safety net: one every `PUSHED_FULL_PASS` is enough.
        const PUSHED_FULL_PASS: Duration = Duration::from_secs(300);
        let mut sse_up = false;
        let mut last_full = tokio::time::Instant::now();

        loop {
            // Wake up for the earliest scheduled retry of a failed item (at least 1 s apart).
            // Paused: no retries either (checked again every minute).
            let retry_in = if self.is_paused() {
                None
            } else {
                let item_retry = self
                    .db
                    .next_retry_in_secs()
                    .ok()
                    .flatten()
                    .map(|s| Duration::from_secs(s.max(1)));
                let failed = self.failed_passes.load(std::sync::atomic::Ordering::Relaxed);
                let pass_retry = (1..=3).contains(&failed).then_some(Duration::from_secs(10));
                match (item_retry, pass_retry) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                }
            };
            tokio::select! {
                _ = tokio::time::sleep(retry_in.unwrap_or(Duration::MAX)), if retry_in.is_some() => {
                    let _ = self.sync_all_once(false).await;
                }
                _ = cancel.cancelled() => {
                    tracing::info!("sync engine shutting down");
                    // Receivers first, then the OS watchers: nothing can wait on a full
                    // channel while a watcher thread is being stopped.
                    drop(local_rx);
                    drop(_watchers);
                    return Ok(());
                }
                Ok(()) = sse_status_rx.changed() => {
                    let connected = *sse_status_rx.borrow();
                    sse_up = connected;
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

                    let only = (!target_spaces.is_empty()).then_some(target_spaces.as_slice());
                    let _ = self.sync_spaces(false, only).await;
                }
                Some((space_id, batch)) = local_rx.recv() => {
                    if batch.is_empty() {
                        // The watcher lost events: look at the whole space again.
                        if !self.is_paused() {
                            let _ = self.sync_spaces(false, Some(std::slice::from_ref(&space_id))).await;
                        }
                    } else if !self.is_paused() {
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
                    if !(sse_up && last_full.elapsed() < PUSHED_FULL_PASS) {
                        last_full = tokio::time::Instant::now();
                        let _ = self.sync_all_once(false).await;
                    }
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

/// One log line per action: what is done to which path.
fn describe_action(a: &SyncAction) -> String {
    match a {
        SyncAction::CreateLocalDir { rel_path, .. } => format!("create local folder '{rel_path}'"),
        SyncAction::CreateRemoteDir { rel_path } => format!("create remote folder '{rel_path}'"),
        SyncAction::MoveRemote { from_rel_path, to_rel_path } => {
            format!("move on server '{from_rel_path}' -> '{to_rel_path}'")
        }
        SyncAction::DownloadFile { item } => format!("download '{}' ({} bytes)", item.rel_path, item.size),
        SyncAction::UploadFile { rel_path, baseline_etag } => {
            format!("upload '{rel_path}'{}", if baseline_etag.is_some() { "" } else { " (new)" })
        }
        SyncAction::DeleteLocal { rel_path } => format!("delete local '{rel_path}'"),
        SyncAction::DeleteRemote { rel_path } => format!("delete on server '{rel_path}'"),
        SyncAction::ResolveConflict { item, reason } => format!("conflict on '{}': {reason}", item.rel_path),
    }
}

/// Live remote deletions of one space: (when, how many).
type DeleteWindow = Vec<(Instant, usize)>;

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
    tracing::info!("[{}] {}", space.name, describe_action(&action));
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
                // Set after the whole pass succeeds, so a failed child is retried.
                etag: String::new(),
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
            // The folder may already have existed with content from someone else (405): its
            // ETag re-read now is not "seen by a scan", so it is left empty to be looked into.
            let _ = etag;
            db.upsert_item(&SyncedItem {
                space_id: space.space_id.clone(),
                rel_path,
                is_dir: true,
                remote_id,
                etag: String::new(),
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

            match move_item(http, &token, &space.dav_url, &from_rel_path, &to_rel_path, false).await
            {
                Ok(()) => {
                    db.rename_subtree(&space.space_id, &from_rel_path, &to_rel_path)?;
                    if let Ok(info) = propfind(http, &token, &space.dav_url, &to_rel_path, 0).await
                    {
                        if let Some(remote_item) = info.into_iter().next() {
                            if let Ok(Some(mut existing)) =
                                db.get_item(&space.space_id, &to_rel_path)
                            {
                                // Keep the baseline ETag of a file (OpenCloud keeps it on MOVE):
                                // a change made by someone else meanwhile then still shows up.
                                // A folder is looked into again by the next scan.
                                if existing.is_dir {
                                    existing.etag = String::new();
                                }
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
            // The local file may only be replaced if it is still the one last synced.
            let local_baseline = db
                .get_item(&space.space_id, &item.rel_path)?
                .filter(|b| !b.is_dir)
                .map(|b| (b.local_size, b.local_mtime));
            let (sha1, mtime) = backend
                .download_item(http, &token, &space.dav_url, &space.local_path, &item, local_baseline)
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
            let modified_before = meta.modified().ok();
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
                    baseline_etag.as_deref(),
                    oc_protocol::tus::MAX_CHUNK,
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
                Ok(up) => {
                    // Keep the file id: it identifies the file across renames and moves.
                    let known_id = up.file_id.or_else(|| {
                        db.get_item(&space.space_id, &rel_path)
                            .ok()
                            .flatten()
                            .map(|b| b.remote_id)
                            .filter(|id| !id.is_empty())
                    });
                    let (etag, remote_id) = match (up.etag, known_id) {
                        (Some(e), Some(id)) => (e, id),
                        (etag, id) => {
                            let info = propfind(http, &token, &space.dav_url, &rel_path, 0)
                                .await
                                .ok()
                                .and_then(|v| v.into_iter().next());
                            (
                                etag.or_else(|| info.as_ref().map(|i| i.etag.clone())).unwrap_or_default(),
                                id.or_else(|| info.map(|i| i.remote_id)).unwrap_or_default(),
                            )
                        }
                    };
                    let rel_copy = rel_path.clone();
                    // Edited while it was being sent (as the official client checks): what the
                    // server got may mix both versions. The baseline keeps the state read before
                    // the upload, so the next pass sends the file again, with no conflict.
                    let after = tokio::fs::metadata(&full_path).await.ok();
                    let changed_meanwhile = after
                        .map(|m| m.len() != size || m.modified().ok() != modified_before)
                        .unwrap_or(true);
                    if !changed_meanwhile {
                        let _ = backend
                            .mark_in_sync(&space.local_path, &space.space_id, &remote_id, &rel_copy)
                            .await;
                    }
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
                    if changed_meanwhile {
                        return Err(crate::CoreError::Retry(format!(
                            "modifié pendant l'envoi, renvoyé au prochain passage : {rel_copy}"
                        )));
                    }
                    activity.push(
                        ActivityKind::Upload,
                        &space.name,
                        rel_copy,
                        size,
                        "Envoyé",
                    );
                }
                Err(oc_protocol::ProtocolError::HttpStatus { status: 403, .. })
                    if baseline_etag.is_none() =>
                {
                    return Err(CoreError::Vfs(
                        "Envoi refusé par le serveur : dossier en lecture seule pour vous".into(),
                    ));
                }
                Err(err @ (oc_protocol::ProtocolError::PreconditionFailed { .. }
                | oc_protocol::ProtocolError::HttpStatus { status: 403, .. })) => {
                    // Changed on the server meanwhile (412), or read-only for this user (403):
                    // keep the local version aside as a conflict copy and restore the server one.
                    let reason = if matches!(err, oc_protocol::ProtocolError::PreconditionFailed { .. }) {
                        "modifié sur le serveur pendant l'envoi"
                    } else {
                        "fichier en lecture seule sur le serveur"
                    };
                    let remote_items = propfind(http, &token, &space.dav_url, &rel_path, 0).await?;
                    if let Some(remote_item) = remote_items.into_iter().next() {
                        // The server already holds exactly this content (sent by an earlier run
                        // stopped before it could record it, or by another device): no conflict,
                        // only the baseline to update, as the official client does.
                        let same = remote_item.size == size
                            && remote_item.sha1.as_deref().is_some_and(|r| r.eq_ignore_ascii_case(&sha1));
                        if same {
                            let _ = backend
                                .mark_in_sync(&space.local_path, &space.space_id, &remote_item.remote_id, &rel_path)
                                .await;
                            db.upsert_item(&SyncedItem {
                                space_id: space.space_id.clone(),
                                rel_path,
                                is_dir: false,
                                remote_id: remote_item.remote_id,
                                etag: remote_item.etag,
                                local_mtime: mtime,
                                local_size: size,
                                local_sha1: Some(sha1),
                                sync_state: "synced".into(),
                            })?;
                            return Ok(());
                        }
                        preserve_local_conflict(
                            db,
                            echo,
                            &space.space_id,
                            &space.local_path,
                            &rel_path,
                            reason,
                        )
                        .await?;
                        activity.push(ActivityKind::Conflict, &space.name, rel_path.clone(), 0, reason);
                        let (dl_sha1, dl_mtime) = backend
                            .download_item(
                                http,
                                &token,
                                &space.dav_url,
                                &space.local_path,
                                &remote_item,
                                None,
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
            let base = db.get_item(&space.space_id, &rel_path)?;
            let now = backend.local_meta(&space.local_path, &rel_path).await?;
            let target = space.local_path.join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
            match (&base, &now) {
                // Edited since the scan: keep it, the next pass sends it back to the server.
                (Some(b), Some(m))
                    if !m.is_dir && (m.size != b.local_size || m.mtime_unix != b.local_mtime) =>
                {
                    db.delete_subtree(&space.space_id, &rel_path)?;
                    return Ok(());
                }
                // Synced children are deleted before their folder; anything left (ignored or
                // new files) is local data: keep the folder, it will be recreated remotely.
                (_, Some(m))
                    if m.is_dir
                        && std::fs::read_dir(&target).map(|mut d| d.next().is_some()).unwrap_or(false) =>
                {
                    db.delete_subtree(&space.space_id, &rel_path)?;
                    activity.push(
                        ActivityKind::Info,
                        &space.name,
                        rel_path,
                        0,
                        "Dossier supprimé sur le serveur, conservé : il contient des fichiers non synchronisés",
                    );
                    return Ok(());
                }
                _ => {}
            }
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
            // OpenCloud ignores `If-Match` on DELETE: check the file was not changed by
            // someone else since the scan, so that a newer version is never deleted.
            let base = db.get_item(&space.space_id, &rel_path)?;
            if base.as_ref().is_some_and(|b| b.is_dir)
                && !remote_subtree_is_baseline(http, db, &token, space, &rel_path).await?
            {
                // Someone added or changed something in this folder: never delete it remotely.
                return Err(oc_protocol::ProtocolError::PreconditionFailed { etag: None }.into());
            }
            if let Some(b) = base.as_ref().filter(|b| !b.is_dir && !b.etag.is_empty()) {
                match propfind(http, &token, &space.dav_url, &rel_path, 0).await {
                    Ok(v) => {
                        if let Some(now) = v.first() {
                            if now.etag != b.etag {
                                return Err(oc_protocol::ProtocolError::PreconditionFailed {
                                    etag: Some(now.etag.clone()),
                                }
                                .into());
                            }
                        }
                    }
                    Err(oc_protocol::ProtocolError::NotFound(_)) => {}
                    Err(e) => return Err(e.into()),
                }
            }
            match delete(http, &token, &space.dav_url, &rel_path).await {
                Ok(()) => {}
                Err(oc_protocol::ProtocolError::HttpStatus { status: 403, .. }) => {
                    // Not allowed to delete: forget the baseline so that the next pass brings
                    // the item back instead of leaving the two sides apart, and make that pass
                    // look into its folders again (their ETag did not change on the server).
                    db.delete_subtree(&space.space_id, &rel_path)?;
                    let mut ancestors = Vec::new();
                    let mut cur = rel_path.as_str();
                    while let Some((parent, _)) = cur.rsplit_once('/') {
                        ancestors.push((parent, ""));
                        cur = parent;
                    }
                    db.update_dir_etags(&space.space_id, ancestors)?;
                    db.set_space_root_etag(&space.space_id, "")?;
                    return Err(CoreError::Vfs(
                        "Suppression refusée par le serveur (droits insuffisants) : élément restauré".into(),
                    ));
                }
                Err(e) => return Err(e.into()),
            }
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
            if item.is_dir {
                // Local file vs remote folder: the file is kept aside, the folder comes down.
                backend.ensure_dir(&space.local_path, &item.rel_path).await?;
                db.delete_subtree(&space.space_id, &item.rel_path)?;
                db.upsert_item(&SyncedItem {
                    space_id: space.space_id.clone(),
                    rel_path: item.rel_path,
                    is_dir: true,
                    remote_id: item.remote_id,
                    etag: String::new(),
                    local_mtime: 0,
                    local_size: 0,
                    local_sha1: None,
                    sync_state: "synced".into(),
                })?;
                activity.push(ActivityKind::Conflict, &space.name, rel_copy, 0, reason);
                return Ok(());
            }
            // Local folder vs remote file: the folder was moved aside as a whole.
            db.delete_subtree(&space.space_id, &item.rel_path)?;
            let (sha1, mtime) = backend
                .download_item(http, &token, &space.dav_url, &space.local_path, &item, None)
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

/// True when everything under a remote folder is known to the baseline with the same ETag,
/// i.e. deleting the folder destroys nothing the user has not seen.
async fn remote_subtree_is_baseline(
    http: &reqwest::Client,
    db: &SyncDb,
    token: &str,
    space: &SpaceSyncConfig,
    rel_path: &str,
) -> Result<bool> {
    let mut todo = vec![rel_path.to_string()];
    while let Some(dir) = todo.pop() {
        let items = match propfind(http, token, &space.dav_url, &dir, 1).await {
            Ok(v) => v,
            Err(oc_protocol::ProtocolError::NotFound(_)) => continue,
            Err(e) => return Err(e.into()),
        };
        for it in items.into_iter().filter(|i| i.rel_path != dir) {
            match db.get_item(&space.space_id, &it.rel_path)? {
                // Same folder ETag as the baseline: OpenCloud propagates ETags upwards, so
                // nothing under it changed.
                Some(b) if it.is_dir && b.is_dir && !b.etag.is_empty() && b.etag == it.etag => {}
                Some(b) if it.is_dir && b.is_dir => todo.push(it.rel_path),
                Some(b) if !it.is_dir && !b.is_dir && b.etag == it.etag => {}
                _ => return Ok(false),
            }
        }
    }
    Ok(true)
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
