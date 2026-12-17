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
    /// Settles a conflict (`choice` absent: only marks it resolved).
    ResolveConflict {
        id: i64,
        #[serde(default)]
        choice: Option<crate::conflict::ConflictChoice>,
    },
    CreateShare {
        local_path: String,
        /// Absent: a read-only link without password or expiry.
        #[serde(default)]
        options: Option<oc_protocol::graph::LinkOptions>,
    },
    /// Earlier versions of a synced file.
    ListVersions { local_path: String },
    /// Downloads an earlier version to a temporary file (to open it), returned as `Path`.
    OpenVersion { local_path: String, key: String },
    /// Makes an earlier version the current one.
    RestoreVersion { local_path: String, key: String },
    /// Deleted items of the space containing `local_path` (any path inside a synced folder).
    ListTrash { local_path: String },
    /// Puts a deleted item back (under another name if its place is taken).
    RestoreTrash { local_path: String, key: String, original_location: String },
    ReloadConfig,
    /// Looks for a new version now (and installs it if updates are enabled).
    CheckUpdate,
    Quit,
}

/// Where automatic updates stand.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateStatus {
    /// Newer version found (being installed when `installing`).
    pub available: Option<String>,
    pub last_check_unix: i64,
    pub last_error: Option<String>,
    pub installing: bool,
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
    #[serde(default)]
    pub update: UpdateStatus,
    /// Name of the signed-in user, once known.
    #[serde(default)]
    pub user_name: Option<String>,
    /// Synced files and their total size.
    #[serde(default)]
    pub files: u64,
    #[serde(default)]
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcResponse {
    Pong,
    Status(Box<DaemonStatusReport>),
    ShareLink { url: String },
    Versions { items: Vec<oc_protocol::recovery::VersionInfo> },
    Trash { items: Vec<oc_protocol::recovery::TrashItem> },
    /// A local path (downloaded version, restored item).
    Path { path: String },
    Ok,
    Error { message: String },
}

/// Largest request or response line accepted on the IPC channel.
pub const MAX_IPC_LINE: u64 = 16 * 1024 * 1024;
/// Longest an IPC exchange may take.
pub const IPC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// File holding the secret every IPC request must start with. It lives in the user's profile
/// (readable by that user only), so other local users and processes running as another user
/// cannot drive the daemon (pause it, quit it, create share links...).
pub fn ipc_secret_path() -> std::path::PathBuf {
    crate::config::AppConfig::default_config_dir().join("ipc.secret")
}

/// Creates a fresh secret for this daemon run.
pub fn create_ipc_secret() -> std::io::Result<String> {
    let secret = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let path = ipc_secret_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, &secret)?;
    std::fs::rename(&tmp, &path)?;
    Ok(secret)
}

pub fn read_ipc_secret() -> Option<String> {
    std::fs::read_to_string(ipc_secret_path())
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Constant-time comparison (no early exit revealing how much of the secret matched).
pub fn secret_matches(expected: &str, given: &str) -> bool {
    expected.len() == given.len()
        && expected.bytes().zip(given.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

/// Sends one request to the local daemon: `<secret> <json>\n`, answer: `<json>\n`.
pub async fn send_request(port: u16, req: &IpcRequest) -> std::io::Result<IpcResponse> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let invalid = |e: String| std::io::Error::new(std::io::ErrorKind::InvalidData, e);
    let secret = read_ipc_secret()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "daemon secret not found"))?;
    let exchange = async {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        let json = serde_json::to_string(req).map_err(|e| invalid(e.to_string()))?;
        stream.write_all(format!("{secret} {json}\n").as_bytes()).await?;
        let mut line = String::new();
        BufReader::new(stream.take(MAX_IPC_LINE)).read_line(&mut line).await?;
        serde_json::from_str::<IpcResponse>(line.trim()).map_err(|e| invalid(e.to_string()))
    };
    // A configuration reload stops and restarts the engine: allow it more time.
    let limit = match req {
        IpcRequest::ReloadConfig | IpcRequest::CreateShare { .. } => IPC_TIMEOUT * 8,
        _ => IPC_TIMEOUT,
    };
    tokio::time::timeout(limit, exchange)
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "daemon did not answer"))?
}
