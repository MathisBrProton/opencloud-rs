use std::sync::Arc;

use oc_core::engine::EngineSnapshot;
use oc_core::ipc_types::{DaemonStatusReport, IpcRequest, IpcResponse};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use crate::runtime::DaemonRuntime;

/// Starts a lightweight localhost-only JSON-lines IPC server for `opencloud-rs` CLI and `opencloud-rs-ui`.
pub async fn run_ipc_server(port: u16, runtime: Arc<DaemonRuntime>) {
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
        tokio::select! {
            _ = runtime.app_cancel.cancelled() => return,
            accept_res = listener.accept() => {
                let Ok((mut stream, _)) = accept_res else {
                    continue;
                };
                let rt = runtime.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.split();
                    let mut line = String::new();
                    let mut buf_reader = BufReader::new(reader);
                    if buf_reader.read_line(&mut line).await.is_ok() {
                        let resp = match serde_json::from_str::<IpcRequest>(line.trim()) {
                            Ok(req) => handle_request(&rt, req).await,
                            Err(err) => IpcResponse::Error {
                                message: format!("invalid request: {err}"),
                            },
                        };
                        if let Ok(json) = serde_json::to_string(&resp) {
                            let _ = writer.write_all(json.as_bytes()).await;
                            let _ = writer.write_all(b"\n").await;
                        }
                    }
                });
            }
        }
    }
}

async fn handle_request(rt: &Arc<DaemonRuntime>, req: IpcRequest) -> IpcResponse {
    match req {
        IpcRequest::Ping => IpcResponse::Pong,
        IpcRequest::Status => {
            let cfg = rt.config.read().await.clone();
            let eng_opt = rt.engine.read().await.clone();
            let (snapshot, paused, recent_activity) = if let Some(eng) = eng_opt {
                (
                    rt.status_rx.borrow().clone(),
                    eng.is_paused(),
                    eng.activity.recent(60),
                )
            } else {
                (EngineSnapshot::default(), false, Vec::new())
            };
            let conflicts = rt.db.list_unresolved_conflicts().unwrap_or_default();
            let report = DaemonStatusReport {
                pid: std::process::id(),
                rss_mb: current_process_rss_mb(),
                logged_in: cfg.account.is_some(),
                server_url: cfg.account.as_ref().map(|a| a.server_url.clone()),
                paused,
                snapshot,
                spaces: cfg.spaces,
                recent_activity,
                conflicts,
                performance: cfg.performance,
            };
            IpcResponse::Status(Box::new(report))
        }
        IpcRequest::SyncNow => {
            if let Some(eng) = rt.engine.read().await.as_ref() {
                eng.trigger_sync();
            }
            IpcResponse::Ok
        }
        IpcRequest::SetPaused { paused } => {
            if let Some(eng) = rt.engine.read().await.as_ref() {
                eng.set_paused(paused);
            }
            IpcResponse::Ok
        }
        IpcRequest::ResolveConflict { id } => match rt.db.resolve_conflict(id) {
            Ok(()) => IpcResponse::Ok,
            Err(e) => IpcResponse::Error {
                message: e.to_string(),
            },
        },
        IpcRequest::CreateShare { local_path } => {
            match rt.create_share_for_path(&local_path).await {
                Ok(url) => IpcResponse::ShareLink { url },
                Err(e) => IpcResponse::Error {
                    message: e.to_string(),
                },
            }
        }
        IpcRequest::ReloadConfig => match rt.start_or_reload_engine().await {
            Ok(()) => IpcResponse::Ok,
            Err(e) => IpcResponse::Error {
                message: e.to_string(),
            },
        },
        IpcRequest::Quit => {
            rt.app_cancel.cancel();
            IpcResponse::Ok
        }
    }
}

pub async fn send_ipc(port: u16, req: &IpcRequest) -> anyhow::Result<IpcResponse> {
    let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).await?;
    let json = serde_json::to_string(req)?;
    stream.write_all(json.as_bytes()).await?;
    stream.write_all(b"\n").await?;

    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    reader.read_line(&mut resp_line).await?;
    let resp: IpcResponse = serde_json::from_str(resp_line.trim())?;
    Ok(resp)
}

pub async fn ping_daemon(port: u16) -> bool {
    matches!(
        tokio::time::timeout(
            tokio::time::Duration::from_millis(400),
            send_ipc(port, &IpcRequest::Ping),
        )
        .await,
        Ok(Ok(IpcResponse::Pong))
    )
}

pub async fn query_status(port: u16) -> anyhow::Result<DaemonStatusReport> {
    match send_ipc(port, &IpcRequest::Status).await? {
        IpcResponse::Status(report) => Ok(*report),
        IpcResponse::Error { message } => anyhow::bail!(message),
        _ => anyhow::bail!("unexpected IPC response"),
    }
}

pub fn trim_working_set() {
    #[cfg(windows)]
    {
        use windows::Win32::System::ProcessStatus::K32EmptyWorkingSet;
        use windows::Win32::System::Threading::GetCurrentProcess;
        // SAFETY: `GetCurrentProcess()` returns a valid pseudo-handle for the current process.
        unsafe {
            let _ = K32EmptyWorkingSet(GetCurrentProcess());
        }
    }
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
        let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb).is_ok() };
        if ok {
            return pmc.WorkingSetSize as f64 / (1024.0 * 1024.0);
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(statm) = std::fs::read_to_string("/proc/self/statm") {
            if let Some(pages) = statm
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u64>().ok())
            {
                return (pages * 4096) as f64 / (1024.0 * 1024.0);
            }
        }
    }
    0.0
}
