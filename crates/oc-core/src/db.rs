use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::{CoreError, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncedItem {
    pub space_id: String,
    pub rel_path: String,
    pub is_dir: bool,
    pub remote_id: String,
    pub etag: String,
    pub local_mtime: i64,
    pub local_size: u64,
    pub local_sha1: Option<String>,
    pub sync_state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConflictRecord {
    pub id: i64,
    pub space_id: String,
    pub rel_path: String,
    pub conflict_path: String,
    pub reason: String,
    pub created_at: i64,
    pub resolved: bool,
}

/// Thread-safe SQLite WAL journal storing sync baselines, conflicts, and space ETags.
#[derive(Clone)]
pub struct SyncDb {
    conn: Arc<Mutex<Connection>>,
}

impl SyncDb {
    /// Opens the journal. A corrupted one is set aside (`*.corrupt-<time>`) and recreated, as
    /// the official client does: starting from an empty journal deletes nothing, files present
    /// on both sides are compared by content.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match Self::open_checked(path) {
            Err(CoreError::Sqlite(e)) if is_corruption(&e) => {
                let aside = path.with_extension(format!("db.corrupt-{}", chrono::Utc::now().timestamp()));
                tracing::error!("sync journal corrupted ({e}): set aside as {}, recreated", aside.display());
                std::fs::rename(path, &aside)?;
                for ext in ["-wal", "-shm"] {
                    let mut side = path.as_os_str().to_owned();
                    side.push(ext);
                    let _ = std::fs::remove_file(std::path::PathBuf::from(side));
                }
                Self::open_checked(path)
            }
            other => other,
        }
    }

    fn open_checked(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        let check: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        if check != "ok" {
            return Err(CoreError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
                Some(check),
            )));
        }
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA foreign_keys = ON;
            PRAGMA busy_timeout = 5000;
            PRAGMA temp_store = MEMORY;
            PRAGMA cache_size = -512;
            PRAGMA mmap_size = 0;
            PRAGMA wal_autocheckpoint = 100;
            ",
        )?;
        Self::migrate(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::migrate(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn migrate(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS items (
                space_id    TEXT NOT NULL,
                rel_path    TEXT NOT NULL,
                is_dir      INTEGER NOT NULL,
                remote_id   TEXT NOT NULL DEFAULT '',
                etag        TEXT NOT NULL DEFAULT '',
                local_mtime INTEGER NOT NULL DEFAULT 0,
                local_size  INTEGER NOT NULL DEFAULT 0,
                local_sha1  TEXT,
                sync_state  TEXT NOT NULL DEFAULT 'synced',
                PRIMARY KEY (space_id, rel_path)
            );
            CREATE INDEX IF NOT EXISTS idx_items_space ON items(space_id);

            CREATE TABLE IF NOT EXISTS conflicts (
                id            INTEGER PRIMARY KEY AUTOINCREMENT,
                space_id      TEXT NOT NULL,
                rel_path      TEXT NOT NULL,
                conflict_path TEXT NOT NULL,
                reason        TEXT NOT NULL,
                created_at    INTEGER NOT NULL,
                resolved      INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS sync_errors (
                space_id      TEXT NOT NULL,
                rel_path      TEXT NOT NULL,
                retries       INTEGER NOT NULL,
                next_try_unix INTEGER NOT NULL,
                message       TEXT NOT NULL,
                PRIMARY KEY (space_id, rel_path)
            );

            CREATE TABLE IF NOT EXISTS space_state (
                space_id       TEXT PRIMARY KEY,
                root_etag      TEXT NOT NULL DEFAULT '',
                last_full_sync INTEGER NOT NULL DEFAULT 0
            );
            ",
        )?;
        Ok(())
    }

    pub fn get_space_root_etag(&self, space_id: &str) -> Result<Option<String>> {
        let guard = self.conn.lock().expect("db mutex poisoned");
        let etag: Option<String> = guard
            .query_row(
                "SELECT root_etag FROM space_state WHERE space_id = ?1",
                params![space_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(etag.filter(|s| !s.is_empty()))
    }

    pub fn set_space_root_etag(&self, space_id: &str, root_etag: &str) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        let guard = self.conn.lock().expect("db mutex poisoned");
        guard.execute(
            "INSERT INTO space_state(space_id, root_etag, last_full_sync) VALUES(?1, ?2, ?3)
             ON CONFLICT(space_id) DO UPDATE SET root_etag = excluded.root_etag, last_full_sync = excluded.last_full_sync",
            params![space_id, root_etag, now],
        )?;
        Ok(())
    }

    /// Records directory ETags in one transaction (rows that do not exist are left alone).
    pub fn update_dir_etags<'a>(
        &self,
        space_id: &str,
        dirs: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<()> {
        let mut guard = self.conn.lock().expect("db mutex poisoned");
        let tx = guard.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE items SET etag = ?3 WHERE space_id = ?1 AND rel_path = ?2 AND is_dir = 1",
            )?;
            for (rel_path, etag) in dirs {
                stmt.execute(params![space_id, rel_path, etag])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Records a failed item and schedules its next try: right away the first time, then
    /// 5 s, 25 s, ~2 min, ~10 min, ~1 h, ~5 h, 24 h (transient errors stop at 1 min).
    /// Returns the number of consecutive failures.
    pub fn record_failure(&self, space_id: &str, rel_path: &str, message: &str, transient: bool) -> Result<u32> {
        let guard = self.conn.lock().expect("db mutex poisoned");
        let prev: u32 = guard
            .query_row(
                "SELECT retries FROM sync_errors WHERE space_id = ?1 AND rel_path = ?2",
                params![space_id, rel_path],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let retries = prev + 1;
        let cap: u64 = if transient { 60 } else { 24 * 3600 };
        let delay = if retries == 1 { 0 } else { (5u64 * 5u64.pow((retries - 2).min(8))).min(cap) };
        let next = chrono::Utc::now().timestamp() + delay as i64;
        guard.execute(
            "INSERT INTO sync_errors(space_id, rel_path, retries, next_try_unix, message)
             VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(space_id, rel_path) DO UPDATE SET retries = excluded.retries,
               next_try_unix = excluded.next_try_unix, message = excluded.message",
            params![space_id, rel_path, retries, next, message],
        )?;
        Ok(retries)
    }

    /// Records a problem that retrying cannot fix (e.g. a name Windows refuses): visible in
    /// the error count, never retried until the item changes or disappears.
    pub fn note_permanent_issue(&self, space_id: &str, rel_path: &str, message: &str) -> Result<()> {
        let guard = self.conn.lock().expect("db mutex poisoned");
        guard.execute(
            "INSERT INTO sync_errors(space_id, rel_path, retries, next_try_unix, message)
             VALUES(?1, ?2, 0, ?3, ?4)
             ON CONFLICT(space_id, rel_path) DO UPDATE SET message = excluded.message",
            params![space_id, rel_path, i64::MAX / 2, message],
        )?;
        Ok(())
    }

    /// Drops failure entries for which `keep` returns false (items that no longer exist).
    pub fn prune_failures(&self, space_id: &str, keep: impl Fn(&str) -> bool) -> Result<()> {
        let paths: Vec<String> = self.failures(space_id)?.into_keys().collect();
        for p in paths.into_iter().filter(|p| !keep(p)) {
            self.clear_failure(space_id, &p)?;
        }
        Ok(())
    }

    /// Seconds until the earliest scheduled retry (0 if one is due), if any is pending.
    pub fn next_retry_in_secs(&self) -> Result<Option<u64>> {
        let guard = self.conn.lock().expect("db mutex poisoned");
        let next: Option<i64> = guard.query_row(
            "SELECT MIN(next_try_unix) FROM sync_errors WHERE retries > 0",
            [],
            |r| r.get(0),
        )?;
        Ok(next.map(|n| (n - chrono::Utc::now().timestamp()).max(0) as u64))
    }

    pub fn clear_failure(&self, space_id: &str, rel_path: &str) -> Result<()> {
        let guard = self.conn.lock().expect("db mutex poisoned");
        guard.execute(
            "DELETE FROM sync_errors WHERE space_id = ?1 AND rel_path = ?2",
            params![space_id, rel_path],
        )?;
        Ok(())
    }

    /// Items currently failing, with whether they must wait (`next_try` in the future).
    pub fn failures(&self, space_id: &str) -> Result<HashMap<String, (bool, String)>> {
        let now = chrono::Utc::now().timestamp();
        let guard = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = guard.prepare_cached(
            "SELECT rel_path, next_try_unix, message FROM sync_errors WHERE space_id = ?1",
        )?;
        let rows = stmt.query_map(params![space_id], |r| {
            let next: i64 = r.get(1)?;
            Ok((r.get::<_, String>(0)?, (next > now, r.get::<_, String>(2)?)))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn failure_count(&self) -> Result<usize> {
        let guard = self.conn.lock().expect("db mutex poisoned");
        let n: i64 = guard.query_row("SELECT COUNT(*) FROM sync_errors", [], |r| r.get(0))?;
        Ok(n as usize)
    }

    pub fn shrink_memory(&self) {
        if let Ok(guard) = self.conn.lock() {
            let _ = guard.execute_batch("PRAGMA wal_checkpoint(PASSIVE); PRAGMA shrink_memory;");
        }
    }

    pub fn get_item(&self, space_id: &str, rel_path: &str) -> Result<Option<SyncedItem>> {
        let guard = self.conn.lock().expect("db mutex poisoned");
        let item = guard
            .query_row(
                "SELECT space_id, rel_path, is_dir, remote_id, etag, local_mtime, local_size, local_sha1, sync_state
                 FROM items WHERE space_id = ?1 AND rel_path = ?2",
                params![space_id, rel_path],
                |row| {
                    let is_dir_int: i64 = row.get(2)?;
                    let size_int: i64 = row.get(6)?;
                    Ok(SyncedItem {
                        space_id: row.get(0)?,
                        rel_path: row.get(1)?,
                        is_dir: is_dir_int != 0,
                        remote_id: row.get(3)?,
                        etag: row.get(4)?,
                        local_mtime: row.get(5)?,
                        local_size: size_int.max(0) as u64,
                        local_sha1: row.get(7)?,
                        sync_state: row.get(8)?,
                    })
                },
            )
            .optional()?;
        Ok(item)
    }

    pub fn get_all_items(&self, space_id: &str) -> Result<HashMap<String, SyncedItem>> {
        let guard = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = guard.prepare(
            "SELECT space_id, rel_path, is_dir, remote_id, etag, local_mtime, local_size, local_sha1, sync_state
             FROM items WHERE space_id = ?1",
        )?;
        let rows = stmt.query_map(params![space_id], |row| {
            let is_dir_int: i64 = row.get(2)?;
            let size_int: i64 = row.get(6)?;
            Ok(SyncedItem {
                space_id: row.get(0)?,
                rel_path: row.get(1)?,
                is_dir: is_dir_int != 0,
                remote_id: row.get(3)?,
                etag: row.get(4)?,
                local_mtime: row.get(5)?,
                local_size: size_int.max(0) as u64,
                local_sha1: row.get(7)?,
                sync_state: row.get(8)?,
            })
        })?;
        let mut map = HashMap::new();
        for item in rows {
            let item = item?;
            map.insert(item.rel_path.clone(), item);
        }
        Ok(map)
    }

    pub fn upsert_item(&self, item: &SyncedItem) -> Result<()> {
        let guard = self.conn.lock().expect("db mutex poisoned");
        guard.execute(
            "INSERT INTO items(space_id, rel_path, is_dir, remote_id, etag, local_mtime, local_size, local_sha1, sync_state)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(space_id, rel_path) DO UPDATE SET
               is_dir = excluded.is_dir,
               remote_id = excluded.remote_id,
               etag = excluded.etag,
               local_mtime = excluded.local_mtime,
               local_size = excluded.local_size,
               local_sha1 = excluded.local_sha1,
               sync_state = excluded.sync_state",
            params![
                item.space_id,
                item.rel_path,
                i64::from(item.is_dir),
                item.remote_id,
                item.etag,
                item.local_mtime,
                item.local_size as i64,
                item.local_sha1,
                item.sync_state,
            ],
        )?;
        Ok(())
    }

    pub fn delete_item(&self, space_id: &str, rel_path: &str) -> Result<()> {
        let guard = self.conn.lock().expect("db mutex poisoned");
        guard.execute(
            "DELETE FROM items WHERE space_id = ?1 AND rel_path = ?2",
            params![space_id, rel_path],
        )?;
        Ok(())
    }

    pub fn delete_subtree(&self, space_id: &str, prefix: &str) -> Result<()> {
        let guard = self.conn.lock().expect("db mutex poisoned");
        let (lo, hi) = subtree_bounds(prefix);
        guard.execute(
            "DELETE FROM items WHERE space_id = ?1
             AND (rel_path = ?2 OR (rel_path >= ?3 AND rel_path < ?4))",
            params![space_id, prefix, lo, hi],
        )?;
        Ok(())
    }

    /// Atomically renames an item and all its descendants (`from_rel/...`) to `to_rel/...`.
    pub fn rename_subtree(&self, space_id: &str, from_rel: &str, to_rel: &str) -> Result<usize> {
        if from_rel == to_rel {
            return Ok(0);
        }
        let mut guard = self.conn.lock().expect("db mutex poisoned");
        let tx = guard.transaction()?;
        let (to_lo, to_hi) = subtree_bounds(to_rel);
        tx.execute(
            "DELETE FROM items WHERE space_id = ?1
             AND (rel_path = ?2 OR (rel_path >= ?3 AND rel_path < ?4))",
            params![space_id, to_rel, to_lo, to_hi],
        )?;
        let exact = tx.execute(
            "UPDATE items SET rel_path = ?3 WHERE space_id = ?1 AND rel_path = ?2",
            params![space_id, from_rel, to_rel],
        )?;
        let (from_lo, from_hi) = subtree_bounds(from_rel);
        let children = tx.execute(
            "UPDATE items SET rel_path = ?3 || substr(rel_path, length(?2) + 1)
             WHERE space_id = ?1 AND rel_path >= ?4 AND rel_path < ?5",
            params![space_id, from_rel, to_rel, from_lo, from_hi],
        )?;
        tx.commit()?;
        Ok(exact + children)
    }

    pub fn record_conflict(
        &self,
        space_id: &str,
        rel_path: &str,
        conflict_path: &str,
        reason: &str,
    ) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        let guard = self.conn.lock().expect("db mutex poisoned");
        guard.execute(
            "INSERT INTO conflicts(space_id, rel_path, conflict_path, reason, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            params![space_id, rel_path, conflict_path, reason, now],
        )?;
        Ok(())
    }

    /// Number of synced files and their total size.
    pub fn totals(&self) -> Result<(u64, u64)> {
        let guard = self.conn.lock().expect("db mutex poisoned");
        let (n, bytes): (i64, i64) = guard.query_row(
            "SELECT COUNT(*), COALESCE(SUM(local_size), 0) FROM items WHERE is_dir = 0",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((n.max(0) as u64, bytes.max(0) as u64))
    }

    pub fn unresolved_conflict_count(&self) -> Result<usize> {
        let guard = self.conn.lock().expect("db mutex poisoned");
        let count: i64 = guard.query_row(
            "SELECT COUNT(*) FROM conflicts WHERE resolved = 0",
            [],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    pub fn list_conflicts(&self) -> Result<Vec<ConflictRecord>> {
        let guard = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = guard.prepare(
            "SELECT id, space_id, rel_path, conflict_path, reason, created_at, resolved
             FROM conflicts ORDER BY id DESC LIMIT 50",
        )?;
        let rows = stmt.query_map([], |row| {
            let resolved_int: i64 = row.get(6)?;
            Ok(ConflictRecord {
                id: row.get(0)?,
                space_id: row.get(1)?,
                rel_path: row.get(2)?,
                conflict_path: row.get(3)?,
                reason: row.get(4)?,
                created_at: row.get(5)?,
                resolved: resolved_int != 0,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// The 50 most recent unresolved conflicts (status display).
    pub fn list_unresolved_conflicts(&self) -> Result<Vec<ConflictRecord>> {
        self.query_conflicts("WHERE resolved = 0 ORDER BY id DESC LIMIT 50", [])
    }

    /// Every unresolved conflict (housekeeping).
    pub fn all_unresolved_conflicts(&self) -> Result<Vec<ConflictRecord>> {
        self.query_conflicts("WHERE resolved = 0", [])
    }

    pub fn get_conflict(&self, id: i64) -> Result<Option<ConflictRecord>> {
        Ok(self.query_conflicts("WHERE id = ?1", [id])?.into_iter().next())
    }

    fn query_conflicts<P: rusqlite::Params>(&self, filter: &str, params: P) -> Result<Vec<ConflictRecord>> {
        let guard = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = guard.prepare(&format!(
            "SELECT id, space_id, rel_path, conflict_path, reason, created_at, resolved
             FROM conflicts {filter}"
        ))?;
        let rows = stmt.query_map(params, |row| {
            let resolved_int: i64 = row.get(6)?;
            Ok(ConflictRecord {
                id: row.get(0)?,
                space_id: row.get(1)?,
                rel_path: row.get(2)?,
                conflict_path: row.get(3)?,
                reason: row.get(4)?,
                created_at: row.get(5)?,
                resolved: resolved_int != 0,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn resolve_conflict(&self, id: i64) -> Result<()> {
        let guard = self.conn.lock().expect("db mutex poisoned");
        guard.execute(
            "UPDATE conflicts SET resolved = 1 WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }
}

/// Exact, case-sensitive key range of the descendants of `prefix` (`prefix/...`).
/// `'0'` is the byte right after `'/'`, so `[prefix/, prefix0)` holds exactly the children,
/// without the `_`/`%` wildcards and ASCII case folding of `LIKE`.
fn subtree_bounds(prefix: &str) -> (String, String) {
    (format!("{prefix}/"), format!("{prefix}0"))
}

fn is_corruption(e: &rusqlite::Error) -> bool {
    matches!(
        e.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrupted_journal_is_set_aside_and_recreated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync.db");
        // Not a database at all.
        std::fs::write(&path, vec![0x5Au8; 64 * 1024]).unwrap();
        let db = SyncDb::open(&path).unwrap();
        assert!(db.get_item("s", "a.txt").unwrap().is_none());
        drop(db);
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().any(|n| n.starts_with("sync.db.corrupt-")), "{names:?}");

        // A sound journal is kept as it is.
        let db = SyncDb::open(&path).unwrap();
        db.upsert_item(&SyncedItem {
            space_id: "s".into(),
            rel_path: "a.txt".into(),
            is_dir: false,
            remote_id: "id".into(),
            etag: "e".into(),
            local_mtime: 1,
            local_size: 1,
            local_sha1: None,
            sync_state: "synced".into(),
        })
        .unwrap();
        drop(db);
        assert!(SyncDb::open(&path).unwrap().get_item("s", "a.txt").unwrap().is_some());
    }

    #[test]
    fn sqlite_wal_crud_roundtrip() {
        let db = SyncDb::open_in_memory().unwrap();
        assert!(db.get_space_root_etag("sp1").unwrap().is_none());
        db.set_space_root_etag("sp1", "etag-root-1").unwrap();
        assert_eq!(
            db.get_space_root_etag("sp1").unwrap().as_deref(),
            Some("etag-root-1")
        );

        let item = SyncedItem {
            space_id: "sp1".into(),
            rel_path: "docs/test.txt".into(),
            is_dir: false,
            remote_id: "id1".into(),
            etag: "e1".into(),
            local_mtime: 1700000000,
            local_size: 42,
            local_sha1: Some("abc".into()),
            sync_state: "synced".into(),
        };
        db.upsert_item(&item).unwrap();
        let all = db.get_all_items("sp1").unwrap();
        assert_eq!(all.get("docs/test.txt"), Some(&item));

        db.record_conflict("sp1", "docs/test.txt", "docs/test (conflict).txt", "both modified")
            .unwrap();
        assert_eq!(db.unresolved_conflict_count().unwrap(), 1);
    }

    #[test]
    fn sqlite_rename_subtree_updates_dir_and_children() {
        let db = SyncDb::open_in_memory().unwrap();
        for (rel, is_dir) in [
            ("old", true),
            ("old/a.txt", false),
            ("old/sub", true),
            ("old/sub/b.txt", false),
            ("old_other/c.txt", false),
        ] {
            db.upsert_item(&SyncedItem {
                space_id: "sp1".into(),
                rel_path: rel.into(),
                is_dir,
                remote_id: format!("id-{rel}"),
                etag: "e1".into(),
                local_mtime: 10,
                local_size: 1,
                local_sha1: None,
                sync_state: "synced".into(),
            })
            .unwrap();
        }

        let moved = db.rename_subtree("sp1", "old", "new").unwrap();
        assert_eq!(moved, 4);
        assert!(db.get_item("sp1", "old").unwrap().is_none());
        assert!(db.get_item("sp1", "old/a.txt").unwrap().is_none());
        assert!(db.get_item("sp1", "new").unwrap().is_some());
        assert!(db.get_item("sp1", "new/a.txt").unwrap().is_some());
        assert!(db.get_item("sp1", "new/sub/b.txt").unwrap().is_some());
        assert!(db.get_item("sp1", "old_other/c.txt").unwrap().is_some());
    }

    fn seed(db: &SyncDb, paths: &[(&str, bool)]) {
        for (rel, is_dir) in paths {
            db.upsert_item(&SyncedItem {
                space_id: "sp1".into(),
                rel_path: (*rel).into(),
                is_dir: *is_dir,
                remote_id: format!("id-{rel}"),
                etag: "e1".into(),
                local_mtime: 10,
                local_size: 1,
                local_sha1: None,
                sync_state: "synced".into(),
            })
            .unwrap();
        }
    }

    #[test]
    fn subtree_ops_treat_underscore_and_percent_literally() {
        let db = SyncDb::open_in_memory().unwrap();
        seed(
            &db,
            &[
                ("2025_01", true),
                ("2025_01/x.txt", false),
                ("2025a01", true),
                ("2025a01/keep.txt", false),
                ("5000/keep.txt", false),
            ],
        );
        db.delete_subtree("sp1", "2025_01").unwrap();
        db.delete_subtree("sp1", "50%").unwrap();
        let all = db.get_all_items("sp1").unwrap();
        assert!(!all.contains_key("2025_01/x.txt"));
        assert!(all.contains_key("2025a01/keep.txt"));
        assert!(all.contains_key("5000/keep.txt"));
    }

    #[test]
    fn case_only_rename_keeps_children() {
        let db = SyncDb::open_in_memory().unwrap();
        seed(&db, &[("Docs", true), ("Docs/a.txt", false), ("Docs/sub/b.txt", false)]);
        assert_eq!(db.rename_subtree("sp1", "Docs", "docs").unwrap(), 3);
        let all = db.get_all_items("sp1").unwrap();
        let mut keys: Vec<_> = all.keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["docs", "docs/a.txt", "docs/sub/b.txt"]);
    }

    #[test]
    fn rename_onto_itself_is_a_noop() {
        let db = SyncDb::open_in_memory().unwrap();
        seed(&db, &[("a", true), ("a/b.txt", false)]);
        assert_eq!(db.rename_subtree("sp1", "a", "a").unwrap(), 0);
        assert_eq!(db.get_all_items("sp1").unwrap().len(), 2);
    }
}
