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
