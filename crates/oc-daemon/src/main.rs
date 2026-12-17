use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use oc_core::config::{AccountConfig, AppConfig, SpaceSyncConfig, SyncMode};
use oc_core::db::SyncDb;
use oc_core::ipc_types::{IpcRequest, IpcResponse};
use oc_core::win_integration::{
    copy_to_clipboard, set_autostart, set_context_menu, set_thumbnail_provider,
};
use oc_daemon::ipc::{run_ipc_server, send_ipc};
use oc_daemon::runtime::{spawn_ui_window, DaemonRuntime};
use oc_daemon::thumb_pipe::run_thumbnail_pipe_server;
use oc_daemon::tray;
use oc_protocol::auth::{
    discover_oidc, discover_webfinger, login_interactive, save_tokens_to_keyring, TokenManager,
};
use oc_protocol::{build_http_client, normalize_server_url, probe_http3};
use oc_protocol::capabilities::fetch_capabilities;
use oc_protocol::graph::{create_public_link, list_spaces};
use oc_protocol::sse::OPENCLOUD_SSE_PATH;
use oc_vfs_win::{register_sync_root, unregister_sync_root, unregister_sync_root_by_id};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(name = "opencloud-rs", version, about = "Ultra-lightweight native Rust OpenCloud Desktop client")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Inspect an OpenCloud server (WebFinger, OIDC, Capabilities, SSE route)
    Probe { server_url: String },
    /// Authenticate interactively via OIDC PKCE and store tokens in OS keyring
    Login { server_url: String },
    /// List available OpenCloud Spaces for the authenticated account
    Spaces,
    /// Configure a Space to synchronize locally or via Windows CFAPI VFS
    AddSpace {
        #[arg(long)]
        space_id: String,
        #[arg(long)]
        path: PathBuf,
        #[arg(long, default_value = "local")]
        mode: String,
    },
    /// Run synchronization (one-shot or continuous foreground)
    Sync {
        #[arg(long)]
        once: bool,
    },
    /// Run background daemon with native system tray icon and local IPC
    Daemon,
    /// Open the native desktop GUI window
    Ui,
    /// Query status of a running opencloud-rs daemon
    Status,
    /// Pause background synchronization
    Pause,
    /// Resume background synchronization
    Resume,
    /// Stop the running daemon (e.g. before an update)
    Quit,
    /// Create and print a public share link for a synced local file
    Share {
        file: PathBuf,
        #[arg(long)]
        copy: bool,
    },
    /// Enable or disable automatic startup with Windows
    Autostart {
        #[command(subcommand)]
        action: ToggleAction,
    },
    /// Install or remove the Windows Explorer right-click share menu
    ContextMenu {
        #[command(subcommand)]
        action: InstallAction,
    },
    /// Install or remove the Windows VFS remote thumbnail shell extension
    Thumbnails {
        #[command(subcommand)]
        action: InstallAction,
    },
    /// Show a Windows notification (used by the app; opens `open` when clicked)
    #[command(hide = true)]
    Notify {
        #[arg(long)]
        title: String,
        #[arg(long)]
        body: String,
        #[arg(long, default_value = "opencloud-rs:activity")]
        open: String,
    },
    /// Manage Windows Cloud Filter API (VFS) sync root registration
    Vfs {
        #[command(subcommand)]
        action: VfsCommand,
    },
}

#[derive(Subcommand)]
enum ToggleAction {
    Enable,
    Disable,
}

#[derive(Subcommand)]
enum InstallAction {
    Install,
    Uninstall,
}

#[derive(Subcommand)]
enum VfsCommand {
    Register {
        #[arg(long)]
        path: PathBuf,
        #[arg(long, default_value = "OpenCloud RS")]
        name: String,
    },
    Unregister {
        #[arg(long)]
        path: PathBuf,
    },
    UnregisterId {
        id: String,
    },
    /// Unregister the cloud folders of every VFS space of the configuration (uninstall)
    UnregisterAll,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    // The long-running commands also write the log file; one-shot commands only print.
    if matches!(cli.command, Commands::Daemon | Commands::Sync { .. }) {
        oc_daemon::logging::init(true);
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")))
            .init();
    }
    match cli.command {
        Commands::Probe { server_url } => cmd_probe(&server_url).await,
        Commands::Login { server_url } => cmd_login(&server_url).await,
        Commands::Spaces => cmd_spaces().await,
        Commands::AddSpace {
            space_id,
            path,
            mode,
        } => cmd_add_space(&space_id, path, &mode).await,
        Commands::Sync { once } => cmd_sync(once).await,
        Commands::Daemon => cmd_daemon().await,
        Commands::Ui => {
            spawn_ui_window();
            Ok(())
        }
        Commands::Status => cmd_status().await,
        Commands::Pause => cmd_set_paused(true).await,
        Commands::Resume => cmd_set_paused(false).await,
        Commands::Quit => {
            let cfg = AppConfig::load_or_default(&AppConfig::default_config_path())?;
            send_ipc(cfg.ipc_port, &IpcRequest::Quit).await.map(|_| ())
        }
        Commands::Share { file, copy } => cmd_share(file, copy).await,
        Commands::Notify { title, body, open } => {
            oc_core::win_integration::show_toast(&title, &body, &open)?;
            Ok(())
        }
        Commands::Autostart { action } => cmd_autostart(action),
        Commands::ContextMenu { action } => cmd_context_menu(action),
        Commands::Thumbnails { action } => cmd_thumbnails(action),
        Commands::Vfs { action } => cmd_vfs(action),
    }
}

async fn cmd_probe(server_url: &str) -> Result<()> {
    let http = build_http_client()?;
    let base = normalize_server_url(server_url)?;
    println!("Probing OpenCloud server: {base}");

    let wf = discover_webfinger(&http, &base).await?;
    println!("  WebFinger client_id : {}", wf.client_id);
    println!("  WebFinger scopes    : {}", wf.scopes.join(" "));
    println!("  OIDC issuer         : {}", wf.issuer);

    let oidc = discover_oidc(&http, &wf.issuer).await?;
    println!("  Auth endpoint       : {}", oidc.authorization_endpoint);
    println!("  Token endpoint      : {}", oidc.token_endpoint);

    let caps = fetch_capabilities(&http, &base, None).await?;
    println!(
        "  Server product      : {} {}",
        caps.product_name, caps.product_version
    );
    println!("  SSE supported       : {}", caps.support_sse);
    println!("  Fallback poll (s)   : {}", caps.poll_interval_secs);
    println!("  TUS max chunk       : {} bytes", caps.tus_max_chunk_size);
    println!("  Preferred checksum  : {:?}", caps.preferred_checksum);

    let sse_url = format!("{base}{OPENCLOUD_SSE_PATH}");
    let sse_resp = http.get(&sse_url).send().await?;
    println!(
        "  SSE route status    : {} (expected 401 when unauthenticated)",
        sse_resp.status()
    );
    let h3_ok = probe_http3(&base).await;
    println!(
        "  HTTP/3 (QUIC)       : {}",
        if h3_ok { "active" } else { "unavailable (HTTP/2 fallback)" }
    );
    Ok(())
}

async fn cmd_login(server_url: &str) -> Result<()> {
    let http = build_http_client()?;
    let base = normalize_server_url(server_url)?;
    let tokens = login_interactive(&http, &base).await?;
    save_tokens_to_keyring(&base, &tokens)?;

    let cfg_path = AppConfig::default_config_path();
    let mut cfg = AppConfig::load_or_default(&cfg_path)?;
    cfg.account = Some(AccountConfig {
        server_url: base.clone(),
        display_name: None,
    });
    cfg.save_atomic(&cfg_path)?;

    let _ = send_ipc(cfg.ipc_port, &IpcRequest::ReloadConfig).await;
    println!("Logged in to {base} and saved OIDC tokens to OS keyring.");
    println!("Config written to {}", cfg_path.display());
    Ok(())
}

async fn cmd_spaces() -> Result<()> {
    let cfg = AppConfig::load_or_default(&AppConfig::default_config_path())?;
    let account = cfg
        .account
        .context("no account configured; run `opencloud-rs login <url>` first")?;
    let http = build_http_client()?;
    let tokens = TokenManager::from_keyring(http.clone(), &account.server_url)?;
    let tok = tokens.access_token().await?;
    let spaces = list_spaces(&http, &account.server_url, &tok).await?;

    for sp in spaces {
        println!(
            "- {} [{}] id={} dav={}",
            sp.name, sp.drive_type, sp.id, sp.webdav_url
        );
    }
    Ok(())
}

async fn cmd_add_space(space_id: &str, path: PathBuf, mode_str: &str) -> Result<()> {
    let cfg_path = AppConfig::default_config_path();
    let mut cfg = AppConfig::load_or_default(&cfg_path)?;
    let account = cfg
        .account
        .as_ref()
        .context("no account configured; run `opencloud-rs login <url>` first")?;

    let mode = match mode_str.to_ascii_lowercase().as_str() {
        "local" => SyncMode::Local,
        "vfs" => SyncMode::Vfs,
        other => anyhow::bail!("invalid mode '{other}', expected 'local' or 'vfs'"),
    };

    let http = build_http_client()?;
    let tokens = TokenManager::from_keyring(http.clone(), &account.server_url)?;
    let tok = tokens.access_token().await?;
    let spaces = list_spaces(&http, &account.server_url, &tok).await?;
    let space = spaces
        .into_iter()
        .find(|s| s.id == space_id)
        .with_context(|| format!("space '{space_id}' not found on server"))?;

    cfg.spaces.retain(|s| s.space_id != space_id);
    cfg.spaces.push(SpaceSyncConfig {
        space_id: space.id,
        name: space.name.clone(),
        local_path: path.clone(),
        dav_url: space.webdav_url,
        mode,
        paused: false,
    });
    cfg.save_atomic(&cfg_path)?;
    let _ = send_ipc(cfg.ipc_port, &IpcRequest::ReloadConfig).await;
    println!(
        "Added space '{}' -> {} (mode={mode_str})",
        space.name,
        path.display()
    );
    Ok(())
}

async fn cmd_sync(once: bool) -> Result<()> {
    let _instance = oc_daemon::runtime::acquire_engine_instance()
        .context("OpenCloud RS est déjà en cours d'exécution : quittez-le d'abord (menu de la zone de notification)")?;
    let cfg = AppConfig::load_or_default(&AppConfig::default_config_path())?;
    let account = cfg
        .account
        .as_ref()
        .context("no account configured; run `opencloud-rs login <url>` first")?;
    let http = build_http_client()?;
    let tokens = TokenManager::from_keyring(http.clone(), &account.server_url)?;
    let db = SyncDb::open(&AppConfig::default_db_path())?;
    let mut engine = oc_core::engine::SyncEngine::new(http, cfg.clone(), db, tokens);
    for sp in &cfg.spaces {
        if sp.mode == SyncMode::Vfs {
            engine.set_space_backend(
                &sp.space_id,
                std::sync::Arc::new(oc_vfs_win::VfsSyncBackend::new(
                    &sp.space_id,
                    engine.echo.clone(),
                )),
            );
        }
    }

    if once {
        let stats = engine.sync_all_once(false).await?;
        for s in stats {
            println!(
                "Synced: actions={} propfinds={} skipped={}",
                s.actions_executed, s.propfind_requests, s.skipped_unchanged
            );
        }
        return Ok(());
    }

    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        c2.cancel();
    });
    engine.run_forever(cancel).await?;
    Ok(())
}

async fn cmd_daemon() -> Result<()> {
    let _instance = oc_daemon::runtime::acquire_engine_instance()
        .context("OpenCloud RS est déjà en cours d'exécution")?;
    let cfg = AppConfig::load_or_default(&AppConfig::default_config_path())?;
    let db = SyncDb::open(&AppConfig::default_db_path())?;
    let runtime = DaemonRuntime::new(cfg.clone(), db)?;
    runtime.start_or_reload_engine().await?;

    let ipc_rt = runtime.clone();
    let ipc_port = cfg.ipc_port;
    tokio::spawn(async move {
        run_ipc_server(ipc_port, ipc_rt).await;
    });

    let thumb_rt = runtime.clone();
    tokio::spawn(async move {
        run_thumbnail_pipe_server(thumb_rt).await;
    });

    oc_daemon::updater::spawn_updater(runtime.clone());
    let tray_handle = tray::spawn_tray_thread(runtime.clone());

    let sig_cancel = runtime.app_cancel.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        sig_cancel.cancel();
    });

    runtime.app_cancel.cancelled().await;
    runtime.stop_engine().await;
    tokio::task::spawn_blocking(move || tray::join_tray(tray_handle)).await.ok();
    Ok(())
}

async fn cmd_status() -> Result<()> {
    let cfg = AppConfig::load_or_default(&AppConfig::default_config_path())?;
    let report = oc_daemon::ipc::query_status(cfg.ipc_port)
        .await
        .context("could not connect to running opencloud-rs daemon")?;
    println!("opencloud-rs daemon (PID {})", report.pid);
    println!("  RAM (RSS)       : {:.2} MB", report.rss_mb);
    println!("  Logged in       : {}", report.logged_in);
    println!("  State           : {:?}", report.snapshot.state);
    println!(
        "  Transport       : {}",
        if report.snapshot.http3_active {
            "HTTP/3 (QUIC)"
        } else {
            "HTTP/2"
        }
    );
    println!("  SSE real-time   : {}", report.snapshot.sse_connected);
    println!("  Active transfers: {}", report.snapshot.active_transfers);
    println!("  Failing items   : {}", report.snapshot.failed_items);
    println!("  Total synced ops: {}", report.snapshot.total_synced_ops);
    println!("  Conflicts       : {}", report.snapshot.conflict_count);
    println!("  Last sync (ms)  : {}", report.snapshot.last_sync_duration_ms);
    if let Some(err) = report.snapshot.last_error {
        println!("  Last error      : {err}");
    }
    Ok(())
}

async fn cmd_set_paused(paused: bool) -> Result<()> {
    let cfg = AppConfig::load_or_default(&AppConfig::default_config_path())?;
    match send_ipc(cfg.ipc_port, &IpcRequest::SetPaused { paused }).await? {
        IpcResponse::Ok => {
            println!("{}", if paused { "Paused" } else { "Resumed" });
            Ok(())
        }
        IpcResponse::Error { message } => anyhow::bail!(message),
        _ => anyhow::bail!("unexpected IPC response"),
    }
}

async fn cmd_share(file: PathBuf, copy: bool) -> Result<()> {
    let cfg = AppConfig::load_or_default(&AppConfig::default_config_path())?;
    let account = cfg
        .account
        .as_ref()
        .context("no account configured; run `opencloud-rs login <url>` first")?;

    // A running daemon creates the link with its own session: two processes refreshing the
    // same OIDC token could log each other out. Locally only when it is not running.
    let req = IpcRequest::CreateShare { local_path: file.to_string_lossy().into_owned(), options: None };
    match send_ipc(cfg.ipc_port, &req).await {
        Ok(IpcResponse::ShareLink { url }) => {
            if copy {
                copy_to_clipboard(&url)?;
            }
            println!("{url}");
            return Ok(());
        }
        Ok(IpcResponse::Error { message }) => anyhow::bail!(message),
        _ => {}
    }

    let abs_file = std::fs::canonicalize(&file)?;
    let (space, rel_path) = cfg
        .spaces
        .iter()
        .find_map(|sp| {
            let abs_root = std::fs::canonicalize(&sp.local_path).ok()?;
            let rel = abs_file.strip_prefix(abs_root).ok()?;
            Some((sp, rel.to_string_lossy().replace('\\', "/")))
        })
        .context("file is not inside any configured sync space")?;

    let http = build_http_client()?;
    let tokens = TokenManager::from_keyring(http.clone(), &account.server_url)?;
    let tok = tokens.access_token().await?;
    let link =
        create_public_link(&http, &account.server_url, &tok, &space.space_id, &rel_path).await?;
    if copy {
        copy_to_clipboard(&link)?;
    }
    println!("{link}");
    Ok(())
}

fn cmd_autostart(action: ToggleAction) -> Result<()> {
    let cur = std::env::current_exe()?;
    let app_name = if cfg!(windows) {
        "opencloud-rs-app.exe"
    } else {
        "opencloud-rs-app"
    };
    let app_exe = cur
        .parent()
        .map(|p| p.join(app_name))
        .filter(|p| p.exists())
        .unwrap_or(cur);
    let enabled = matches!(action, ToggleAction::Enable);
    set_autostart(enabled, &app_exe)?;
    println!(
        "Autostart {} ({})",
        if enabled { "enabled" } else { "disabled" },
        app_exe.display()
    );
    Ok(())
}

fn cmd_context_menu(action: InstallAction) -> Result<()> {
    let cli_exe = std::env::current_exe()?;
    let enabled = matches!(action, InstallAction::Install);
    let cfg = AppConfig::load_or_default(&AppConfig::default_config_path())?;
    let roots: Vec<PathBuf> = cfg.spaces.iter().map(|s| s.local_path.clone()).collect();
    if enabled && roots.is_empty() {
        anyhow::bail!("no synced folder yet: the menu is limited to synced folders");
    }
    set_context_menu(enabled, &cli_exe, &roots)?;
    println!(
        "Explorer context menu {}",
        if enabled { "installed" } else { "removed" }
    );
    Ok(())
}

fn cmd_thumbnails(action: InstallAction) -> Result<()> {
    let cli_exe = std::env::current_exe()?;
    let dll_path = cli_exe
        .parent()
        .map(|p| p.join("opencloud-rs-thumb.dll"))
        .unwrap_or_else(|| PathBuf::from("opencloud-rs-thumb.dll"));
    let cfg = AppConfig::load_or_default(&AppConfig::default_config_path())?;
    let vfs_paths: Vec<PathBuf> = cfg
        .spaces
        .iter()
        .filter(|s| s.mode == SyncMode::Vfs)
        .map(|s| s.local_path.clone())
        .collect();
    let enabled = matches!(action, InstallAction::Install);
    if enabled && !dll_path.exists() {
        anyhow::bail!("thumbnail DLL not found at {}", dll_path.display());
    }
    set_thumbnail_provider(enabled, &dll_path, &vfs_paths)?;
    println!(
        "Windows VFS thumbnail provider {} ({})",
        if enabled { "installed" } else { "removed" },
        dll_path.display()
    );
    Ok(())
}

fn cmd_vfs(action: VfsCommand) -> Result<()> {
    match action {
        VfsCommand::Register { path, name } => {
            register_sync_root(&path, "opencloud-rs", &name)?;
            println!("Registered Windows CFAPI sync root at {}", path.display());
        }
        VfsCommand::Unregister { path } => {
            unregister_sync_root(&path, None)?;
            println!("Unregistered Windows CFAPI sync root at {}", path.display());
        }
        VfsCommand::UnregisterId { id } => {
            unregister_sync_root_by_id(&id)?;
            println!("Unregistered Windows CFAPI sync root id {id}");
        }
        VfsCommand::UnregisterAll => {
            let cfg = AppConfig::load_or_default(&AppConfig::default_config_path())?;
            for sp in cfg.spaces.iter().filter(|s| s.mode == SyncMode::Vfs) {
                match oc_vfs_win::unregister_sync_root(&sp.local_path, Some(&sp.space_id)) {
                    Ok(()) => println!("Unregistered cloud folder {}", sp.local_path.display()),
                    Err(e) => eprintln!("Could not unregister {}: {e}", sp.local_path.display()),
                }
            }
        }
    }
    Ok(())
}
