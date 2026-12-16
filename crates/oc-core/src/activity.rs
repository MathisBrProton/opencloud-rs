use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

const MAX_ACTIVITY_ENTRIES: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ActivityKind {
    Upload,
    Download,
    Delete,
    Conflict,
    Error,
    Info,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivityEntry {
    pub id: u64,
    pub timestamp_unix: i64,
    pub kind: ActivityKind,
    pub space_name: String,
    pub rel_path: String,
    pub bytes: u64,
    pub detail: String,
}

/// Thread-safe ring buffer storing recent sync events for the UI and IPC status.
#[derive(Clone, Default)]
pub struct ActivityLog {
    entries: Arc<Mutex<VecDeque<ActivityEntry>>>,
    next_id: Arc<AtomicU64>,
}

impl ActivityLog {
    pub fn push(
        &self,
        kind: ActivityKind,
        space_name: impl Into<String>,
        rel_path: impl Into<String>,
        bytes: u64,
        detail: impl Into<String>,
    ) {
        let entry = ActivityEntry {
            id: self.next_id.fetch_add(1, Ordering::Relaxed) + 1,
            timestamp_unix: chrono::Utc::now().timestamp(),
            kind,
            space_name: space_name.into(),
            rel_path: rel_path.into(),
            bytes,
            detail: detail.into(),
        };
        let mut guard = self.entries.lock().expect("activity mutex poisoned");
        if guard.len() >= MAX_ACTIVITY_ENTRIES {
            guard.pop_back();
        }
        guard.push_front(entry);
    }

    pub fn recent(&self, limit: usize) -> Vec<ActivityEntry> {
        let guard = self.entries.lock().expect("activity mutex poisoned");
        guard.iter().take(limit).cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_ring_buffer_caps_at_200() {
        let log = ActivityLog::default();
        for i in 0..250 {
            log.push(ActivityKind::Upload, "Personnel", format!("f{i}.txt"), i, "ok");
        }
        let all = log.recent(300);
        assert_eq!(all.len(), 200);
        assert_eq!(all[0].rel_path, "f249.txt");
        assert_eq!(all[199].rel_path, "f50.txt");
    }
}
