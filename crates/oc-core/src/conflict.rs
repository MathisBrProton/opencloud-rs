use std::path::{Path, PathBuf};

use crate::db::SyncDb;
use crate::watcher::EchoSuppressor;
use crate::Result;

/// Generates a deterministic, non-destructive conflict filename:
/// `<stem> (conflict <host> <YYYYMMDD-HHMMSS>).<ext>`.
pub fn conflict_rel_path(rel_path: &str, host: &str, ts_utc: chrono::DateTime<chrono::Utc>) -> String {
    let stamp = ts_utc.format("%Y%m%d-%H%M%S");
    let clean_host: String = host
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(20)
        .collect();
    let host_label = if clean_host.is_empty() {
        "local".to_string()
    } else {
        clean_host
    };

    let (dir, filename) = match rel_path.rsplit_once('/') {
        Some((d, f)) => (Some(d), f),
        None => (None, rel_path),
    };

    let conflict_name = match filename.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => {
            format!("{stem} (conflict {host_label} {stamp}).{ext}")
        }
        _ => format!("{filename} (conflict {host_label} {stamp})"),
    };

    match dir {
        Some(d) => format!("{d}/{conflict_name}"),
        None => conflict_name,
    }
}

/// True for a conflict copy made by this client (or a path inside one). Like the official
/// client, conflict copies stay local: uploading them would spread them to every device.
pub fn is_conflict_copy(rel_path: &str) -> bool {
    rel_path.split('/').any(|seg| seg.contains(" (conflict "))
}

/// Preserves the local conflicting file by renaming it aside and recording it in SQLite.
pub async fn preserve_local_conflict(
    db: &SyncDb,
    echo: &EchoSuppressor,
    space_id: &str,
    root_dir: &Path,
    rel_path: &str,
    reason: &str,
) -> Result<PathBuf> {
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "device".to_string());
    let base_rel = conflict_rel_path(rel_path, &host, chrono::Utc::now());
    let resolve = |rel: &str| root_dir.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));

    // Two conflicts on the same file within one second must not overwrite each other.
    let mut conflict_rel = base_rel.clone();
    let mut n = 2;
    while tokio::fs::symlink_metadata(resolve(&conflict_rel)).await.is_ok() {
        conflict_rel = match base_rel.rsplit_once(')') {
            Some((head, tail)) => format!("{head} {n}){tail}"),
            None => format!("{base_rel} {n}"),
        };
        n += 1;
    }

    let src = resolve(rel_path);
    let dst = resolve(&conflict_rel);

    if src.exists() {
        if let Some(parent) = dst.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        echo.suppress(&src);
        echo.suppress(&dst);
        tokio::fs::rename(&src, &dst).await?;
    }

    // The original path no longer holds the local version: forget its baseline, so that an
    // interrupted resolution can never be read later as "deleted locally" (-> remote delete).
    db.delete_subtree(space_id, rel_path)?;
    db.record_conflict(space_id, rel_path, &conflict_rel, reason)?;
    Ok(dst)
}

/// How the user settles a conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictChoice {
    /// The local version (the conflict copy) replaces the server one, and is sent.
    KeepLocal,
    /// The server version stays; the conflict copy is discarded (to the Recycle Bin).
    KeepServer,
    /// Both stay: the conflict copy becomes an ordinary file, sent to the server.
    KeepBoth,
}

/// Name given to a kept local version ("KeepBoth"): `<stem> (version locale <date>).<ext>`.
pub fn kept_copy_rel_path(rel_path: &str, ts_local: chrono::DateTime<chrono::Local>) -> String {
    let stamp = ts_local.format("%Y-%m-%d %Hh%M");
    let (dir, filename) = match rel_path.rsplit_once('/') {
        Some((d, f)) => (Some(d), f),
        None => (None, rel_path),
    };
    let name = match filename.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem} (version locale {stamp}).{ext}"),
        _ => format!("{filename} (version locale {stamp})"),
    };
    match dir {
        Some(d) => format!("{d}/{name}"),
        None => name,
    }
}

/// Settles conflict `record` of the space synced in `root`, then marks it resolved. `discard`
/// disposes of a version that is not kept (the daemon sends it to the Recycle Bin). The next
/// sync pass sends what changed.
pub fn resolve_conflict(
    db: &SyncDb,
    root: &Path,
    record: &crate::db::ConflictRecord,
    choice: ConflictChoice,
    discard: impl Fn(&Path) -> std::io::Result<()>,
) -> Result<()> {
    let resolve = |rel: &str| root.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
    let main = resolve(&record.rel_path);
    let copy = resolve(&record.conflict_path);
    let copy_exists = copy.is_file();
    match choice {
        ConflictChoice::KeepServer => {
            if copy_exists {
                discard(&copy)?;
            }
        }
        ConflictChoice::KeepLocal => {
            if !copy_exists {
                return Err(crate::CoreError::Retry(format!(
                    "la version locale n'existe plus : {}",
                    record.conflict_path
                )));
            }
            // The server version is not lost: the server keeps it in the file's versions.
            if main.is_file() {
                let mut perm = std::fs::metadata(&main)?.permissions();
                if perm.readonly() {
                    #[allow(clippy::permissions_set_readonly_false)] // Windows attribute.
                    perm.set_readonly(false);
                    std::fs::set_permissions(&main, perm)?;
                }
            }
            if let Some(parent) = main.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::rename(&copy, &main)?;
        }
        ConflictChoice::KeepBoth => {
            if !copy_exists {
                return Err(crate::CoreError::Retry(format!(
                    "la version locale n'existe plus : {}",
                    record.conflict_path
                )));
            }
            let mut target = kept_copy_rel_path(&record.rel_path, chrono::Local::now());
            let mut n = 2;
            while resolve(&target).exists() {
                target = match kept_copy_rel_path(&record.rel_path, chrono::Local::now()).rsplit_once(')') {
                    Some((head, tail)) => format!("{head} {n}){tail}"),
                    None => format!("{target} {n}"),
                };
                n += 1;
            }
            std::fs::rename(&copy, resolve(&target))?;
        }
    }
    db.resolve_conflict(record.id)?;
    Ok(())
}

/// Conflicts whose copy the user removed or renamed by hand are settled: marked resolved.
pub fn forget_vanished_conflicts(db: &SyncDb, roots: &[(String, std::path::PathBuf)]) -> Result<usize> {
    let mut n = 0;
    for c in db.all_unresolved_conflicts()? {
        let Some((_, root)) = roots.iter().find(|(id, _)| *id == c.space_id) else {
            continue;
        };
        if !root.join(c.conflict_path.replace('/', std::path::MAIN_SEPARATOR_STR)).exists() {
            db.resolve_conflict(c.id)?;
            n += 1;
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[tokio::test]
    async fn conflict_copies_never_overwrite_each_other() {
        let tmp = tempfile::tempdir().unwrap();
        let db = SyncDb::open_in_memory().unwrap();
        let echo = EchoSuppressor::default();
        let mut copies = Vec::new();
        for content in ["first", "second", "third"] {
            std::fs::write(tmp.path().join("a.txt"), content).unwrap();
            let dst = preserve_local_conflict(&db, &echo, "s", tmp.path(), "a.txt", "test").await.unwrap();
            copies.push(dst);
        }
        let mut contents: Vec<String> = copies.iter().map(|p| std::fs::read_to_string(p).unwrap()).collect();
        contents.sort();
        assert_eq!(contents, ["first", "second", "third"]);
        assert!(copies.iter().all(|p| is_conflict_copy(&p.file_name().unwrap().to_string_lossy())));
    }

    #[test]
    fn builds_clean_conflict_name() {
        let ts = chrono::Utc.with_ymd_and_hms(2026, 12, 17, 1, 2, 3).unwrap();
        assert_eq!(
            conflict_rel_path("docs/budget.xlsx", "PC-WIN", ts),
            "docs/budget (conflict PC-WIN 20261217-010203).xlsx"
        );
        assert_eq!(
            conflict_rel_path("README", "mac", ts),
            "README (conflict mac 20261217-010203)"
        );
    }
}
