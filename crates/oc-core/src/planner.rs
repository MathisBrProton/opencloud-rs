use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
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

    // Sorted once: the subtree of an unchanged folder is then a contiguous range, found by
    // binary search instead of a walk over the whole journal for every such folder.
    let mut sorted_paths: Vec<&String> = db_items.keys().collect();
    sorted_paths.sort_unstable();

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
                        let (lo, hi) = (format!("{}/", entry.rel_path), format!("{}0", entry.rel_path));
                        let start = sorted_paths.partition_point(|k| k.as_str() < lo.as_str());
                        let end = sorted_paths.partition_point(|k| k.as_str() < hi.as_str());
                        for k in &sorted_paths[start..end] {
                            let db_it = &db_items[*k];
                            {
                                result_items.insert(
                                    (*k).clone(),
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

/// Result of a local scan. `unreadable` lists paths that could not be read (access denied,
/// file vanished mid-scan...): their content is unknown, so nothing may be deleted because of
/// them being "missing".
#[derive(Debug, Default)]
pub struct LocalScan {
    pub entries: HashMap<String, LocalEntry>,
    pub unreadable: Vec<String>,
}

impl LocalScan {
    /// True when `rel` is, or is inside, a path that could not be read.
    pub fn is_unknown(&self, rel: &str) -> bool {
        self.unreadable
            .iter()
            .any(|u| rel == u || rel.starts_with(&format!("{u}/")))
    }
}

/// Scans the local directory tree synchronously (fast metadata-only walk) respecting
/// `IgnoreRules`. Symbolic links and junctions are skipped (never followed): following them
/// could loop or leave the sync root.
pub fn scan_local_tree(root: &Path, ignore: &IgnoreRules) -> Result<LocalScan> {
    let mut out = LocalScan::default();
    if !root.exists() {
        return Ok(out);
    }
    // The root itself must be readable, otherwise everything would look deleted.
    std::fs::read_dir(root)?;

    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rel_of = |p: &Path| {
            p.strip_prefix(root)
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default()
        };
        let rd = match std::fs::read_dir(&dir) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                tracing::warn!("cannot read {}: {e}", dir.display());
                out.unreadable.push(rel_of(&dir));
                continue;
            }
        };

        for entry_res in rd {
            let Ok(entry) = entry_res else {
                out.unreadable.push(rel_of(&dir));
                break;
            };
            let path = entry.path();
            let rel_path = rel_of(&path);
            if rel_path.is_empty() || ignore.is_ignored(&rel_path) {
                continue;
            }

            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    tracing::warn!("cannot stat {}: {e}", path.display());
                    out.unreadable.push(rel_path);
                    continue;
                }
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let is_dir = meta.is_dir();
            let mtime_unix = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);

            out.entries.insert(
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

/// The local filesystem ignores case (NTFS, APFS by default) while the server does not.
pub const CASE_INSENSITIVE_FS: bool = cfg!(any(windows, target_os = "macos"));

/// Why a remote path cannot exist on this machine's disk (Windows naming rules), if so.
pub fn local_name_problem(rel: &str) -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
        "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    for seg in rel.split('/') {
        if let Some(c) = seg.chars().find(|c| (*c as u32) < 32 || "\\:*?\"<>|".contains(*c)) {
            return Some(format!("caractère « {} » interdit sous Windows", c.escape_default()));
        }
        if seg.ends_with('.') || seg.ends_with(' ') {
            return Some("nom terminé par un point ou une espace, interdit sous Windows".into());
        }
        let stem = seg.split('.').next().unwrap_or(seg).trim_end();
        if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem)) {
            return Some(format!("nom réservé par Windows ({stem})"));
        }
        if seg.chars().count() > 255 {
            return Some("nom de plus de 255 caractères".into());
        }
    }
    None
}

/// Finds remote renames that only change the case of a synced item (`Docs` -> `docs`).
/// Returns `(from, to)` pairs, shallowest first, without pairs nested under another pair
/// (renaming the parent moves its children; their own case changes show up on the next pass).
fn detect_remote_case_renames(
    baseline: &HashMap<String, SyncedItem>,
    local: &HashMap<String, LocalEntry>,
    remote: &HashMap<String, DavItem>,
) -> Vec<(String, String)> {
    if !CASE_INSENSITIVE_FS {
        return Vec::new();
    }
    let new_side: HashMap<&str, bool> = remote.values().map(|r| (r.rel_path.as_str(), r.is_dir)).collect();
    case_renames(baseline, &|p| local.contains_key(p), &new_side)
}

/// Same as [`detect_remote_case_renames`] for a case-only rename done locally
/// (e.g. while the client was not running): the old name is still on the server.
fn detect_local_case_renames(
    baseline: &HashMap<String, SyncedItem>,
    local: &HashMap<String, LocalEntry>,
    remote: &HashMap<String, DavItem>,
) -> Vec<(String, String)> {
    if !CASE_INSENSITIVE_FS {
        return Vec::new();
    }
    let new_side: HashMap<&str, bool> = local.values().map(|l| (l.rel_path.as_str(), l.is_dir)).collect();
    case_renames(baseline, &|p| remote.contains_key(p), &new_side)
}

/// A synced item still present on `old_side` but gone from `new_side`, where `new_side` holds
/// exactly one unknown name differing only by case, was renamed on the `new_side`.
fn case_renames(
    baseline: &HashMap<String, SyncedItem>,
    old_side: &dyn Fn(&str) -> bool,
    new_side: &HashMap<&str, bool>,
) -> Vec<(String, String)> {
    let mut new_by_lower: HashMap<String, Vec<(&str, bool)>> = HashMap::new();
    for (path, is_dir) in new_side {
        new_by_lower.entry(path.to_lowercase()).or_default().push((path, *is_dir));
    }

    let mut candidates: Vec<&SyncedItem> = baseline
        .values()
        .filter(|b| old_side(&b.rel_path) && !new_side.contains_key(b.rel_path.as_str()))
        .collect();
    candidates.sort_by(|a, b| {
        path_depth(&a.rel_path)
            .cmp(&path_depth(&b.rel_path))
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });

    let mut out: Vec<(String, String)> = Vec::new();
    for b in candidates {
        let nested = out
            .iter()
            .any(|(from, _)| b.rel_path.starts_with(&format!("{from}/")));
        if nested {
            continue;
        }
        let Some(matches) = new_by_lower.get(&b.rel_path.to_lowercase()) else {
            continue;
        };
        let [(target, target_is_dir)] = matches.as_slice() else {
            continue; // Ambiguous (several names differ only by case): leave it alone.
        };
        if *target_is_dir == b.is_dir && !baseline.contains_key(*target) && !old_side(target) {
            out.push((b.rel_path.clone(), (*target).to_string()));
        }
    }
    out
}

/// Keeps the shallowest pairs: a pair inside an already kept source moves with it.
fn shallowest_first(mut pairs: Vec<(String, String)>) -> Vec<(String, String)> {
    pairs.sort_by(|a, b| path_depth(&a.0).cmp(&path_depth(&b.0)).then_with(|| a.0.cmp(&b.0)));
    let mut out: Vec<(String, String)> = Vec::new();
    for (from, to) in pairs {
        let nested = out.iter().any(|(f, t)| {
            from.starts_with(&format!("{f}/")) || to.starts_with(&format!("{t}/")) || *f == from || *t == to
        });
        if !nested {
            out.push((from, to));
        }
    }
    out
}

/// Renames done on the server since the last pass, found by file id (any name change,
/// including a move to another folder, and case-only renames). Applying them locally keeps
/// the files instead of deleting and downloading them again.
pub fn detect_remote_renames(
    baseline: &HashMap<String, SyncedItem>,
    local: &HashMap<String, LocalEntry>,
    remote: &HashMap<String, DavItem>,
) -> Vec<(String, String)> {
    let mut pairs = detect_remote_case_renames(baseline, local, remote);
    let local_lower: HashSet<String> = local.keys().map(|k| k.to_lowercase()).collect();
    let mut by_id: HashMap<&str, Vec<&DavItem>> = HashMap::new();
    for r in remote.values().filter(|r| !r.remote_id.is_empty()) {
        by_id.entry(r.remote_id.as_str()).or_default().push(r);
    }
    for b in baseline.values() {
        if b.remote_id.is_empty() || remote.contains_key(&b.rel_path) {
            continue;
        }
        let Some(l) = local.get(&b.rel_path) else { continue };
        let Some([r]) = by_id.get(b.remote_id.as_str()).map(|v| v.as_slice()) else { continue };
        let free_locally = if CASE_INSENSITIVE_FS {
            r.rel_path.to_lowercase() == b.rel_path.to_lowercase()
                || !local_lower.contains(&r.rel_path.to_lowercase())
        } else {
            !local.contains_key(&r.rel_path)
        };
        if r.is_dir == b.is_dir
            && l.is_dir == b.is_dir
            && !baseline.contains_key(&r.rel_path)
            && free_locally
            && !pairs.iter().any(|(f, _)| *f == b.rel_path)
        {
            pairs.push((b.rel_path.clone(), r.rel_path.clone()));
        }
    }
    shallowest_first(pairs)
}

/// Renames done locally while no watcher saw them (client stopped), found by content: a
/// synced item gone from the disk and exactly one new item with the same size and modification
/// time (and SHA-1 when known); a folder matches when all its synced files are found under the
/// new name. They become a server MOVE, which keeps history, shares and links.
pub async fn detect_local_renames(
    root: &Path,
    baseline: &HashMap<String, SyncedItem>,
    local: &HashMap<String, LocalEntry>,
    remote: &HashMap<String, DavItem>,
) -> Vec<(String, String)> {
    let mut pairs = detect_local_case_renames(baseline, local, remote);
    let is_new = |p: &str| !baseline.contains_key(p) && !remote.contains_key(p);
    let gone: Vec<&SyncedItem> = baseline
        .values()
        .filter(|b| !local.contains_key(&b.rel_path) && remote.contains_key(&b.rel_path))
        .filter(|b| !pairs.iter().any(|(f, _)| *f == b.rel_path))
        .collect();
    if gone.is_empty() {
        return shallowest_first(pairs);
    }

    // Files: key (size, mtime) -> new local paths.
    let mut new_files: HashMap<(u64, i64), Vec<&str>> = HashMap::new();
    for l in local.values().filter(|l| !l.is_dir && l.size > 0 && is_new(&l.rel_path)) {
        new_files.entry((l.size, l.mtime_unix)).or_default().push(&l.rel_path);
    }
    let mut gone_files: HashMap<(u64, i64), usize> = HashMap::new();
    for b in gone.iter().filter(|b| !b.is_dir) {
        *gone_files.entry((b.local_size, b.local_mtime)).or_default() += 1;
    }
    for b in gone.iter().filter(|b| !b.is_dir && b.local_size > 0) {
        let key = (b.local_size, b.local_mtime);
        let (Some([to]), Some(1)) = (new_files.get(&key).map(|v| v.as_slice()), gone_files.get(&key)) else {
            continue;
        };
        if let Some(expected) = &b.local_sha1 {
            let full = root.join(to.replace('/', std::path::MAIN_SEPARATOR_STR));
            match sha1_file(&full).await {
                Ok(actual) if actual.eq_ignore_ascii_case(expected) => {}
                _ => continue,
            }
        }
        pairs.push((b.rel_path.clone(), (*to).to_string()));
    }

    // Folders: every synced file of the old folder is found, unchanged, under the new one.
    let new_dirs: Vec<&str> = local
        .values()
        .filter(|l| l.is_dir && is_new(&l.rel_path))
        .map(|l| l.rel_path.as_str())
        .collect();
    for b in gone.iter().filter(|b| b.is_dir) {
        let prefix = format!("{}/", b.rel_path);
        let files: Vec<&SyncedItem> = baseline
            .values()
            .filter(|c| !c.is_dir && c.rel_path.starts_with(&prefix))
            .collect();
        if files.is_empty() {
            continue;
        }
        let matching: Vec<&&str> = new_dirs
            .iter()
            .filter(|d| {
                files.iter().all(|c| {
                    let moved = format!("{d}/{}", &c.rel_path[prefix.len()..]);
                    local
                        .get(&moved)
                        .is_some_and(|l| !l.is_dir && l.size == c.local_size && l.mtime_unix == c.local_mtime)
                })
            })
            .collect();
        if let [to] = matching.as_slice() {
            pairs.push((b.rel_path.clone(), (**to).to_string()));
        }
    }
    shallowest_first(pairs)
}

/// Computes a topologically ordered list of `SyncAction`s using 3-way reconciliation
/// (SQLite baseline vs local filesystem vs remote WebDAV).
pub async fn plan_3way(
    root: &Path,
    baseline: &HashMap<String, SyncedItem>,
    local: &HashMap<String, LocalEntry>,
    remote: &HashMap<String, DavItem>,
) -> Result<Vec<SyncAction>> {
    // On a case-insensitive disk, a path absent on one side whose name differs only by case
    // from a path present on that side is a case clash: acting on it would hit the other file.
    let remote_lower: HashSet<String> = remote.keys().map(|k| k.to_lowercase()).collect();
    let local_lower: HashSet<String> = local.keys().map(|k| k.to_lowercase()).collect();
    let case_clash = |rel: &str, other_side: &HashSet<String>| {
        CASE_INSENSITIVE_FS && other_side.contains(&rel.to_lowercase())
    };

    // Renames done locally out of the watcher's sight become a server-side MOVE (keeps
    // history and shares); everything under the old and new names is left to the next pass.
    let local_case_renames = detect_local_renames(root, baseline, local, remote).await;
    let under = |p: &str, root: &str| p == root || p.starts_with(&format!("{root}/"));
    let mut moves: Vec<SyncAction> = local_case_renames
        .iter()
        .map(|(from, to)| SyncAction::MoveRemote {
            from_rel_path: from.clone(),
            to_rel_path: to.clone(),
        })
        .collect();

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
        if local_case_renames
            .iter()
            .any(|(from, to)| under(&rel_path, from) || under(&rel_path, to))
        {
            continue;
        }
        let base = baseline.get(&rel_path);
        let loc = local.get(&rel_path);
        let rem = remote.get(&rel_path);

        match (base, loc, rem) {
            // New on remote only
            (None, None, Some(r)) => {
                if case_clash(&rel_path, &local_lower) {
                    tracing::warn!("case clash, not downloading over a local name: {rel_path}");
                    continue;
                }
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
                if crate::conflict::is_conflict_copy(&rel_path) {
                    continue; // Conflict copies stay on this device.
                }
                if case_clash(&rel_path, &remote_lower) {
                    tracing::warn!("case clash, not uploading next to a remote name: {rel_path}");
                    continue;
                }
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
                if case_clash(&rel_path, &remote_lower) {
                    // Renamed remotely by case only: deleting would remove the renamed file too.
                    tracing::warn!("case-only remote rename not applied yet, keeping: {rel_path}");
                    continue;
                }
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
                if case_clash(&rel_path, &local_lower) {
                    // Renamed locally by case only but not resolved as a move: never delete.
                    tracing::warn!("case clash, not deleting remote name: {rel_path}");
                    continue;
                }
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

    // A folder deleted on one side is kept (recreated there) when the other side holds
    // something new or changed inside it: deleting it would destroy that content.
    let deletes: Vec<SyncAction> = deletes
        .into_iter()
        .filter_map(|a| {
            let p = action_path(&a).to_string();
            let is_dir = baseline.get(&p).is_some_and(|b| b.is_dir);
            if !is_dir {
                return Some(a);
            }
            let prefix = format!("{p}/");
            match a {
                SyncAction::DeleteRemote { .. } => {
                    let fresh = remote.values().any(|r| {
                        r.rel_path.starts_with(&prefix)
                            && baseline.get(&r.rel_path).is_none_or(|b| !r.is_dir && r.etag != b.etag)
                    });
                    match (fresh, remote.get(&p)) {
                        (true, Some(r)) => {
                            create_dirs.push(SyncAction::CreateLocalDir { rel_path: p, item: r.clone() });
                            None
                        }
                        _ => Some(a),
                    }
                }
                SyncAction::DeleteLocal { .. } => {
                    let fresh = local.values().any(|l| {
                        l.rel_path.starts_with(&prefix)
                            && !crate::conflict::is_conflict_copy(&l.rel_path)
                            && baseline.get(&l.rel_path).is_none_or(|b| {
                                !l.is_dir && (l.size != b.local_size || l.mtime_unix != b.local_mtime)
                            })
                    });
                    if fresh {
                        create_dirs.push(SyncAction::CreateRemoteDir { rel_path: p });
                        None
                    } else {
                        Some(a)
                    }
                }
                other => Some(other),
            }
        })
        .collect();

    // A file <-> folder conflict is resolved first; what lies under that path is planned by
    // the next pass, once the conflict copy is out of the way.
    let type_conflicts: Vec<String> = transfers
        .iter()
        .filter_map(|a| match a {
            SyncAction::ResolveConflict { item, reason } if reason.starts_with("type") => {
                Some(format!("{}/", item.rel_path))
            }
            _ => None,
        })
        .collect();
    let (mut create_dirs, mut transfers, mut deletes) = (create_dirs, transfers, deletes);
    if !type_conflicts.is_empty() {
        let inside = |a: &SyncAction| {
            let from = match a {
                SyncAction::MoveRemote { from_rel_path, .. } => from_rel_path.as_str(),
                _ => "",
            };
            type_conflicts
                .iter()
                .any(|c| action_path(a).starts_with(c.as_str()) || from.starts_with(c.as_str()))
        };
        create_dirs.retain(|a| !inside(a));
        transfers.retain(|a| !inside(a));
        deletes.retain(|a| !inside(a));
        moves.retain(|a| !inside(a));
    }

    // Topological sort:
    // 1. Create directories shallowest-first
    create_dirs.sort_by_key(|a| path_depth(action_path(a)));
    // 2. Deletes deepest-first (children before parents)
    deletes.sort_by_key(|a| std::cmp::Reverse(path_depth(action_path(a))));

    let mut ordered =
        Vec::with_capacity(moves.len() + create_dirs.len() + transfers.len() + deletes.len());
    ordered.append(&mut moves);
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

pub fn path_depth(p: &str) -> usize {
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

    fn base(rel: &str, is_dir: bool) -> (String, SyncedItem) {
        (
            rel.into(),
            SyncedItem {
                space_id: "sp".into(),
                rel_path: rel.into(),
                is_dir,
                remote_id: format!("id-{rel}"),
                etag: "e1".into(),
                local_mtime: 10,
                local_size: if is_dir { 0 } else { 5 },
                local_sha1: None,
                sync_state: "synced".into(),
            },
        )
    }

    fn loc(rel: &str, is_dir: bool) -> (String, LocalEntry) {
        (
            rel.into(),
            LocalEntry {
                rel_path: rel.into(),
                is_dir,
                size: if is_dir { 0 } else { 5 },
                mtime_unix: 10,
            },
        )
    }

    fn rem(rel: &str, is_dir: bool) -> (String, DavItem) {
        (
            rel.into(),
            DavItem {
                rel_path: rel.into(),
                is_dir,
                etag: "e1".into(),
                size: if is_dir { 0 } else { 5 },
                mtime_unix: 10,
                remote_id: format!("id-{rel}"),
                sha1: None,
                permissions: String::new(),
            },
        )
    }

    #[test]
    fn detects_case_only_renames_shallowest_first() {
        let baseline = HashMap::from([base("Docs", true), base("Docs/A.txt", false), base("Report.pdf", false)]);
        let local = HashMap::from([loc("Docs", true), loc("Docs/A.txt", false), loc("Report.pdf", false)]);
        let remote = HashMap::from([rem("docs", true), rem("docs/a.txt", false), rem("report.pdf", false)]);
        let mut renames = detect_remote_case_renames(&baseline, &local, &remote);
        renames.sort();
        assert_eq!(
            renames,
            [
                ("Docs".to_string(), "docs".to_string()),
                ("Report.pdf".to_string(), "report.pdf".to_string())
            ]
        );
    }

    #[tokio::test]
    async fn local_case_only_rename_becomes_remote_move() {
        if !CASE_INSENSITIVE_FS {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let baseline = HashMap::from([base("Report.pdf", false), base("Docs", true), base("Docs/a.txt", false)]);
        let local = HashMap::from([loc("report.pdf", false), loc("docs", true), loc("docs/a.txt", false)]);
        let remote = HashMap::from([rem("Report.pdf", false), rem("Docs", true), rem("Docs/a.txt", false)]);
        let actions = plan_3way(tmp.path(), &baseline, &local, &remote).await.unwrap();
        let mut moves: Vec<(String, String)> = actions
            .iter()
            .map(|a| match a {
                SyncAction::MoveRemote { from_rel_path, to_rel_path } => {
                    (from_rel_path.clone(), to_rel_path.clone())
                }
                other => panic!("unexpected action: {other:?}"),
            })
            .collect();
        moves.sort();
        assert_eq!(
            moves,
            [
                ("Docs".to_string(), "docs".to_string()),
                ("Report.pdf".to_string(), "report.pdf".to_string())
            ]
        );
    }

    #[tokio::test]
    async fn case_clash_never_deletes_or_overwrites() {
        if !CASE_INSENSITIVE_FS {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        // Remote renamed by case only, not yet applied locally.
        let baseline = HashMap::from([base("Report.pdf", false)]);
        let local = HashMap::from([loc("Report.pdf", false), loc("Notes.txt", false)]);
        let remote = HashMap::from([rem("report.pdf", false), rem("notes.txt", false)]);
        let actions = plan_3way(tmp.path(), &baseline, &local, &remote).await.unwrap();
        assert!(actions.is_empty(), "unexpected actions: {actions:?}");
    }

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
