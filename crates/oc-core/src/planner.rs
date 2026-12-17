use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;

use oc_protocol::webdav::{propfind, sha1_file, DavItem};
use tokio::sync::Semaphore;

use crate::db::SyncedItem;
use crate::ignore::IgnoreRules;
use crate::Result;

#[derive(Debug, Clone)]
pub struct LocalEntry {
    pub rel_path: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime_unix: i64,
}

#[derive(Debug, Clone)]
pub enum SyncAction {
    CreateLocalDir { rel_path: String, item: DavItem },
    CreateRemoteDir { rel_path: String },
    MoveRemote { from_rel_path: String, to_rel_path: String },
    DownloadFile { item: DavItem },
    UploadFile { rel_path: String, baseline_etag: Option<String> },
    DeleteLocal { rel_path: String },
    DeleteRemote { rel_path: String },
    ResolveConflict { item: DavItem, reason: String },
}

#[derive(Debug, Clone)]
pub struct RemoteScanResult {
    pub unchanged: bool,
    pub root_etag: String,
    pub items: HashMap<String, DavItem>,
    pub propfind_requests: usize,
}

/// Performs an ETag-guided targeted WebDAV tree walk.
/// - Checks root `Depth: 0` first; if root ETag matches `cached_root_etag` and `!force_full`, returns immediately.
/// - Otherwise descends ONLY into subdirectories whose ETag differs from `db_items`.
pub async fn scan_remote_targeted(
    http: &reqwest::Client,
    token: &str,
    space_dav_url: &str,
    cached_root_etag: Option<&str>,
    db_items: &HashMap<String, SyncedItem>,
    max_concurrency: usize,
    force_full: bool,
) -> Result<RemoteScanResult> {
    let root_items = propfind(http, token, space_dav_url, "", 0).await?;
    let mut propfind_requests = 1usize;

    let root_etag = root_items
        .first()
        .map(|i| i.etag.clone())
        .unwrap_or_default();

    if !force_full {
        if let Some(cached) = cached_root_etag {
            if !root_etag.is_empty() && cached == root_etag && !db_items.is_empty() {
                return Ok(RemoteScanResult {
                    unchanged: true,
                    root_etag,
                    items: HashMap::new(),
                    propfind_requests,
                });
            }
        }
    }

    let mut result_items: HashMap<String, DavItem> = HashMap::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    queue.push_back(String::new());

    let sem = Arc::new(Semaphore::new(max_concurrency.max(1)));

    while !queue.is_empty() {
        let batch: Vec<String> = queue.drain(..).collect();
        let mut handles = Vec::with_capacity(batch.len());

        for dir_path in batch {
            let http = http.clone();
            let tok = token.to_string();
            let dav = space_dav_url.to_string();
            let permit = sem.clone().acquire_owned().await.expect("semaphore closed");
            handles.push(tokio::spawn(async move {
                let _permit = permit;
                let res = propfind(&http, &tok, &dav, &dir_path, 1).await;
                (dir_path, res)
            }));
        }

        for h in handles {
            let (dir_path, res) = h.await.expect("propfind task panicked");
            propfind_requests += 1;
            let entries = res?;

            for entry in entries {
                if entry.rel_path == dir_path {
                    continue;
                }
                if entry.is_dir {
                    let cached_unchanged = !force_full
                        && db_items
                            .get(&entry.rel_path)
                            .is_some_and(|db| db.is_dir && !entry.etag.is_empty() && db.etag == entry.etag);

                    if cached_unchanged {
                        // Reuse cached subtree entries from SQLite without issuing any PROPFIND!
                        let prefix = format!("{}/", entry.rel_path);
                        for (k, db_it) in db_items {
                            if k.starts_with(&prefix) {
                                result_items.insert(
                                    k.clone(),
                                    DavItem {
                                        rel_path: db_it.rel_path.clone(),
                                        is_dir: db_it.is_dir,
                                        etag: db_it.etag.clone(),
                                        size: db_it.local_size,
                                        mtime_unix: db_it.local_mtime,
                                        remote_id: db_it.remote_id.clone(),
                                        sha1: db_it.local_sha1.clone(),
                                        permissions: String::new(),
                                    },
                                );
                            }
                        }
                    } else {
                        queue.push_back(entry.rel_path.clone());
                    }
                }
                result_items.insert(entry.rel_path.clone(), entry);
            }
        }
    }

    Ok(RemoteScanResult {
        unchanged: false,
        root_etag,
        items: result_items,
        propfind_requests,
    })
}

/// Scans the local directory tree synchronously (fast metadata-only walk) respecting `IgnoreRules`.
pub fn scan_local_tree(root: &Path, ignore: &IgnoreRules) -> Result<HashMap<String, LocalEntry>> {
    let mut out = HashMap::new();
    if !root.exists() {
        return Ok(out);
    }

    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = match std::fs::read_dir(&dir) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };

        for entry_res in rd {
            let entry = entry_res?;
            let path = entry.path();
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            let rel_path = rel.to_string_lossy().replace('\\', "/");
            if rel_path.is_empty() || ignore.is_ignored(&rel_path) {
                continue;
            }

            let meta = entry.metadata()?;
            let is_dir = meta.is_dir();
            let mtime_unix = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);

            out.insert(
                rel_path.clone(),
                LocalEntry {
                    rel_path,
                    is_dir,
                    size: if is_dir { 0 } else { meta.len() },
                    mtime_unix,
                },
            );

            if is_dir {
                stack.push(path);
            }
        }
    }

    Ok(out)
}

/// Computes a topologically ordered list of `SyncAction`s using 3-way reconciliation
/// (SQLite baseline vs local filesystem vs remote WebDAV).
pub async fn plan_3way(
    root: &Path,
    baseline: &HashMap<String, SyncedItem>,
    local: &HashMap<String, LocalEntry>,
    remote: &HashMap<String, DavItem>,
) -> Result<Vec<SyncAction>> {
    let mut all_paths = BTreeSet::new();
    for k in baseline.keys() {
        all_paths.insert(k.clone());
    }
    for k in local.keys() {
        all_paths.insert(k.clone());
    }
    for k in remote.keys() {
        all_paths.insert(k.clone());
    }

    let mut create_dirs = Vec::new();
    let mut transfers = Vec::new();
    let mut deletes = Vec::new();

    for rel_path in all_paths {
        let base = baseline.get(&rel_path);
        let loc = local.get(&rel_path);
        let rem = remote.get(&rel_path);

        match (base, loc, rem) {
            // New on remote only
            (None, None, Some(r)) => {
                if r.is_dir {
                    create_dirs.push(SyncAction::CreateLocalDir {
                        rel_path,
                        item: r.clone(),
                    });
                } else {
                    transfers.push(SyncAction::DownloadFile { item: r.clone() });
                }
            }
            // New on local only
            (None, Some(l), None) => {
                if l.is_dir {
                    create_dirs.push(SyncAction::CreateRemoteDir { rel_path });
                } else {
                    transfers.push(SyncAction::UploadFile {
                        rel_path,
                        baseline_etag: None,
                    });
                }
            }
            // New on both sides (never synced before)
            (None, Some(l), Some(r)) => {
                if l.is_dir && r.is_dir {
                    // Both dirs exist: caller will record baseline.
                } else if !l.is_dir && !r.is_dir {
                    let same = is_same_content(root, &rel_path, l, r).await;
                    if !same {
                        transfers.push(SyncAction::ResolveConflict {
                            item: r.clone(),
                            reason: "created on both local and remote".to_string(),
                        });
                    }
                } else {
                    transfers.push(SyncAction::ResolveConflict {
                        item: r.clone(),
                        reason: "type mismatch (dir vs file)".to_string(),
                    });
                }
            }
            // Synced previously, now present on both
            (Some(b), Some(l), Some(r)) => {
                if l.is_dir && r.is_dir {
                    continue;
                }
                if l.is_dir != r.is_dir {
                    transfers.push(SyncAction::ResolveConflict {
                        item: r.clone(),
                        reason: "type changed".to_string(),
                    });
                    continue;
                }

                let local_changed = l.size != b.local_size || l.mtime_unix != b.local_mtime;
                let remote_changed = !r.etag.is_empty() && r.etag != b.etag;

                match (local_changed, remote_changed) {
                    (false, false) => {}
                    (false, true) => {
                        transfers.push(SyncAction::DownloadFile { item: r.clone() });
                    }
                    (true, false) => {
                        transfers.push(SyncAction::UploadFile {
                            rel_path,
                            baseline_etag: Some(b.etag.clone()),
                        });
                    }
                    (true, true) => {
                        let same = is_same_content(root, &rel_path, l, r).await;
                        if !same {
                            transfers.push(SyncAction::ResolveConflict {
                                item: r.clone(),
                                reason: "modified on both local and remote".to_string(),
                            });
                        }
                    }
                }
            }
            // Deleted remotely
            (Some(b), Some(l), None) => {
                let local_changed = !l.is_dir && (l.size != b.local_size || l.mtime_unix != b.local_mtime);
                if local_changed {
                    // Preserve locally modified file by re-uploading.
                    transfers.push(SyncAction::UploadFile {
                        rel_path,
                        baseline_etag: None,
                    });
                } else {
                    deletes.push(SyncAction::DeleteLocal { rel_path });
                }
            }
            // Deleted locally
            (Some(b), None, Some(r)) => {
                let remote_changed = !r.is_dir && !r.etag.is_empty() && r.etag != b.etag;
                if remote_changed {
                    // Remote was updated after local delete -> download remote version.
                    transfers.push(SyncAction::DownloadFile { item: r.clone() });
                } else {
                    deletes.push(SyncAction::DeleteRemote { rel_path });
                }
            }
            // Deleted on both sides (stale DB row)
            (Some(_), None, None) => {
                deletes.push(SyncAction::DeleteLocal { rel_path });
            }
            (None, None, None) => {}
        }
    }

    // Topological sort:
    // 1. Create directories shallowest-first
    create_dirs.sort_by_key(|a| path_depth(action_path(a)));
    // 2. Deletes deepest-first (children before parents)
    deletes.sort_by_key(|a| std::cmp::Reverse(path_depth(action_path(a))));

    let mut ordered = Vec::with_capacity(create_dirs.len() + transfers.len() + deletes.len());
    ordered.extend(create_dirs);
    ordered.extend(transfers);
    ordered.extend(deletes);
    Ok(ordered)
}

async fn is_same_content(root: &Path, rel_path: &str, l: &LocalEntry, r: &DavItem) -> bool {
    if l.size != r.size {
        return false;
    }
    if let Some(remote_sha1) = &r.sha1 {
        let full = root.join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
        if let Ok(local_sha1) = sha1_file(&full).await {
            return local_sha1.eq_ignore_ascii_case(remote_sha1);
        }
    }
    false
}

fn path_depth(p: &str) -> usize {
    if p.is_empty() {
        0
    } else {
        p.split('/').count()
    }
}

pub fn action_path(a: &SyncAction) -> &str {
    match a {
        SyncAction::CreateLocalDir { rel_path, .. }
        | SyncAction::CreateRemoteDir { rel_path }
        | SyncAction::MoveRemote {
            to_rel_path: rel_path,
            ..
        }
        | SyncAction::UploadFile { rel_path, .. }
        | SyncAction::DeleteLocal { rel_path }
        | SyncAction::DeleteRemote { rel_path } => rel_path,
        SyncAction::DownloadFile { item } | SyncAction::ResolveConflict { item, .. } => {
            &item.rel_path
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn planner_orders_dirs_then_transfers_then_deletes() {
        let tmp = tempfile::tempdir().unwrap();
        let baseline = HashMap::from([
            (
                "old/sub/a.txt".into(),
                SyncedItem {
                    space_id: "sp".into(),
                    rel_path: "old/sub/a.txt".into(),
                    is_dir: false,
                    remote_id: "1".into(),
                    etag: "e1".into(),
                    local_mtime: 10,
                    local_size: 5,
                    local_sha1: None,
                    sync_state: "synced".into(),
                },
            ),
            (
                "old/sub".into(),
                SyncedItem {
                    space_id: "sp".into(),
                    rel_path: "old/sub".into(),
                    is_dir: true,
                    remote_id: "2".into(),
                    etag: "e2".into(),
                    local_mtime: 10,
                    local_size: 0,
                    local_sha1: None,
                    sync_state: "synced".into(),
                },
            ),
        ]);

        let local = HashMap::from([
            (
                "new/deep".into(),
                LocalEntry {
                    rel_path: "new/deep".into(),
                    is_dir: true,
                    size: 0,
                    mtime_unix: 10,
                },
            ),
            (
                "new".into(),
                LocalEntry {
                    rel_path: "new".into(),
                    is_dir: true,
                    size: 0,
                    mtime_unix: 10,
                },
            ),
        ]);

        let remote = HashMap::new();
        let actions = plan_3way(tmp.path(), &baseline, &local, &remote)
            .await
            .unwrap();

        assert_eq!(actions.len(), 4);
        assert!(matches!(&actions[0], SyncAction::CreateRemoteDir { rel_path } if rel_path == "new"));
        assert!(matches!(&actions[1], SyncAction::CreateRemoteDir { rel_path } if rel_path == "new/deep"));
        assert!(matches!(&actions[2], SyncAction::DeleteLocal { rel_path } if rel_path == "old/sub/a.txt"));
        assert!(matches!(&actions[3], SyncAction::DeleteLocal { rel_path } if rel_path == "old/sub"));
    }
}
