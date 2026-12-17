use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::Result;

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
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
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

            CREATE TABLE IF NOT EXISTS tus_uploads (
                space_id   TEXT NOT NULL,
                rel_path   TEXT NOT NULL,
                upload_url TEXT NOT NULL,
                file_size  INTEGER NOT NULL,
                file_mtime INTEGER NOT NULL,
                offset     INTEGER NOT NULL,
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
        let like_pattern = format!("{prefix}/%");
        guard.execute(
            "DELETE FROM items WHERE space_id = ?1 AND (rel_path = ?2 OR rel_path LIKE ?3)",
            params![space_id, prefix, like_pattern],
        )?;
        Ok(())
    }

    /// Atomically renames an item and all its descendants (`from_rel/...`) to `to_rel/...`.
    pub fn rename_subtree(&self, space_id: &str, from_rel: &str, to_rel: &str) -> Result<usize> {
        let mut guard = self.conn.lock().expect("db mutex poisoned");
        let tx = guard.transaction()?;
        let to_like = format!("{to_rel}/%");
        tx.execute(
            "DELETE FROM items WHERE space_id = ?1 AND (rel_path = ?2 OR rel_path LIKE ?3)",
            params![space_id, to_rel, to_like],
        )?;
        let exact = tx.execute(
            "UPDATE items SET rel_path = ?3 WHERE space_id = ?1 AND rel_path = ?2",
            params![space_id, from_rel, to_rel],
        )?;
        let from_like = format!("{from_rel}/%");
        let children = tx.execute(
            "UPDATE items SET rel_path = ?3 || substr(rel_path, length(?2) + 1)
             WHERE space_id = ?1 AND rel_path LIKE ?4",
            params![space_id, from_rel, to_rel, from_like],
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

    pub fn list_unresolved_conflicts(&self) -> Result<Vec<ConflictRecord>> {
        let guard = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = guard.prepare(
            "SELECT id, space_id, rel_path, conflict_path, reason, created_at, resolved
             FROM conflicts WHERE resolved = 0 ORDER BY id DESC LIMIT 50",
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

    pub fn resolve_conflict(&self, id: i64) -> Result<()> {
        let guard = self.conn.lock().expect("db mutex poisoned");
        guard.execute(
            "UPDATE conflicts SET resolved = 1 WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
