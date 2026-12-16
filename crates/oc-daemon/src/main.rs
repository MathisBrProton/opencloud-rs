mod ipc;
mod tray;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use oc_core::backend::SyncBackend;
use oc_core::config::{AccountConfig, AppConfig, SpaceSyncConfig, SyncMode};
use oc_core::db::SyncDb;
use oc_core::engine::SyncEngine;
use oc_protocol::auth::{
    discover_oidc, discover_webfinger, login_interactive, save_tokens_to_keyring, TokenManager,
};
use oc_protocol::build_http_client;
use oc_protocol::capabilities::fetch_capabilities;
use oc_protocol::graph::{create_public_link, list_spaces};
use oc_protocol::normalize_server_url;
use oc_protocol::sse::OPENCLOUD_SSE_PATH;
use oc_vfs_win::{register_sync_root, unregister_sync_root, VfsSyncBackend};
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
    Probe {
        server_url: String,
    },
    /// Authenticate interactively via OIDC PKCE and store tokens in OS keyring
    Login {
        server_url: String,
    },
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
    /// Query status of a running opencloud-rs daemon
    Status,
    /// Create and print a public share link for a synced local file
    Share {
        file: PathBuf,
    },
    /// Manage Windows Cloud Filter API (VFS) sync root registration
    Vfs {
        #[command(subcommand)]
        action: VfsCommand,
    },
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
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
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
        Commands::Status => cmd_status().await,
        Commands::Share { file } => cmd_share(file).await,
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
    println!(
        "Added space '{}' -> {} (mode={mode_str})",
        space.name,
        path.display()
    );
    Ok(())
}

fn build_engine(
    http: reqwest::Client,
    cfg: AppConfig,
    db: SyncDb,
    tokens: TokenManager,
) -> SyncEngine {
    let mut engine = SyncEngine::new(http, cfg.clone(), db, tokens);
    for sp in &cfg.spaces {
        if sp.mode == SyncMode::Vfs {
            let backend: Arc<dyn SyncBackend> =
                Arc::new(VfsSyncBackend::new(&sp.space_id, engine.echo.clone()));
            engine.set_space_backend(&sp.space_id, backend);
        }
    }
    engine
}

async fn cmd_sync(once: bool) -> Result<()> {
    let cfg = AppConfig::load_or_default(&AppConfig::default_config_path())?;
    let account = cfg
        .account
        .as_ref()
        .context("no account configured; run `opencloud-rs login <url>` first")?;
    let http = build_http_client()?;
    let tokens = TokenManager::from_keyring(http.clone(), &account.server_url)?;
    let db = SyncDb::open(&AppConfig::default_db_path())?;
    let engine = build_engine(http, cfg, db, tokens);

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
    let cfg = AppConfig::load_or_default(&AppConfig::default_config_path())?;
    let account = cfg
        .account
        .as_ref()
        .context("no account configured; run `opencloud-rs login <url>` first")?;
    let http = build_http_client()?;
    let tokens = TokenManager::from_keyring(http.clone(), &account.server_url)?;
    let db = SyncDb::open(&AppConfig::default_db_path())?;

    let vfs_roots: Vec<(PathBuf, String, String)> = cfg
        .spaces
        .iter()
        .filter(|s| s.mode == SyncMode::Vfs && !s.paused)
        .map(|s| (s.local_path.clone(), s.space_id.clone(), s.dav_url.clone()))
        .collect();

    let ipc_port = cfg.ipc_port;
    let default_folder = cfg.spaces.first().map(|s| s.local_path.clone());
    let engine = Arc::new(build_engine(http.clone(), cfg, db, tokens.clone()));

    // Connect CFAPI hydration sessions for any VFS-enabled spaces.
    #[cfg(windows)]
    let mut _vfs_sessions = Vec::new();
    #[cfg(windows)]
    {
        let mut space_dav_urls = HashMap::new();
        for (_, sid, dav) in &vfs_roots {
            space_dav_urls.insert(sid.clone(), dav.clone());
        }
        let handle = tokio::runtime::Handle::current();
        for (root, _, _) in &vfs_roots {
            let sess = oc_vfs_win::CfapiSession::connect(
                root,
                handle.clone(),
                http.clone(),
                tokens.clone(),
                space_dav_urls.clone(),
            )?;
            _vfs_sessions.push(sess);
        }
    }
    #[cfg(not(windows))]
    let _ = vfs_roots;

    let status_rx = engine.subscribe_status();
    let ipc_engine = engine.clone();
    tokio::spawn(async move {
        ipc::run_ipc_server(ipc_port, ipc_engine, status_rx).await;
    });

    let cancel = CancellationToken::new();
    let tray_cancel = cancel.clone();
    tray::spawn_tray_thread(engine.clone(), default_folder, move || {
        tray_cancel.cancel();
    });

    let sig_cancel = cancel.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        sig_cancel.cancel();
    });

    engine.run_forever(cancel).await?;
    Ok(())
}

async fn cmd_status() -> Result<()> {
    let cfg = AppConfig::load_or_default(&AppConfig::default_config_path())?;
    let report = ipc::query_status(cfg.ipc_port)
        .await
        .context("could not connect to running opencloud-rs daemon")?;
    println!("opencloud-rs daemon (PID {})", report.pid);
    println!("  RAM (RSS)       : {:.2} MB", report.rss_mb);
    println!("  State           : {:?}", report.snapshot.state);
    println!("  SSE real-time   : {}", report.snapshot.sse_connected);
    println!("  Active transfers: {}", report.snapshot.active_transfers);
    println!("  Total synced ops: {}", report.snapshot.total_synced_ops);
    println!("  Conflicts       : {}", report.snapshot.conflict_count);
    println!("  Last sync (ms)  : {}", report.snapshot.last_sync_duration_ms);
    if let Some(err) = report.snapshot.last_error {
        println!("  Last error      : {err}");
    }
    Ok(())
}

async fn cmd_share(file: PathBuf) -> Result<()> {
    let cfg = AppConfig::load_or_default(&AppConfig::default_config_path())?;
    let account = cfg
        .account
        .as_ref()
        .context("no account configured; run `opencloud-rs login <url>` first")?;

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
    let link = create_public_link(&http, &account.server_url, &tok, &space.space_id, &rel_path).await?;
    println!("{link}");
    Ok(())
}

fn cmd_vfs(action: VfsCommand) -> Result<()> {
    match action {
        VfsCommand::Register { path, name } => {
            register_sync_root(&path, "opencloud-rs", &name)?;
            println!("Registered Windows CFAPI sync root at {}", path.display());
        }
        VfsCommand::Unregister { path } => {
            unregister_sync_root(&path)?;
            println!("Unregistered Windows CFAPI sync root at {}", path.display());
        }
    }
    Ok(())
}
