use serde::{Deserialize, Serialize};

use crate::activity::ActivityEntry;
use crate::config::{PerformanceConfig, SpaceSyncConfig};
use crate::db::ConflictRecord;
use crate::engine::EngineSnapshot;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum IpcRequest {
    Ping,
    Status,
    SyncNow,
    SetPaused { paused: bool },
    ResolveConflict { id: i64 },
    CreateShare { local_path: String },
    ReloadConfig,
    Quit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatusReport {
    pub pid: u32,
    pub rss_mb: f64,
    pub logged_in: bool,
    pub server_url: Option<String>,
    pub paused: bool,
    pub snapshot: EngineSnapshot,
    pub spaces: Vec<SpaceSyncConfig>,
    pub recent_activity: Vec<ActivityEntry>,
    pub conflicts: Vec<ConflictRecord>,
    pub performance: PerformanceConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcResponse {
    Pong,
    Status(Box<DaemonStatusReport>),
    ShareLink { url: String },
    Ok,
    Error { message: String },
}
