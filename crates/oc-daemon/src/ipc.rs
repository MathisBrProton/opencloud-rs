use std::sync::Arc;

use oc_core::engine::{EngineSnapshot, SyncEngine};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatusReport {
    pub pid: u32,
    pub rss_mb: f64,
    pub snapshot: EngineSnapshot,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum IpcRequest {
    Status,
    SyncNow,
}

/// Starts a lightweight localhost-only JSON-lines IPC server for `opencloud-rs status`.
pub async fn run_ipc_server(
    port: u16,
    engine: Arc<SyncEngine>,
    status_rx: watch::Receiver<EngineSnapshot>,
) {
    let addr = format!("127.0.0.1:{port}");
    let listener = match TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(err) => {
            tracing::warn!("could not bind IPC server on {addr}: {err}");
            return;
        }
    };
    tracing::debug!("IPC listening on {addr}");

    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            continue;
        };
        let eng = engine.clone();
        let rx = status_rx.clone();
        tokio::spawn(async move {
            let (reader, mut writer) = stream.split();
            let mut line = String::new();
            let mut buf_reader = BufReader::new(reader);
            if buf_reader.read_line(&mut line).await.is_ok() {
                if let Ok(req) = serde_json::from_str::<IpcRequest>(line.trim()) {
                    match req {
                        IpcRequest::Status => {
                            let report = DaemonStatusReport {
                                pid: std::process::id(),
                                rss_mb: current_process_rss_mb(),
                                snapshot: rx.borrow().clone(),
                            };
                            if let Ok(json) = serde_json::to_string(&report) {
                                let _ = writer.write_all(json.as_bytes()).await;
                                let _ = writer.write_all(b"\n").await;
                            }
                        }
                        IpcRequest::SyncNow => {
                            eng.trigger_sync();
                            let _ = writer.write_all(b"{\"ok\":true}\n").await;
                        }
                    }
                }
            }
        });
    }
}

pub async fn query_status(port: u16) -> anyhow::Result<DaemonStatusReport> {
    let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).await?;
    let req = serde_json::to_string(&IpcRequest::Status)?;
    stream.write_all(req.as_bytes()).await?;
    stream.write_all(b"\n").await?;

    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    reader.read_line(&mut resp).await?;
    let report: DaemonStatusReport = serde_json::from_str(resp.trim())?;
    Ok(report)
}

pub fn current_process_rss_mb() -> f64 {
    #[cfg(windows)]
    {
        use windows::Win32::System::ProcessStatus::{
            GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
        };
        use windows::Win32::System::Threading::GetCurrentProcess;

        let mut pmc = PROCESS_MEMORY_COUNTERS {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            ..Default::default()
        };
        // SAFETY: `pmc` is initialized with its exact struct size and `GetCurrentProcess()` returns a valid pseudo-handle.
        let ok = unsafe {
            GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb).is_ok()
        };
        if ok {
            return pmc.WorkingSetSize as f64 / (1024.0 * 1024.0);
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(statm) = std::fs::read_to_string("/proc/self/statm") {
            if let Some(pages) = statm.split_whitespace().nth(1).and_then(|s| s.parse::<u64>().ok()) {
                return (pages * 4096) as f64 / (1024.0 * 1024.0);
            }
        }
    }
    0.0
}
