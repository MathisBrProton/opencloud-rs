use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use eframe::egui::{self, Color32, RichText};
use oc_core::activity::ActivityKind;
use oc_core::config::{AccountConfig, AppConfig, SpaceSyncConfig, SyncMode};
use oc_core::engine::EngineState;
use oc_core::ipc_types::{DaemonStatusReport, IpcRequest, IpcResponse};
use oc_core::win_integration::{
    copy_to_clipboard, is_autostart_enabled, is_context_menu_installed, set_autostart,
    set_context_menu,
};
use oc_protocol::auth::{
    discover_oidc, discover_webfinger, login_interactive, save_tokens_to_keyring, TokenManager,
};
use oc_protocol::build_http_client;
use oc_protocol::capabilities::fetch_capabilities;
use oc_protocol::graph::{list_spaces, SpaceInfo};
use oc_protocol::normalize_server_url;
use oc_protocol::sse::OPENCLOUD_SSE_PATH;

use crate::theme::{
    apply_theme, card_frame, pill, ACCENT, AMBER, BG_SIDEBAR, CYAN, GREEN, RED, TEXT_MUTED,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Activity,
    Conflicts,
    Spaces,
    Share,
    Recovery,
    Account,
    Settings,
}

enum UiAsyncEvent {
    ProbeResult(Result<String, String>),
    LoginResult(Result<String, String>),
    SpacesList(Result<Vec<SpaceInfo>, String>),
    ShareResult(Result<String, String>),
    ConflictResult(Result<String, String>),
    Versions(Result<Vec<oc_protocol::recovery::VersionInfo>, String>),
    Trash(Result<Vec<oc_protocol::recovery::TrashItem>, String>),
    /// Result of an action of the Recovery screen: message, or error.
    RecoveryDone(Result<String, String>),
}

/// File through which a second launch (notification click, Explorer menu) asks the open
/// window to show a screen: its command-line arguments, one per line.
pub fn ui_request_path() -> PathBuf {
    AppConfig::default_config_dir().join("ui-request")
}

pub struct OpenCloudApp {
    rt: tokio::runtime::Runtime,
    pending_request: Arc<Mutex<Option<Vec<String>>>>,
    tab: Tab,
    config: AppConfig,
    status: Arc<Mutex<Option<DaemonStatusReport>>>,
    daemon_online: Arc<Mutex<bool>>,

    tx: mpsc::Sender<UiAsyncEvent>,
    rx: mpsc::Receiver<UiAsyncEvent>,

    // Account tab
    server_url_input: String,
    probe_output: String,
    account_busy: bool,
    banner_msg: Option<(String, bool)>,

    // Spaces tab
    remote_spaces: Vec<SpaceInfo>,
    selected_remote_idx: usize,
    new_space_folder: String,
    new_space_vfs: bool,

    // Conflicts tab: views rebuilt when the list of conflicts changes.
    conflict_views: Vec<crate::conflicts::ConflictView>,
    conflict_ids: Vec<i64>,
    conflict_busy: bool,

    // Recovery tab
    versions_path: String,
    versions: Vec<oc_protocol::recovery::VersionInfo>,
    trash_folder: String,
    trash: Vec<oc_protocol::recovery::TrashItem>,
    trash_filter: String,
    recovery_busy: bool,

    // Share tab
    share_access: oc_protocol::graph::LinkAccess,
    share_password: String,
    share_expire: bool,
    share_expire_date: String,
    share_file_input: String,
    last_share_link: Option<String>,
    share_busy: bool,

    // Settings tab
    update_token_input: String,
    update_token_saved: bool,
    autostart_enabled: bool,
    context_menu_enabled: bool,
    perf_debounce_ms: u64,
    perf_concurrency: usize,
    perf_tus_mb: u64,
    perf_poll_secs: u64,
    syncignore_space_idx: usize,
    syncignore_text: String,
}

impl OpenCloudApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        apply_theme(&cc.egui_ctx);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()
            .expect("tokio runtime");

        let cfg = AppConfig::load_or_default(&AppConfig::default_config_path()).unwrap_or_default();
        let server_url_input = cfg
            .account
            .as_ref()
            .map(|a| a.server_url.clone())
            .unwrap_or_default();

        let initial_tab = if cfg.account.is_none() {
            Tab::Account
        } else if cfg.spaces.is_empty() {
            Tab::Spaces
        } else {
            Tab::Activity
        };

        let pending_request = Arc::new(Mutex::new(Some(std::env::args().skip(1).collect::<Vec<_>>()).filter(|a| !a.is_empty())));
        let status = Arc::new(Mutex::new(None));
        let daemon_online = Arc::new(Mutex::new(false));
        let ipc_port = cfg.ipc_port;

        // Background IPC poller every 1s so the UI thread never blocks on network I/O.
        {
            let status_c = status.clone();
            let online_c = daemon_online.clone();
            let request_c = pending_request.clone();
            let ui_ctx = cc.egui_ctx.clone();
            std::thread::Builder::new()
                .name("ui-ipc-poll".into())
                .spawn(move || {
                    let poll_rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("poll rt");
                    loop {
                        let res = poll_rt.block_on(send_ipc_req(ipc_port, &IpcRequest::Status));
                        match res {
                            Ok(IpcResponse::Status(report)) => {
                                *status_c.lock().unwrap() = Some(*report);
                                *online_c.lock().unwrap() = true;
                            }
                            _ => {
                                *online_c.lock().unwrap() = false;
                            }
                        }
                        if let Ok(text) = std::fs::read_to_string(ui_request_path()) {
                            let _ = std::fs::remove_file(ui_request_path());
                            *request_c.lock().unwrap() = Some(text.lines().map(str::to_string).collect());
                        }
                        ui_ctx.request_repaint();
                        std::thread::sleep(Duration::from_secs(1));
                    }
                })
                .ok();
        }

        let (tx, rx) = mpsc::channel();
        let syncignore_text = read_syncignore(cfg.spaces.first());

        Self {
            rt,
            pending_request,
            tab: initial_tab,
            perf_debounce_ms: cfg.performance.debounce_ms,
            perf_concurrency: cfg.performance.max_concurrent_transfers,
            perf_tus_mb: (cfg.performance.tus_threshold_bytes / 1_000_000).max(1),
            perf_poll_secs: cfg.performance.fallback_poll_secs,
            config: cfg,
            status,
            daemon_online,
            tx,
            rx,
            server_url_input,
            probe_output: String::new(),
            account_busy: false,
            banner_msg: None,
            remote_spaces: Vec::new(),
            selected_remote_idx: 0,
            new_space_folder: String::new(),
            new_space_vfs: false,
            conflict_views: Vec::new(),
            conflict_ids: Vec::new(),
            conflict_busy: false,
            versions_path: String::new(),
            versions: Vec::new(),
            trash_folder: String::new(),
            trash: Vec::new(),
            trash_filter: String::new(),
            recovery_busy: false,
            share_access: Default::default(),
            share_password: String::new(),
            share_expire: false,
            share_expire_date: (chrono::Local::now() + chrono::Duration::days(7)).format("%Y-%m-%d").to_string(),
            share_file_input: String::new(),
            last_share_link: None,
            share_busy: false,
            update_token_input: String::new(),
            update_token_saved: oc_protocol::update::load_token().is_some(),
            autostart_enabled: is_autostart_enabled(),
            context_menu_enabled: is_context_menu_installed(),
            syncignore_space_idx: 0,
            syncignore_text,
        }
    }

    /// Changes the configuration *as it is on disk now* (the CLI may have changed it since
    /// this window loaded it), saves it and tells the daemon.
    fn update_config(&mut self, change: impl FnOnce(&mut AppConfig)) -> anyhow::Result<()> {
        let path = AppConfig::default_config_path();
        let mut cfg = AppConfig::load_or_default(&path)?;
        change(&mut cfg);
        cfg.save_atomic(&path)?;
        self.config = cfg;
        // The space list may have changed: the exclusions shown must be those of the space
        // they will be saved to.
        if self.syncignore_space_idx >= self.config.spaces.len() {
            self.syncignore_space_idx = 0;
        }
        self.syncignore_text = read_syncignore(self.config.spaces.get(self.syncignore_space_idx));
        self.send_daemon_fire_and_forget(IpcRequest::ReloadConfig);
        Ok(())
    }

    fn reload_local_config(&mut self) {
        if let Ok(c) = AppConfig::load_or_default(&AppConfig::default_config_path()) {
            self.config = c;
        }
    }

    fn send_daemon_fire_and_forget(&self, req: IpcRequest) {
        let port = self.config.ipc_port;
        self.rt.spawn(async move {
            let _ = send_ipc_req(port, &req).await;
        });
    }

    fn process_async_events(&mut self) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                UiAsyncEvent::ProbeResult(res) => {
                    self.account_busy = false;
                    match res {
                        Ok(txt) => {
                            self.probe_output = txt;
                            self.banner_msg = Some(("Serveur joignable et compatible.".into(), false));
                        }
                        Err(e) => {
                            self.probe_output = format!("Erreur : {e}");
                            self.banner_msg = Some((e, true));
                        }
                    }
                }
                UiAsyncEvent::LoginResult(res) => {
                    self.account_busy = false;
                    match res {
                        Ok(msg) => {
                            self.reload_local_config();
                            self.send_daemon_fire_and_forget(IpcRequest::ReloadConfig);
                            self.banner_msg = Some((msg, false));
                            self.fetch_remote_spaces();
                            if self.config.spaces.is_empty() {
                                self.tab = Tab::Spaces;
                            }
                        }
                        Err(e) => self.banner_msg = Some((format!("Échec connexion : {e}"), true)),
                    }
                }
                UiAsyncEvent::SpacesList(res) => match res {
                    Ok(list) => {
                        let default_idx = list
                            .iter()
                            .position(|s| s.drive_type.eq_ignore_ascii_case("personal"))
                            .unwrap_or(0);
                        self.remote_spaces = list;
                        self.selected_remote_idx = default_idx;
                    }
                    Err(e) => self.banner_msg = Some((format!("Impossible de lister les Spaces : {e}"), true)),
                },
                UiAsyncEvent::ConflictResult(res) => {
                    self.conflict_busy = false;
                    self.conflict_ids.clear(); // rebuilt from the next status
                    self.banner_msg = Some(match res {
                        Ok(msg) => (msg, false),
                        Err(e) => (format!("Conflit non résolu : {e}"), true),
                    });
                }
                UiAsyncEvent::Versions(res) => {
                    self.recovery_busy = false;
                    match res {
                        Ok(v) => {
                            if v.is_empty() {
                                self.banner_msg = Some(("Aucune version précédente pour ce fichier.".into(), false));
                            }
                            self.versions = v;
                        }
                        Err(e) => self.banner_msg = Some((format!("Versions indisponibles : {e}"), true)),
                    }
                }
                UiAsyncEvent::Trash(res) => {
                    self.recovery_busy = false;
                    match res {
                        Ok(t) => self.trash = t,
                        Err(e) => self.banner_msg = Some((format!("Corbeille indisponible : {e}"), true)),
                    }
                }
                UiAsyncEvent::RecoveryDone(res) => {
                    self.recovery_busy = false;
                    self.banner_msg = Some(match res {
                        Ok(m) => (m, false),
                        Err(e) => (e, true),
                    });
                }
                UiAsyncEvent::ShareResult(res) => {
                    self.share_busy = false;
                    match res {
                        Ok(url) => {
                            let _ = copy_to_clipboard(&url);
                            self.last_share_link = Some(url);
                            self.banner_msg = Some(("Lien de partage copié dans le presse-papiers !".into(), false));
                        }
                        Err(e) => self.banner_msg = Some((format!("Erreur partage : {e}"), true)),
                    }
                }
            }
        }
    }

    /// Shows the screen asked for on the command line (`opencloud-rs:conflicts`,
    /// `--versions <file>`, `--trash <folder>`, `--share <file>`).
    fn apply_request(&mut self, args: &[String]) {
        let arg = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).cloned();
        match args.first().map(String::as_str) {
            Some("opencloud-rs:conflicts") => self.tab = Tab::Conflicts,
            Some("opencloud-rs:activity") => self.tab = Tab::Activity,
            Some("opencloud-rs:account") => self.tab = Tab::Account,
            _ => {}
        }
        if let Some(p) = arg("--versions") {
            self.tab = Tab::Recovery;
            self.versions_path = p;
            self.load_versions();
        }
        if let Some(p) = arg("--trash") {
            self.tab = Tab::Recovery;
            // The synced folder holding the given folder.
            let canon = std::fs::canonicalize(&p).unwrap_or_else(|_| PathBuf::from(&p));
            if let Some(sp) = self.config.spaces.iter().find(|s| {
                std::fs::canonicalize(&s.local_path).is_ok_and(|root| canon.starts_with(root))
            }) {
                self.trash_folder = sp.local_path.display().to_string();
                self.trash_filter = canon
                    .strip_prefix(std::fs::canonicalize(&sp.local_path).unwrap_or_default())
                    .map(|r| r.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                self.load_trash();
            }
        }
        if let Some(p) = arg("--share") {
            self.tab = Tab::Share;
            self.share_file_input = p;
            self.last_share_link = None;
        }
    }

    fn fetch_remote_spaces(&self) {
        let Some(acc) = &self.config.account else { return };
        let url = acc.server_url.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let res = async {
                let http = build_http_client()?;
                let tokens = TokenManager::from_keyring(http.clone(), &url)?;
                let tok = tokens.access_token().await?;
                list_spaces(&http, &url, &tok).await
            }
            .await
            .map_err(|e| e.to_string());
            let _ = tx.send(UiAsyncEvent::SpacesList(res));
        });
    }
}

impl eframe::App for OpenCloudApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.process_async_events();
        let request = self.pending_request.lock().unwrap().take();
        if let Some(args) = request {
            self.apply_request(&args);
        }

        // Handle dropped files anywhere on the Share tab
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if let Some(first) = dropped.first() {
            self.tab = Tab::Share;
            self.share_file_input = first.display().to_string();
        }

        let online = *self.daemon_online.lock().unwrap();
        let report_opt = self.status.lock().unwrap().clone();

        egui::SidePanel::left("sidebar")
            .exact_width(195.0)
            .frame(
                egui::Frame::new()
                    .fill(BG_SIDEBAR)
                    .inner_margin(egui::Margin::same(14)),
            )
            .show(ctx, |ui| {
                ui.label(RichText::new("OpenCloud RS").size(18.0).strong().color(Color32::WHITE));
                ui.label(RichText::new("Client natif Rust").size(11.5).color(TEXT_MUTED));
                ui.add_space(14.0);

                for (t, label) in [
                    (Tab::Activity, "Activité"),
                    (Tab::Conflicts, "Conflits"),
                    (Tab::Spaces, "Espaces"),
                    (Tab::Share, "Partage"),
                    (Tab::Recovery, "Récupération"),
                    (Tab::Account, "Compte"),
                    (Tab::Settings, "Paramètres"),
                ] {
                    let selected = self.tab == t;
                    let btn = egui::Button::new(
                        RichText::new(label)
                            .size(13.5)
                            .color(if selected { Color32::WHITE } else { TEXT_MUTED }),
                    )
                    .fill(if selected { ACCENT } else { Color32::TRANSPARENT })
                    .min_size(egui::vec2(165.0, 34.0));
                    if ui.add(btn).clicked() {
                        self.tab = t;
                        if t == Tab::Spaces && self.remote_spaces.is_empty() && self.config.account.is_some() {
                            self.fetch_remote_spaces();
                        }
                    }
                }

                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                    ui.add_space(4.0);
                    if online {
                        if let Some(r) = &report_opt {
                            ui.label(
                                RichText::new(format!("RAM daemon : {:.1} Mo", r.rss_mb))
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                            );
                            let (sse_lbl, sse_col) = if r.snapshot.sse_connected {
                                ("SSE temps réel actif", GREEN)
                            } else {
                                ("SSE déconnecté", AMBER)
                            };
                            pill(ui, sse_lbl, sse_col);
                        }
                    } else {
                        pill(ui, "Daemon hors ligne", RED);
                    }
                });
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            if let Some((msg, is_err)) = self.banner_msg.clone() {
                let col = if is_err { RED } else { GREEN };
                egui::Frame::new()
                    .fill(col.gamma_multiply(0.15))
                    .stroke(egui::Stroke::new(1.0_f32, col.gamma_multiply(0.6)))
                    .corner_radius(egui::CornerRadius::same(8))
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(msg).color(col).size(12.5));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.small_button("×").clicked() {
                                    self.banner_msg = None;
                                }
                            });
                        });
                    });
                ui.add_space(8.0);
            }

            match self.tab {
                Tab::Activity => self.ui_activity(ui, online, report_opt.as_ref()),
                Tab::Conflicts => self.ui_conflicts(ui, report_opt.as_ref()),
                Tab::Spaces => self.ui_spaces(ui),
                Tab::Share => self.ui_share(ui),
                Tab::Recovery => self.ui_recovery(ui),
                Tab::Account => self.ui_account(ui),
                Tab::Settings => self.ui_settings(ui),
            }
        });
    }
}

impl OpenCloudApp {
    fn ui_activity(&mut self, ui: &mut egui::Ui, online: bool, report: Option<&DaemonStatusReport>) {
        ui.heading("Activité & État");
        ui.add_space(6.0);

        if !online {
            card_frame().show(ui, |ui| {
                ui.label(RichText::new("Le service d'arrière-plan (opencloud-rs-app.exe) n'est pas lancé.").color(AMBER));
                if ui.button("Lancer opencloud-rs-app.exe").clicked() {
                    if let Ok(cur) = std::env::current_exe() {
                        let app_exe = cur.with_file_name("opencloud-rs-app.exe");
                        let _ = std::process::Command::new(app_exe).spawn();
                    }
                }
            });
            return;
        }

        let Some(r) = report else { return };

        ui.horizontal(|ui| {
            let (st_txt, st_col) = match r.snapshot.state {
                EngineState::Idle => ("Synchronisé", GREEN),
                EngineState::Syncing => ("Synchronisation...", CYAN),
                EngineState::Paused => ("En pause", AMBER),
                EngineState::Error => ("Erreur", RED),
            };
            card_frame().show(ui, |ui| {
                ui.set_min_width(145.0);
                ui.label(RichText::new("État").size(11.5).color(TEXT_MUTED));
                pill(ui, st_txt, st_col);
            });
            card_frame().show(ui, |ui| {
                ui.set_min_width(130.0);
                ui.label(RichText::new("Opérations").size(11.5).color(TEXT_MUTED));
                ui.label(RichText::new(format!("{}", r.snapshot.total_synced_ops)).size(18.0).strong());
            });
            card_frame().show(ui, |ui| {
                ui.set_min_width(120.0);
                ui.label(RichText::new("Conflits").size(11.5).color(TEXT_MUTED));
                let c_col = if r.snapshot.conflict_count > 0 { AMBER } else { Color32::WHITE };
                ui.label(RichText::new(format!("{}", r.snapshot.conflict_count)).size(18.0).strong().color(c_col));
            });
            card_frame().show(ui, |ui| {
                ui.set_min_width(140.0);
                ui.label(RichText::new("Mémoire RAM").size(11.5).color(TEXT_MUTED));
                ui.label(RichText::new(format!("{:.1} Mo", r.rss_mb)).size(18.0).strong());
            });
        });

        // What needs the user's attention: errors, items waiting for a retry, blocked deletions.
        if r.snapshot.last_error.is_some() || r.snapshot.failed_items > 0 {
            ui.add_space(6.0);
            card_frame().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                if r.snapshot.failed_items > 0 {
                    ui.label(
                        RichText::new(format!(
                            "{} élément(s) non synchronisé(s) — nouvel essai automatique",
                            r.snapshot.failed_items
                        ))
                        .color(AMBER)
                        .strong(),
                    );
                }
                if let Some(err) = &r.snapshot.last_error {
                    for line in err.lines() {
                        ui.label(RichText::new(line).color(RED));
                    }
                }
            });
        }

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if ui.button("Synchroniser maintenant").clicked() {
                self.send_daemon_fire_and_forget(IpcRequest::SyncNow);
            }
            let pause_lbl = if r.paused { "Reprendre" } else { "Mettre en pause" };
            if ui.button(pause_lbl).clicked() {
                self.send_daemon_fire_and_forget(IpcRequest::SetPaused { paused: !r.paused });
            }
            if let Some(sp) = r.spaces.first() {
                if ui.button("Ouvrir le dossier").clicked() {
                    let _ = std::process::Command::new("explorer").arg(&sp.local_path).spawn();
                }
            }
            if let Some(url) = &r.server_url {
                if ui.button("OpenCloud Web").clicked() {
                    let _ = oc_core::win_integration::open_url(url);
                }
            }
        });

        if !r.conflicts.is_empty() {
            ui.add_space(8.0);
            card_frame().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("{} conflit(s) à régler", r.snapshot.conflict_count))
                            .color(AMBER)
                            .strong(),
                    );
                    if ui.button("Voir et choisir").clicked() {
                        self.tab = Tab::Conflicts;
                    }
                });
            });
        }

        ui.add_space(8.0);
        ui.label(RichText::new("Journal temps réel").strong());
        egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
            if r.recent_activity.is_empty() {
                ui.label(RichText::new("Aucune activité récente.").color(TEXT_MUTED));
            }
            for ev in &r.recent_activity {
                let (badge, col) = match ev.kind {
                    ActivityKind::Upload => ("↑ Envoi", ACCENT),
                    ActivityKind::Download => ("↓ Reçu", GREEN),
                    ActivityKind::Delete => ("× Suppr.", AMBER),
                    ActivityKind::Conflict => ("! Conflit", AMBER),
                    ActivityKind::Error => ("! Erreur", RED),
                    ActivityKind::Info => ("• Info", TEXT_MUTED),
                };
                ui.horizontal(|ui| {
                    pill(ui, badge, col);
                    ui.label(RichText::new(&ev.space_name).color(TEXT_MUTED).size(12.0));
                    let path_lbl = if ev.rel_path.is_empty() { &ev.detail } else { &ev.rel_path };
                    ui.label(path_lbl);
                    if ev.bytes > 0 {
                        ui.label(RichText::new(format!("({:.1} Ko)", ev.bytes as f64 / 1024.0)).color(TEXT_MUTED).size(11.5));
                    }
                });
            }
        });
    }

    fn ui_spaces(&mut self, ui: &mut egui::Ui) {
        ui.heading("Espaces synchronisés");
        ui.add_space(6.0);

        let mut remove_idx: Option<usize> = None;
        let mut toggle_idx: Option<usize> = None;

        for (i, sp) in self.config.spaces.iter().enumerate() {
            card_frame().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&sp.name).size(15.0).strong());
                            let (m_lbl, m_col) = match sp.mode {
                                SyncMode::Local => ("Local complet", ACCENT),
                                SyncMode::Vfs => ("VFS (À la demande)", CYAN),
                            };
                            pill(ui, m_lbl, m_col);
                            if sp.paused {
                                pill(ui, "En pause", AMBER);
                            }
                        });
                        ui.label(RichText::new(sp.local_path.display().to_string()).color(TEXT_MUTED).size(12.0));
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Retirer").clicked() {
                            remove_idx = Some(i);
                        }
                        if ui.button(if sp.paused { "Reprendre" } else { "Pause" }).clicked() {
                            toggle_idx = Some(i);
                        }
                        if ui.button("Ouvrir").clicked() {
                            let _ = std::process::Command::new("explorer").arg(&sp.local_path).spawn();
                        }
                    });
                });
            });
            ui.add_space(4.0);
        }

        // Changes are applied by space id: indexes may differ in the configuration on disk.
        if let Some(id) = remove_idx.map(|i| self.config.spaces[i].space_id.clone()) {
            if let Err(e) = self.update_config(|c| c.spaces.retain(|s| s.space_id != id)) {
                self.banner_msg = Some((e.to_string(), true));
            }
        }
        if let Some(i) = toggle_idx {
            let (id, paused) = (self.config.spaces[i].space_id.clone(), !self.config.spaces[i].paused);
            let res = self.update_config(|c| {
                if let Some(s) = c.spaces.iter_mut().find(|s| s.space_id == id) {
                    s.paused = paused;
                }
            });
            if let Err(e) = res {
                self.banner_msg = Some((e.to_string(), true));
            }
        }

        ui.add_space(10.0);
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Ajouter un Space").size(15.0).strong());
                if ui.button("Rafraîchir la liste").clicked() {
                    self.fetch_remote_spaces();
                }
            });

            if self.config.account.is_none() {
                ui.label(RichText::new("Connectez-vous d'abord dans l'onglet Compte.").color(AMBER));
                return;
            }
            if self.remote_spaces.is_empty() {
                ui.label(RichText::new("Cliquez sur 'Rafraîchir la liste' pour charger vos Spaces.").color(TEXT_MUTED));
                return;
            }

            let cur_name = self
                .remote_spaces
                .get(self.selected_remote_idx)
                .map(|s| format!("{} ({})", s.name, s.drive_type))
                .unwrap_or_default();

            egui::ComboBox::from_label("Space distant")
                .selected_text(cur_name)
                .show_ui(ui, |ui| {
                    for (idx, s) in self.remote_spaces.iter().enumerate() {
                        ui.selectable_value(
                            &mut self.selected_remote_idx,
                            idx,
                            format!("{} ({})", s.name, s.drive_type),
                        );
                    }
                });

            ui.horizontal(|ui| {
                ui.label("Dossier local :");
                ui.text_edit_singleline(&mut self.new_space_folder);
                if ui.button("Parcourir...").clicked() {
                    if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                        self.new_space_folder = folder.display().to_string();
                    }
                }
            });

            ui.checkbox(&mut self.new_space_vfs, "Mode VFS Windows (fichiers à la demande, 0 octet sur disque)");

            if ui.button("Ajouter et synchroniser").clicked() {
                if let Some(sp) = self.remote_spaces.get(self.selected_remote_idx).cloned() {
                    let path = if self.new_space_folder.trim().is_empty() {
                        dirs::home_dir()
                            .unwrap_or_else(|| PathBuf::from("C:\\"))
                            .join("OpenCloudRS")
                            .join(&sp.name)
                    } else {
                        PathBuf::from(self.new_space_folder.trim())
                    };
                    let mode = if self.new_space_vfs { SyncMode::Vfs } else { SyncMode::Local };
                    // The daemon registers the cloud folder itself on reload (one owner, one
                    // provider id per space).
                    let name = sp.name.clone();
                    let res = self.update_config(|c| {
                        c.spaces.retain(|s| s.space_id != sp.id);
                        c.spaces.push(SpaceSyncConfig {
                            space_id: sp.id,
                            name: sp.name,
                            local_path: path,
                            dav_url: sp.webdav_url,
                            mode,
                            paused: false,
                        });
                    });
                    self.banner_msg = Some(match res {
                        Ok(()) => (format!("Space '{name}' ajouté !"), false),
                        Err(e) => (e.to_string(), true),
                    });
                }
            }
        });
    }

    fn ui_conflicts(&mut self, ui: &mut egui::Ui, report: Option<&DaemonStatusReport>) {
        use crate::conflicts::{build_view, human_size};
        use oc_core::conflict::ConflictChoice;
        ui.heading("Conflits");
        ui.add_space(6.0);
        let Some(r) = report else {
            ui.label(RichText::new("Service OpenCloud RS injoignable.").color(TEXT_MUTED));
            return;
        };
        // Rebuilt only when the list changes: reading the files every frame would be wasteful.
        let ids: Vec<i64> = r.conflicts.iter().map(|c| c.id).collect();
        if ids != self.conflict_ids {
            self.conflict_views = r
                .conflicts
                .iter()
                .filter_map(|c| {
                    let root = r.spaces.iter().find(|s| s.space_id == c.space_id)?.local_path.clone();
                    Some(build_view(c, &root))
                })
                .collect();
            self.conflict_ids = ids;
        }
        if self.conflict_views.is_empty() {
            card_frame().show(ui, |ui| {
                ui.label(RichText::new("Aucun conflit. Tout est synchronisé.").color(GREEN));
            });
            return;
        }
        ui.label(
            RichText::new(
                "Un même fichier a changé ici et sur le serveur. Choisissez la version à garder : \
                 celle qui n'est pas gardée va dans la Corbeille (version locale) ou reste dans \
                 l'historique des versions du serveur.",
            )
            .color(TEXT_MUTED),
        );
        ui.add_space(6.0);
        let mut action: Option<(i64, ConflictChoice)> = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            for v in &self.conflict_views {
                card_frame().show(ui, |ui| {
                    ui.label(RichText::new(&v.record.rel_path).strong().color(Color32::WHITE));
                    let when = chrono::DateTime::from_timestamp(v.record.created_at, 0)
                        .map(|d| d.with_timezone(&chrono::Local).format("%d/%m/%Y %H:%M").to_string())
                        .unwrap_or_default();
                    ui.label(RichText::new(format!("{} — {when}", v.record.reason)).color(TEXT_MUTED).size(12.0));
                    ui.add_space(4.0);
                    ui.columns(2, |cols| {
                        for (col, title, ver) in [(0, "Votre version (ce PC)", &v.local), (1, "Version du serveur", &v.server)] {
                            let ui = &mut cols[col];
                            ui.label(RichText::new(title).strong());
                            let size = ver.size.map(human_size).unwrap_or_else(|| "absente".into());
                            let date = ver.modified.map(|d| d.format("%d/%m/%Y %H:%M:%S").to_string()).unwrap_or_default();
                            ui.label(format!("{size} — modifiée le {date}"));
                            if ver.online_only {
                                ui.label(RichText::new("En ligne seulement (non téléchargée)").color(TEXT_MUTED).size(12.0));
                            }
                            ui.horizontal(|ui| {
                                if ui.small_button("Ouvrir").clicked() {
                                    let _ = oc_core::win_integration::open_path(&ver.path);
                                }
                                if ui.small_button("Afficher").clicked() {
                                    let _ = oc_core::win_integration::reveal_in_explorer(&ver.path);
                                }
                            });
                        }
                    });
                    if v.identical {
                        ui.label(RichText::new("Contenus identiques : garder celle du serveur suffit.").color(GREEN));
                    } else if let Some((only_local, only_server)) = &v.diff {
                        ui.collapsing("Différences (texte)", |ui| {
                            for l in only_local {
                                ui.label(RichText::new(format!("+ {l}")).color(GREEN).monospace());
                            }
                            for l in only_server {
                                ui.label(RichText::new(format!("− {l}")).color(RED).monospace());
                            }
                        });
                    }
                    ui.add_space(4.0);
                    ui.add_enabled_ui(!self.conflict_busy, |ui| {
                        ui.horizontal(|ui| {
                            if ui.button("Garder la mienne").clicked() {
                                action = Some((v.record.id, ConflictChoice::KeepLocal));
                            }
                            if ui.button("Garder celle du serveur").clicked() {
                                action = Some((v.record.id, ConflictChoice::KeepServer));
                            }
                            if ui.button("Garder les deux").clicked() {
                                action = Some((v.record.id, ConflictChoice::KeepBoth));
                            }
                        });
                    });
                });
                ui.add_space(6.0);
            }
        });
        if let Some((id, choice)) = action {
            self.conflict_busy = true;
            let port = self.config.ipc_port;
            let tx = self.tx.clone();
            self.rt.spawn(async move {
                let res = match send_ipc_req(port, &IpcRequest::ResolveConflict { id, choice: Some(choice) }).await {
                    Ok(IpcResponse::Ok) => Ok(match choice {
                        ConflictChoice::KeepLocal => "Votre version est gardée et sera envoyée.",
                        ConflictChoice::KeepServer => "Version du serveur gardée ; la vôtre est dans la Corbeille.",
                        ConflictChoice::KeepBoth => "Les deux versions sont gardées.",
                    }
                    .to_string()),
                    Ok(IpcResponse::Error { message }) => Err(message),
                    Ok(_) => Err("réponse inattendue du service".into()),
                    Err(e) => Err(format!("service injoignable : {e}")),
                };
                let _ = tx.send(UiAsyncEvent::ConflictResult(res));
            });
        }
    }

    /// Sends a request to the daemon and turns its answer into a UI event.
    fn ask_daemon(&self, req: IpcRequest, to_event: impl FnOnce(Result<IpcResponse, String>) -> UiAsyncEvent + Send + 'static) {
        let port = self.config.ipc_port;
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let res = match send_ipc_req(port, &req).await {
                Ok(IpcResponse::Error { message }) => Err(message),
                Ok(r) => Ok(r),
                Err(e) => Err(format!("service OpenCloud RS injoignable : {e}")),
            };
            let _ = tx.send(to_event(res));
        });
    }

    fn load_versions(&mut self) {
        self.recovery_busy = true;
        self.versions.clear();
        self.ask_daemon(IpcRequest::ListVersions { local_path: self.versions_path.trim().to_string() }, |r| {
            UiAsyncEvent::Versions(r.and_then(|r| match r {
                IpcResponse::Versions { items } => Ok(items),
                _ => Err("réponse inattendue".into()),
            }))
        });
    }

    fn load_trash(&mut self) {
        self.recovery_busy = true;
        self.trash.clear();
        self.ask_daemon(IpcRequest::ListTrash { local_path: self.trash_folder.trim().to_string() }, |r| {
            UiAsyncEvent::Trash(r.and_then(|r| match r {
                IpcResponse::Trash { items } => Ok(items),
                _ => Err("réponse inattendue".into()),
            }))
        });
    }

    fn ui_recovery(&mut self, ui: &mut egui::Ui) {
        use crate::conflicts::human_size;
        let date = |t: i64| {
            chrono::DateTime::from_timestamp(t, 0)
                .map(|d| d.with_timezone(&chrono::Local).format("%d/%m/%Y %H:%M").to_string())
                .unwrap_or_default()
        };
        ui.heading("Récupération");
        ui.add_space(6.0);
        egui::ScrollArea::vertical().show(ui, |ui| {
            card_frame().show(ui, |ui| {
                ui.label(RichText::new("Versions précédentes d'un fichier").strong());
                ui.label(RichText::new("Le serveur garde les anciennes versions : ouvrez-en une, ou remettez-la en place.").color(TEXT_MUTED));
                ui.horizontal(|ui| {
                    ui.text_edit_singleline(&mut self.versions_path);
                    if ui.button("Choisir…").clicked() {
                        if let Some(f) = rfd::FileDialog::new().set_directory(self.default_folder()).pick_file() {
                            self.versions_path = f.display().to_string();
                            self.load_versions();
                        }
                    }
                    if ui.add_enabled(!self.recovery_busy && !self.versions_path.trim().is_empty(), egui::Button::new("Afficher")).clicked() {
                        self.load_versions();
                    }
                });
                let mut act: Option<(bool, String)> = None;
                for v in &self.versions {
                    ui.horizontal(|ui| {
                        ui.label(format!("{} — {}", date(v.modified_unix), human_size(v.size)));
                        if ui.small_button("Ouvrir").clicked() {
                            act = Some((false, v.key.clone()));
                        }
                        if ui.small_button("Restaurer").clicked() {
                            act = Some((true, v.key.clone()));
                        }
                    });
                }
                if let Some((restore, key)) = act {
                    self.recovery_busy = true;
                    let local_path = self.versions_path.trim().to_string();
                    if restore {
                        self.ask_daemon(IpcRequest::RestoreVersion { local_path, key }, |r| {
                            UiAsyncEvent::RecoveryDone(r.map(|_| "Version restaurée : elle est maintenant la version actuelle.".to_string()))
                        });
                    } else {
                        self.ask_daemon(IpcRequest::OpenVersion { local_path, key }, |r| {
                            UiAsyncEvent::RecoveryDone(r.and_then(|r| match r {
                                IpcResponse::Path { path } => {
                                    let _ = oc_core::win_integration::open_path(std::path::Path::new(&path));
                                    Ok(format!("Version ouverte (copie temporaire : {path})"))
                                }
                                _ => Err("réponse inattendue".into()),
                            }))
                        });
                    }
                }
            });
            ui.add_space(8.0);
            card_frame().show(ui, |ui| {
                ui.label(RichText::new("Corbeille du serveur").strong());
                ui.label(RichText::new("Les éléments supprimés restent dans la corbeille du serveur : remettez-les à leur place.").color(TEXT_MUTED));
                ui.horizontal(|ui| {
                    ui.label("Dossier synchronisé :");
                    egui::ComboBox::from_id_salt("trash_space")
                        .selected_text(if self.trash_folder.is_empty() { "choisir".to_string() } else { self.trash_folder.clone() })
                        .show_ui(ui, |ui| {
                            for sp in self.config.spaces.clone() {
                                let p = sp.local_path.display().to_string();
                                if ui.selectable_label(self.trash_folder == p, format!("{} ({p})", sp.name)).clicked() {
                                    self.trash_folder = p;
                                    self.load_trash();
                                }
                            }
                        });
                    if ui.add_enabled(!self.recovery_busy && !self.trash_folder.is_empty(), egui::Button::new("Actualiser")).clicked() {
                        self.load_trash();
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("Filtrer :");
                    ui.text_edit_singleline(&mut self.trash_filter);
                });
                let filter = self.trash_filter.to_lowercase();
                let mut restore: Option<(String, String)> = None;
                for t in self.trash.iter().filter(|t| filter.is_empty() || t.original_location.to_lowercase().contains(&filter)).take(200) {
                    ui.horizontal(|ui| {
                        let kind = if t.is_dir { "dossier" } else { "fichier" };
                        ui.label(format!("{} ({kind}, {}) — supprimé le {}", t.original_location, human_size(t.size), date(t.deleted_unix)));
                        if ui.add_enabled(!self.recovery_busy, egui::Button::new("Restaurer").small()).clicked() {
                            restore = Some((t.key.clone(), t.original_location.clone()));
                        }
                    });
                }
                if let Some((key, original_location)) = restore {
                    self.recovery_busy = true;
                    self.trash.retain(|t| t.key != key);
                    self.ask_daemon(
                        IpcRequest::RestoreTrash { local_path: self.trash_folder.clone(), key, original_location },
                        |r| {
                            UiAsyncEvent::RecoveryDone(r.and_then(|r| match r {
                                IpcResponse::Path { path } => Ok(format!("Restauré : {path}")),
                                _ => Err("réponse inattendue".into()),
                            }))
                        },
                    );
                }
            });
        });
    }

    /// First synced folder (where file pickers start).
    fn default_folder(&self) -> PathBuf {
        self.config.spaces.first().map(|s| s.local_path.clone()).unwrap_or_default()
    }

    fn ui_share(&mut self, ui: &mut egui::Ui) {
        ui.heading("Partage");
        ui.add_space(6.0);

        card_frame().show(ui, |ui| {
            ui.label(RichText::new("Glissez un fichier synchronisé ici ou sélectionnez-le pour générer et copier son lien public.").color(TEXT_MUTED));
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.text_edit_singleline(&mut self.share_file_input);
                if ui.button("Choisir un fichier...").clicked() {
                    if let Some(f) = rfd::FileDialog::new().pick_file() {
                        self.share_file_input = f.display().to_string();
                    }
                }
            });

            ui.add_space(6.0);
            let can_share = !self.share_file_input.trim().is_empty() && !self.share_busy;
            ui.add_space(6.0);
            use oc_protocol::graph::LinkAccess;
            ui.horizontal(|ui| {
                ui.label("Accès :");
                ui.radio_value(&mut self.share_access, LinkAccess::Read, "Lecture");
                ui.radio_value(&mut self.share_access, LinkAccess::Edit, "Modification");
                ui.radio_value(&mut self.share_access, LinkAccess::Upload, "Dépôt (dossier)");
            });
            ui.horizontal(|ui| {
                ui.label("Mot de passe :");
                ui.add(egui::TextEdit::singleline(&mut self.share_password).password(true).hint_text("facultatif"));
            });
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.share_expire, "Expire le");
                ui.add_enabled(self.share_expire, egui::TextEdit::singleline(&mut self.share_expire_date).desired_width(100.0));
                ui.label(RichText::new("(AAAA-MM-JJ)").color(TEXT_MUTED).size(12.0));
            });
            let date_ok = !self.share_expire || chrono::NaiveDate::parse_from_str(&self.share_expire_date, "%Y-%m-%d").is_ok();
            if !date_ok {
                ui.label(RichText::new("Date invalide : format AAAA-MM-JJ.").color(RED));
            }
            ui.add_space(6.0);
            if ui.add_enabled(can_share && date_ok, egui::Button::new("Créer et copier le lien")).clicked() {
                self.share_busy = true;
                let options = oc_protocol::graph::LinkOptions {
                    access: self.share_access,
                    password: Some(self.share_password.clone()).filter(|p| !p.is_empty()),
                    expire_date: self.share_expire.then(|| self.share_expire_date.clone()),
                };
                let file_str = self.share_file_input.trim().to_string();
                let port = self.config.ipc_port;
                let tx = self.tx.clone();
                self.rt.spawn(async move {
                    // The daemon creates the link with its own session: two processes
                    // refreshing the same OIDC token could log each other out.
                    let res = match send_ipc_req(port, &IpcRequest::CreateShare { local_path: file_str, options: Some(options) }).await {
                        Ok(IpcResponse::ShareLink { url }) => Ok(url),
                        Ok(IpcResponse::Error { message }) => Err(message),
                        Ok(_) => Err("réponse inattendue du service".to_string()),
                        Err(e) => Err(format!("service OpenCloud RS injoignable : {e}")),
                    };
                    let _ = tx.send(UiAsyncEvent::ShareResult(res));
                });
            }

            if let Some(link) = &self.last_share_link {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(link).color(GREEN));
                    if ui.button("Copier").clicked() {
                        let _ = copy_to_clipboard(link);
                    }
                });
            }
        });
    }

    fn ui_account(&mut self, ui: &mut egui::Ui) {
        ui.heading("Compte OpenCloud (OIDC)");
        ui.add_space(6.0);

        card_frame().show(ui, |ui| {
            if let Some(acc) = &self.config.account {
                ui.horizontal(|ui| {
                    pill(ui, "Connecté", GREEN);
                    ui.label(RichText::new(&acc.server_url).strong());
                });
                ui.add_space(6.0);
            } else {
                pill(ui, "Non connecté", AMBER);
                ui.add_space(6.0);
            }

            ui.horizontal(|ui| {
                ui.label("Serveur :");
                ui.text_edit_singleline(&mut self.server_url_input);
            });
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                if ui.add_enabled(!self.account_busy, egui::Button::new("Tester le serveur")).clicked() {
                    self.account_busy = true;
                    let url = self.server_url_input.clone();
                    let tx = self.tx.clone();
                    self.rt.spawn(async move {
                        let res = async {
                            let http = build_http_client()?;
                            let base = normalize_server_url(&url)?;
                            let wf = discover_webfinger(&http, &base).await?;
                            let oidc = discover_oidc(&http, &wf.issuer).await?;
                            let caps = fetch_capabilities(&http, &base, None).await?;
                            let sse_url = format!("{base}{OPENCLOUD_SSE_PATH}");
                            let sse_status = http.get(&sse_url).send().await?.status();
                            Ok::<_, anyhow::Error>(format!(
                                "Produit : {} {}\nClient ID : {}\nOIDC : {}\nSSE supporté : {} (route: {})",
                                caps.product_name,
                                caps.product_version,
                                wf.client_id,
                                oidc.token_endpoint,
                                caps.support_sse,
                                sse_status
                            ))
                        }
                        .await
                        .map_err(|e| e.to_string());
                        let _ = tx.send(UiAsyncEvent::ProbeResult(res));
                    });
                }

                if ui.add_enabled(!self.account_busy, egui::Button::new("Se connecter via navigateur (OIDC)")).clicked() {
                    self.account_busy = true;
                    let url = self.server_url_input.clone();
                    let tx = self.tx.clone();
                    self.rt.spawn(async move {
                        let res = async {
                            let http = build_http_client()?;
                            let base = normalize_server_url(&url)?;
                            let tokens = login_interactive(&http, &base).await?;
                            save_tokens_to_keyring(&base, &tokens)?;
                            let cfg_path = AppConfig::default_config_path();
                            let mut cfg = AppConfig::load_or_default(&cfg_path)?;
                            cfg.account = Some(AccountConfig {
                                server_url: base.clone(),
                                display_name: None,
                            });
                            cfg.save_atomic(&cfg_path)?;
                            Ok::<_, anyhow::Error>(format!("Connecté à {base}"))
                        }
                        .await
                        .map_err(|e| e.to_string());
                        let _ = tx.send(UiAsyncEvent::LoginResult(res));
                    });
                }
            });

            if !self.probe_output.is_empty() {
                ui.add_space(8.0);
                ui.label(RichText::new(&self.probe_output).monospace().size(12.0));
            }
        });
    }

    fn ui_settings(&mut self, ui: &mut egui::Ui) {
        ui.heading("Paramètres Windows & Performance");
        ui.add_space(6.0);

        card_frame().show(ui, |ui| {
            ui.label(RichText::new("Mises à jour").strong());
            ui.label(format!("Version installée : {}", env!("CARGO_PKG_VERSION")));
            let report = self.status.lock().unwrap().clone();
            if let Some(u) = report.map(|r| r.update) {
                if u.installing {
                    ui.label(RichText::new(format!("Installation de la version {}…", u.available.unwrap_or_default())).color(CYAN));
                } else if let Some(v) = &u.available {
                    ui.label(RichText::new(format!("Version {v} disponible")).color(AMBER));
                } else if u.last_check_unix > 0 {
                    let when = chrono::DateTime::from_timestamp(u.last_check_unix, 0)
                        .map(|d| d.with_timezone(&chrono::Local).format("%d/%m/%Y %H:%M").to_string())
                        .unwrap_or_default();
                    ui.label(RichText::new(format!("À jour (vérifié le {when})")).color(GREEN));
                }
                if let Some(e) = &u.last_error {
                    ui.label(RichText::new(format!("Dernière vérification en échec : {e}")).color(RED));
                }
            }
            let mut enabled = self.config.update.enabled;
            if ui.checkbox(&mut enabled, "Installer automatiquement les nouvelles versions").changed() {
                if let Err(e) = self.update_config(|c| c.update.enabled = enabled) {
                    self.banner_msg = Some((e.to_string(), true));
                }
            }
            ui.horizontal(|ui| {
                ui.label("Jeton GitHub (dépôt privé, lecture seule) :");
                ui.add(
                    egui::TextEdit::singleline(&mut self.update_token_input)
                        .password(true)
                        .hint_text(if self.update_token_saved { "enregistré" } else { "aucun" }),
                );
                if ui.button("Enregistrer").clicked() {
                    match oc_protocol::update::save_token(&self.update_token_input) {
                        Ok(()) => {
                            self.update_token_saved = !self.update_token_input.trim().is_empty();
                            self.update_token_input.clear();
                            self.banner_msg = Some(("Jeton enregistré dans le Gestionnaire d'identification Windows.".into(), false));
                            self.send_daemon_fire_and_forget(IpcRequest::CheckUpdate);
                        }
                        Err(e) => self.banner_msg = Some((e.to_string(), true)),
                    }
                }
            });
            if ui.button("Vérifier maintenant").clicked() {
                self.send_daemon_fire_and_forget(IpcRequest::CheckUpdate);
            }
        });
        ui.add_space(8.0);

        card_frame().show(ui, |ui| {
            ui.label(RichText::new("Intégration Windows").strong());
            if ui.checkbox(&mut self.autostart_enabled, "Lancer OpenCloud RS automatiquement au démarrage de Windows").changed() {
                if let Ok(cur) = std::env::current_exe() {
                    let app_exe = cur.with_file_name("opencloud-rs-app.exe");
                    if let Err(e) = set_autostart(self.autostart_enabled, &app_exe) {
                        self.banner_msg = Some((e.to_string(), true));
                    }
                }
            }
            if ui.checkbox(&mut self.context_menu_enabled, "Menu clic droit de l'Explorateur (dossiers synchronisés) : partager, versions, corbeille").changed() {
                if let Ok(cur) = std::env::current_exe() {
                    let cli_exe = cur.with_file_name("opencloud-rs.exe");
                    let roots: Vec<PathBuf> = self.config.spaces.iter().map(|s| s.local_path.clone()).collect();
                    if let Err(e) = set_context_menu(self.context_menu_enabled, &cli_exe, &roots) {
                        self.banner_msg = Some((e.to_string(), true));
                    }
                }
            }
        });

        ui.add_space(8.0);
        card_frame().show(ui, |ui| {
            ui.label(RichText::new("Moteur de synchronisation").strong());
            ui.add(egui::Slider::new(&mut self.perf_debounce_ms, 50..=1000).text("Debounce rafales (ms)"));
            ui.add(egui::Slider::new(&mut self.perf_concurrency, 1..=16).text("Transferts parallèles"));
            ui.add(egui::Slider::new(&mut self.perf_tus_mb, 1..=50).text("Seuil TUS (Mo)"));
            ui.add(egui::Slider::new(&mut self.perf_poll_secs, 15..=300).text("Secours poll ETag (s)"));

            if ui.button("Enregistrer et appliquer").clicked() {
                let (debounce, conc, tus, poll) =
                    (self.perf_debounce_ms, self.perf_concurrency, self.perf_tus_mb * 1_000_000, self.perf_poll_secs);
                let res = self.update_config(|c| {
                    c.performance.debounce_ms = debounce;
                    c.performance.max_concurrent_transfers = conc;
                    c.performance.tus_threshold_bytes = tus;
                    c.performance.fallback_poll_secs = poll;
                });
                self.banner_msg = Some(match res {
                    Ok(()) => ("Paramètres enregistrés et appliqués.".into(), false),
                    Err(e) => (e.to_string(), true),
                });
            }
        });

        if !self.config.spaces.is_empty() {
            ui.add_space(8.0);
            card_frame().show(ui, |ui| {
                ui.label(RichText::new("Exclusions (.syncignore)").strong());
                let before = self.syncignore_space_idx;
                egui::ComboBox::from_id_salt("syncignore_space")
                    .selected_text(
                        self.config.spaces.get(self.syncignore_space_idx).map(|s| s.name.clone()).unwrap_or_default(),
                    )
                    .show_ui(ui, |ui| {
                        for (i, sp) in self.config.spaces.iter().enumerate() {
                            ui.selectable_value(&mut self.syncignore_space_idx, i, &sp.name);
                        }
                    });
                if before != self.syncignore_space_idx {
                    self.syncignore_text = read_syncignore(self.config.spaces.get(self.syncignore_space_idx));
                }
                if let Some(sp) = self.config.spaces.get(self.syncignore_space_idx) {
                    ui.label(RichText::new(sp.local_path.join(".syncignore").display().to_string()).color(TEXT_MUTED).size(11.5));
                    ui.add(egui::TextEdit::multiline(&mut self.syncignore_text).desired_rows(4).desired_width(f32::INFINITY));
                    if ui.button("Sauvegarder .syncignore").clicked() {
                        let p = sp.local_path.join(".syncignore");
                        match std::fs::write(&p, &self.syncignore_text) {
                            Ok(()) => {
                                self.send_daemon_fire_and_forget(IpcRequest::ReloadConfig);
                                self.banner_msg = Some((".syncignore sauvegardé.".into(), false));
                            }
                            Err(e) => self.banner_msg = Some((e.to_string(), true)),
                        }
                    }
                }
            });
        }
    }
}

fn read_syncignore(space: Option<&SpaceSyncConfig>) -> String {
    space
        .and_then(|s| std::fs::read_to_string(s.local_path.join(".syncignore")).ok())
        .unwrap_or_else(|| "# Exemple : dossiers ou fichiers à ignorer\nnode_modules\ntarget/\n*.log\n".into())
}

async fn send_ipc_req(port: u16, req: &IpcRequest) -> anyhow::Result<IpcResponse> {
    Ok(oc_core::ipc_types::send_request(port, req).await?)
}
