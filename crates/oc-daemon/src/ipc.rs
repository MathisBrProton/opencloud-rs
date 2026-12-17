use std::sync::Arc;

use oc_core::ipc_types::{
    create_ipc_secret, secret_matches, send_request, DaemonStatusReport, IpcRequest, IpcResponse,
    IPC_TIMEOUT,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use crate::runtime::DaemonRuntime;

/// Starts the localhost-only JSON-lines IPC server for the `opencloud-rs` CLI and the UI.
/// Every request must start with the per-run secret (see `ipc_secret_path`).
pub async fn run_ipc_server(port: u16, runtime: Arc<DaemonRuntime>) {
    let secret = match create_ipc_secret() {
        Ok(s) => Arc::new(s),
        Err(err) => {
            tracing::error!("could not create the IPC secret: {err}");
            return;
        }
    };
    let addr = format!("127.0.0.1:{port}");
    let listener = match TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(err) => {
            tracing::warn!("could not bind IPC server on {addr}: {err}");
            return;
        }
    };
    tracing::debug!("IPC listening on {addr}");

    // Bounded number of clients served at once: a local process opening connections in a
    // loop must not exhaust the daemon.
    let slots = Arc::new(tokio::sync::Semaphore::new(16));
    loop {
        tokio::select! {
            _ = runtime.app_cancel.cancelled() => return,
            accept_res = listener.accept() => {
                let Ok((stream, _)) = accept_res else {
                    continue;
                };
                let Ok(slot) = slots.clone().try_acquire_owned() else {
                    continue; // Busy: dropping the connection is the answer.
                };
                let rt = runtime.clone();
                let secret = secret.clone();
                tokio::spawn(async move {
                    let _slot = slot;
                    serve_one(stream, rt, &secret).await;
                });
            }
        }
    }
}

/// Largest request line: requests are tiny; only responses (status) can be large.
const MAX_REQUEST_LINE: u64 = 64 * 1024;

async fn serve_one(mut stream: TcpStream, rt: Arc<DaemonRuntime>, secret: &str) {
    let (reader, mut writer) = stream.split();
    // Socket reads and writes are time-bounded; the request itself is not (a configuration
    // reload must never be cut in the middle).
    let mut line = String::new();
    let mut reader = BufReader::new(reader.take(MAX_REQUEST_LINE));
    if !matches!(
        tokio::time::timeout(IPC_TIMEOUT, reader.read_line(&mut line)).await,
        Ok(Ok(_))
    ) {
        return;
    }
    let resp = match line.trim().split_once(' ') {
        Some((given, json)) if secret_matches(secret, given) => {
            match serde_json::from_str::<IpcRequest>(json) {
                Ok(req) => handle_request(&rt, req).await,
                Err(err) => IpcResponse::Error {
                    message: format!("invalid request: {err}"),
                },
            }
        }
        _ => IpcResponse::Error {
            message: "unauthorized".into(),
        },
    };
    if let Ok(mut json) = serde_json::to_string(&resp) {
        json.push('\n');
        let _ = tokio::time::timeout(IPC_TIMEOUT, writer.write_all(json.as_bytes())).await;
    }
}

async fn handle_request(rt: &Arc<DaemonRuntime>, req: IpcRequest) -> IpcResponse {
    match req {
        IpcRequest::Ping => IpcResponse::Pong,
        IpcRequest::Status => {
            let cfg = rt.config.read().await.clone();
            let eng_opt = rt.engine.read().await.clone();
            // The published status is the truth even without an engine: a start-up failure
            // (not logged in, official client running) is reported there, never as "Idle".
            let snapshot = rt.status_rx.borrow().clone();
            let (paused, recent_activity) = match eng_opt {
                Some(eng) => (eng.is_paused(), eng.activity.recent(60)),
                None => (false, Vec::new()),
            };
            let conflicts = rt.db.list_unresolved_conflicts().unwrap_or_default();
            let (files, bytes) = rt.db.totals().unwrap_or_default();
            let user_name = rt.user_name(cfg.account.as_ref().map(|a| a.server_url.clone())).await;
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
                update: rt.update_status.lock().unwrap().clone(),
                user_name,
                files,
                bytes,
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
        IpcRequest::ResolveConflict { id, choice } => match rt.resolve_conflict(id, choice).await {
            Ok(()) => IpcResponse::Ok,
            Err(e) => IpcResponse::Error {
                message: e.to_string(),
            },
        },
        IpcRequest::ListVersions { local_path } => match rt.list_versions(&local_path).await {
            Ok(items) => IpcResponse::Versions { items },
            Err(e) => IpcResponse::Error { message: format!("{e:#}") },
        },
        IpcRequest::OpenVersion { local_path, key } => match rt.open_version(&local_path, &key).await {
            Ok(path) => IpcResponse::Path { path: path.display().to_string() },
            Err(e) => IpcResponse::Error { message: format!("{e:#}") },
        },
        IpcRequest::RestoreVersion { local_path, key } => match rt.restore_version(&local_path, &key).await {
            Ok(()) => IpcResponse::Ok,
            Err(e) => IpcResponse::Error { message: format!("{e:#}") },
        },
        IpcRequest::ListTrash { local_path } => match rt.list_trash(&local_path).await {
            Ok(items) => IpcResponse::Trash { items },
            Err(e) => IpcResponse::Error { message: format!("{e:#}") },
        },
        IpcRequest::RestoreTrash { local_path, key, original_location } => {
            match rt.restore_trash(&local_path, &key, &original_location).await {
                Ok(path) => IpcResponse::Path { path: path.display().to_string() },
                Err(e) => IpcResponse::Error { message: format!("{e:#}") },
            }
        }
        IpcRequest::CreateShare { local_path, options } => {
            match rt.create_share_for_path(&local_path, options.unwrap_or_default()).await {
                Ok(url) => IpcResponse::ShareLink { url },
                Err(e) => IpcResponse::Error {
                    message: e.to_string(),
                },
            }
        }
        IpcRequest::ReloadConfig => {
            let was_enabled = rt.config.read().await.update.enabled;
            let res = rt.start_or_reload_engine().await;
            // Automatic installs just turned on: a version already found is installed now,
            // not at the next check 12 hours later.
            if !was_enabled && rt.config.read().await.update.enabled && rt.update_status.lock().unwrap().available.is_some() {
                rt.update_now.notify_one();
            }
            match res {
                Ok(()) => IpcResponse::Ok,
                Err(e) => IpcResponse::Error { message: e.to_string() },
            }
        }
        IpcRequest::CheckUpdate => {
            rt.update_now.notify_one();
            IpcResponse::Ok
        }
        IpcRequest::Quit => {
            rt.app_cancel.cancel();
            IpcResponse::Ok
        }
    }
}

pub async fn send_ipc(port: u16, req: &IpcRequest) -> anyhow::Result<IpcResponse> {
    Ok(send_request(port, req).await?)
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
