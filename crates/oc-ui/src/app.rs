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
    Spaces,
    Share,
    Account,
    Settings,
}

enum UiAsyncEvent {
    ProbeResult(Result<String, String>),
    LoginResult(Result<String, String>),
    SpacesList(Result<Vec<SpaceInfo>, String>),
    ShareResult(Result<String, String>),
}

pub struct OpenCloudApp {
    rt: tokio::runtime::Runtime,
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

    // Share tab
    share_file_input: String,
    last_share_link: Option<String>,
    share_busy: bool,

    // Settings tab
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

        let status = Arc::new(Mutex::new(None));
        let daemon_online = Arc::new(Mutex::new(false));
        let ipc_port = cfg.ipc_port;

        // Background IPC poller every 1s so the UI thread never blocks on network I/O.
        {
            let status_c = status.clone();
            let online_c = daemon_online.clone();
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
            share_file_input: String::new(),
            last_share_link: None,
            share_busy: false,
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
                    (Tab::Spaces, "Espaces"),
                    (Tab::Share, "Partage rapide"),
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
                Tab::Spaces => self.ui_spaces(ui),
                Tab::Share => self.ui_share(ui),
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
                ui.label(RichText::new("Conflits détectés").color(AMBER).strong());
                for c in &r.conflicts {
                    ui.horizontal(|ui| {
                        ui.label(format!("{} → {} ({})", c.rel_path, c.conflict_path, c.reason));
                        if ui.small_button("Marquer résolu").clicked() {
                            self.send_daemon_fire_and_forget(IpcRequest::ResolveConflict { id: c.id });
                        }
                    });
                }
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

    fn ui_share(&mut self, ui: &mut egui::Ui) {
        ui.heading("Partage rapide");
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
            if ui.add_enabled(can_share, egui::Button::new("Créer et copier le lien")).clicked() {
                self.share_busy = true;
                let file_str = self.share_file_input.trim().to_string();
                let port = self.config.ipc_port;
                let tx = self.tx.clone();
                self.rt.spawn(async move {
                    // The daemon creates the link with its own session: two processes
                    // refreshing the same OIDC token could log each other out.
                    let res = match send_ipc_req(port, &IpcRequest::CreateShare { local_path: file_str }).await {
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
            ui.label(RichText::new("Intégration Windows").strong());
            if ui.checkbox(&mut self.autostart_enabled, "Lancer OpenCloud RS automatiquement au démarrage de Windows").changed() {
                if let Ok(cur) = std::env::current_exe() {
                    let app_exe = cur.with_file_name("opencloud-rs-app.exe");
                    if let Err(e) = set_autostart(self.autostart_enabled, &app_exe) {
                        self.banner_msg = Some((e.to_string(), true));
                    }
                }
            }
            if ui.checkbox(&mut self.context_menu_enabled, "Menu clic-droit Explorateur : Copier le lien OpenCloud RS").changed() {
                if let Ok(cur) = std::env::current_exe() {
                    let cli_exe = cur.with_file_name("opencloud-rs.exe");
                    if let Err(e) = set_context_menu(self.context_menu_enabled, &cli_exe) {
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
