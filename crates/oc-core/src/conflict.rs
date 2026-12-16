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
    let conflict_rel = conflict_rel_path(rel_path, &host, chrono::Utc::now());

    let src = root_dir.join(rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
    let dst = root_dir.join(conflict_rel.replace('/', std::path::MAIN_SEPARATOR_STR));

    if src.exists() {
        if let Some(parent) = dst.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        echo.suppress(&src);
        echo.suppress(&dst);
        tokio::fs::rename(&src, &dst).await?;
    }

    db.record_conflict(space_id, rel_path, &conflict_rel, reason)?;
    Ok(dst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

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
