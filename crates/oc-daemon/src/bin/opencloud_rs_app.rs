#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use anyhow::Result;
use oc_core::config::AppConfig;
use oc_core::db::SyncDb;
use oc_daemon::ipc::{ping_daemon, run_ipc_server};
use oc_daemon::runtime::{spawn_ui_window, DaemonRuntime};
use oc_daemon::thumb_pipe::run_thumbnail_pipe_server;
use oc_daemon::tray;
use tracing_subscriber::EnvFilter;

fn main() -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(4)
        .thread_stack_size(512 * 1024)
        .enable_all()
        .build()?;
    rt.block_on(async_main())
}

async fn async_main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cfg = AppConfig::load_or_default(&AppConfig::default_config_path())?;
    let no_auto_ui = std::env::var_os("OC_NO_AUTO_UI").is_some();

    // Single-instance check: if daemon is already running, just open the GUI window and exit.
    if ping_daemon(cfg.ipc_port).await {
        if !no_auto_ui {
            spawn_ui_window();
        }
        return Ok(());
    }

    let db = SyncDb::open(&AppConfig::default_db_path())?;
    let runtime = DaemonRuntime::new(cfg.clone(), db)?;
    let _ = runtime.start_or_reload_engine().await;

    let ipc_rt = runtime.clone();
    let ipc_port = cfg.ipc_port;
    tokio::spawn(async move {
        run_ipc_server(ipc_port, ipc_rt).await;
    });

    let thumb_rt = runtime.clone();
    tokio::spawn(async move {
        run_thumbnail_pipe_server(thumb_rt).await;
    });

    tray::spawn_tray_thread(runtime.clone());

    // On first run (not logged in or no space configured), open the onboarding GUI automatically.
    if !no_auto_ui && (cfg.account.is_none() || cfg.spaces.is_empty()) {
        spawn_ui_window();
    }

    let sig_cancel = runtime.app_cancel.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        sig_cancel.cancel();
    });

    runtime.app_cancel.cancelled().await;
    runtime.stop_engine().await;
    Ok(())
}
