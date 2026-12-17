//! The window: navigation pane, pages, in-window notifications and dialogs. Each page is
//! drawn by its own module; they all work on `OpenCloudApp`.

mod folders;
mod home;
mod onboarding;
mod recover;
mod settings;
mod share;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Margin, RichText};
use oc_core::config::{AppConfig, SpaceSyncConfig};
use oc_core::ipc_types::{DaemonStatusReport, IpcRequest, IpcResponse};
use oc_protocol::graph::SpaceInfo;
use oc_protocol::recovery::{TrashItem, VersionInfo};

use crate::kit::{self, ic, Tone};
use crate::theme::{self, t};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Page {
    Home,
    /// Choosing the version to keep for one conflict.
    Conflict(i64),
    Share,
    Recover,
    Folders,
    Settings,
}

pub(crate) enum UiEvent {
    LoginDone(Result<String, String>),
    Spaces(Result<Vec<SpaceInfo>, String>),
    ShareDone(Result<String, String>),
    ConflictDone(Result<String, String>),
    Versions(Result<Vec<VersionInfo>, String>),
    Trash(Result<Vec<TrashItem>, String>),
    /// An action of the Recover page finished: what to tell, or the error.
    RecoverDone(Result<String, String>),
}

/// Something to confirm before doing it.
#[derive(Debug, Clone)]
pub(crate) enum Pending {
    RemoveFolder { space_id: String, name: String },
    RestoreVersion { path: String, key: String, when: String },
}

struct Toast {
    tone: Tone,
    text: String,
    born: Instant,
}

/// File through which a second launch (notification click, Explorer menu) asks the open
/// window to show a page: its command-line arguments, one per line.
pub fn ui_request_path() -> PathBuf {
    AppConfig::default_config_dir().join("ui-request")
}

pub struct OpenCloudApp {
    rt: tokio::runtime::Runtime,
    pending_request: Arc<Mutex<Option<Vec<String>>>>,
    page: Page,
    config: AppConfig,
    status: Arc<Mutex<Option<DaemonStatusReport>>>,
    daemon_online: Arc<Mutex<bool>>,
    tx: mpsc::Sender<UiEvent>,
    rx: mpsc::Receiver<UiEvent>,
    toasts: Vec<Toast>,
    confirm: Option<Pending>,
    logo: Option<egui::TextureHandle>,
    frames: u64,

    // Sign-in and first start
    server_input: String,
    login_busy: bool,
    login_error: Option<String>,

    // Folders
    remote_spaces: Vec<SpaceInfo>,
    spaces_loading: bool,
    new_space_idx: usize,
    new_space_folder: String,
    new_space_vfs: bool,
    add_folder_open: bool,

    // Conflicts
    conflict_views: Vec<crate::conflicts::ConflictView>,
    conflict_ids: Vec<i64>,
    conflict_choice: oc_core::conflict::ConflictChoice,
    conflict_busy: bool,

    // Recover
    recover_tab: usize,
    versions_path: String,
    versions: Vec<VersionInfo>,
    versions_loaded: bool,
    trash_folder: String,
    trash: Vec<TrashItem>,
    trash_loaded: bool,
    /// Why the last listing of the Recover page failed.
    recover_error: Option<String>,
    trash_filter: String,
    trash_selected: HashSet<String>,
    recover_busy: bool,

    // Share
    share_path: String,
    share_access: oc_protocol::graph::LinkAccess,
    share_expiry: usize,
    share_date: String,
    share_password: String,
    share_link: Option<(String, String)>,
    share_busy: bool,

    // Settings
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
        theme::install_fonts(&cc.egui_ctx);
        theme::refresh(&cc.egui_ctx);
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(2).build().expect("tokio runtime");
        let cfg = AppConfig::load_or_default(&AppConfig::default_config_path()).unwrap_or_default();

        let pending_request = Arc::new(Mutex::new(Some(std::env::args().skip(1).collect::<Vec<_>>()).filter(|a| !a.is_empty())));
        let status = Arc::new(Mutex::new(None));
        let daemon_online = Arc::new(Mutex::new(false));
        let ipc_port = cfg.ipc_port;

        // Asks the service for its state every second, off the drawing thread.
        {
            let status_c = status.clone();
            let online_c = daemon_online.clone();
            let request_c = pending_request.clone();
            let ui_ctx = cc.egui_ctx.clone();
            std::thread::Builder::new()
                .name("ui-ipc-poll".into())
                .spawn(move || {
                    let poll_rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("poll rt");
                    loop {
                        match poll_rt.block_on(send_ipc_req(ipc_port, &IpcRequest::Status)) {
                            Ok(IpcResponse::Status(report)) => {
                                *status_c.lock().unwrap() = Some(*report);
                                *online_c.lock().unwrap() = true;
                            }
                            _ => *online_c.lock().unwrap() = false,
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
        let logo = cc.egui_ctx.load_texture(
            "logo",
            egui::ColorImage::from_rgba_unmultiplied([64, 64], include_bytes!("../../../../assets/window-64.rgba")),
            egui::TextureOptions::LINEAR,
        );
        let mut app = Self {
            rt,
            pending_request,
            page: Page::Home,
            server_input: cfg.account.as_ref().map(|a| a.server_url.clone()).unwrap_or_default(),
            perf_debounce_ms: cfg.performance.debounce_ms,
            perf_concurrency: cfg.performance.max_concurrent_transfers,
            perf_tus_mb: (cfg.performance.tus_threshold_bytes / 1_000_000).max(1),
            perf_poll_secs: cfg.performance.fallback_poll_secs,
            syncignore_text: settings::read_syncignore(cfg.spaces.first()),
            config: cfg,
            status,
            daemon_online,
            tx,
            rx,
            toasts: Vec::new(),
            confirm: None,
            logo: Some(logo),
            frames: 0,
            login_busy: false,
            login_error: None,
            remote_spaces: Vec::new(),
            spaces_loading: false,
            new_space_idx: 0,
            new_space_folder: String::new(),
            new_space_vfs: true,
            add_folder_open: false,
            conflict_views: Vec::new(),
            conflict_ids: Vec::new(),
            conflict_choice: oc_core::conflict::ConflictChoice::KeepBoth,
            conflict_busy: false,
            recover_tab: 0,
            versions_path: String::new(),
            versions: Vec::new(),
            versions_loaded: false,
            trash_folder: String::new(),
            trash: Vec::new(),
            trash_loaded: false,
            recover_error: None,
            trash_filter: String::new(),
            trash_selected: HashSet::new(),
            recover_busy: false,
            share_path: String::new(),
            share_access: Default::default(),
            share_expiry: 0,
            share_date: String::new(),
            share_password: String::new(),
            share_link: None,
            share_busy: false,
            update_token_input: String::new(),
            update_token_saved: oc_protocol::update::load_token().is_some(),
            autostart_enabled: oc_core::win_integration::is_autostart_enabled(),
            context_menu_enabled: oc_core::win_integration::is_context_menu_installed(),
            syncignore_space_idx: 0,
        };
        if app.config.account.is_some() && app.config.spaces.is_empty() {
            app.fetch_remote_spaces();
        }
        app
    }

    pub(crate) fn toast(&mut self, tone: Tone, text: impl Into<String>) {
        self.toasts.push(Toast { tone, text: text.into(), born: Instant::now() });
    }

    /// Changes the configuration *as it is on disk now* (the command line may have changed
    /// it since), saves it and tells the service.
    pub(crate) fn update_config(&mut self, change: impl FnOnce(&mut AppConfig)) -> anyhow::Result<()> {
        let path = AppConfig::default_config_path();
        let mut cfg = AppConfig::load_or_default(&path)?;
        change(&mut cfg);
        cfg.save_atomic(&path)?;
        self.config = cfg;
        if self.syncignore_space_idx >= self.config.spaces.len() {
            self.syncignore_space_idx = 0;
        }
        self.syncignore_text = settings::read_syncignore(self.config.spaces.get(self.syncignore_space_idx));
        self.send(IpcRequest::ReloadConfig);
        Ok(())
    }

    fn reload_local_config(&mut self) {
        if let Ok(c) = AppConfig::load_or_default(&AppConfig::default_config_path()) {
            self.config = c;
        }
    }

    /// Sends a request to the service without waiting for its answer.
    pub(crate) fn send(&self, req: IpcRequest) {
        let port = self.config.ipc_port;
        self.rt.spawn(async move {
            let _ = send_ipc_req(port, &req).await;
        });
    }

    /// Sends a request to the service and turns its answer into an event.
    pub(crate) fn ask(&self, req: IpcRequest, to_event: impl FnOnce(Result<IpcResponse, String>) -> UiEvent + Send + 'static) {
        let port = self.config.ipc_port;
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let res = match send_ipc_req(port, &req).await {
                Ok(IpcResponse::Error { message }) => Err(humanize(&message)),
                Ok(r) => Ok(r),
                Err(_) => Err("OpenCloud RS ne répond pas. Démarrez-le, puis réessayez.".to_string()),
            };
            let _ = tx.send(to_event(res));
        });
    }

    pub(crate) fn fetch_remote_spaces(&mut self) {
        let Some(acc) = &self.config.account else { return };
        self.spaces_loading = true;
        let url = acc.server_url.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let res = async {
                let http = oc_protocol::build_http_client()?;
                let tokens = oc_protocol::auth::TokenManager::from_keyring(http.clone(), &url)?;
                let tok = tokens.access_token().await?;
                oc_protocol::graph::list_spaces(&http, &url, &tok).await
            }
            .await
            .map_err(|e| humanize(&e.to_string()));
            let _ = tx.send(UiEvent::Spaces(res));
        });
    }

    /// Opens the browser to sign in to `server`.
    pub(crate) fn start_login(&mut self, server: String) {
        self.login_busy = true;
        self.login_error = None;
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let res = async {
                let http = oc_protocol::build_http_client()?;
                let base = oc_protocol::normalize_server_url(&server)?;
                let tokens = oc_protocol::auth::login_interactive(&http, &base).await?;
                oc_protocol::auth::save_tokens_to_keyring(&base, &tokens)?;
                let cfg_path = AppConfig::default_config_path();
                let mut cfg = AppConfig::load_or_default(&cfg_path)?;
                let keep_name = cfg.account.as_ref().filter(|a| a.server_url == base).and_then(|a| a.display_name.clone());
                cfg.account = Some(oc_core::config::AccountConfig { server_url: base.clone(), display_name: keep_name });
                cfg.save_atomic(&cfg_path)?;
                Ok::<_, anyhow::Error>(base)
            }
            .await
            .map_err(|e| humanize(&format!("{e:#}")));
            let _ = tx.send(UiEvent::LoginDone(res));
        });
    }

    fn process_events(&mut self) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                UiEvent::LoginDone(res) => {
                    self.login_busy = false;
                    match res {
                        Ok(_) => {
                            self.reload_local_config();
                            self.send(IpcRequest::ReloadConfig);
                            self.fetch_remote_spaces();
                            self.toast(Tone::Success, "Vous êtes connecté.");
                        }
                        Err(e) => self.login_error = Some(e),
                    }
                }
                UiEvent::Spaces(res) => {
                    self.spaces_loading = false;
                    match res {
                        Ok(list) => {
                            self.new_space_idx = list.iter().position(|s| s.drive_type.eq_ignore_ascii_case("personal")).unwrap_or(0);
                            self.remote_spaces = list;
                        }
                        Err(e) => self.toast(Tone::Error, format!("Impossible de lister vos espaces. {e}")),
                    }
                }
                UiEvent::ConflictDone(res) => {
                    self.conflict_busy = false;
                    self.conflict_ids.clear();
                    match res {
                        Ok(msg) => {
                            self.page = Page::Home;
                            self.toast(Tone::Success, msg);
                        }
                        Err(e) => self.toast(Tone::Error, e),
                    }
                }
                UiEvent::Versions(res) => {
                    self.recover_busy = false;
                    self.versions_loaded = true;
                    match res {
                        Ok(v) => self.versions = v,
                        Err(e) => self.recover_error = Some(e),
                    }
                }
                UiEvent::Trash(res) => {
                    self.recover_busy = false;
                    self.trash_loaded = true;
                    match res {
                        Ok(t) => self.trash = t,
                        Err(e) => self.recover_error = Some(e),
                    }
                }
                UiEvent::RecoverDone(res) => {
                    self.recover_busy = false;
                    match res {
                        Ok(m) => self.toast(Tone::Success, m),
                        Err(e) => self.toast(Tone::Error, e),
                    }
                }
                UiEvent::ShareDone(res) => {
                    self.share_busy = false;
                    match res {
                        Ok(url) => {
                            let _ = oc_core::win_integration::copy_to_clipboard(&url);
                            let what = share::describe_link(self.share_access, self.share_expiry_date().ok().flatten());
                            self.share_link = Some((url, what));
                        }
                        Err(e) => self.toast(Tone::Error, e),
                    }
                }
            }
        }
    }

    /// Shows what was asked on the command line (`opencloud-rs:conflicts`, `--versions <file>`,
    /// `--trash <folder>`, `--share <path>`).
    fn apply_request(&mut self, args: &[String]) {
        let arg = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).cloned();
        match args.first().map(String::as_str) {
            Some("opencloud-rs:conflicts") | Some("opencloud-rs:activity") => self.page = Page::Home,
            Some("opencloud-rs:account") | Some("opencloud-rs:settings") => self.page = Page::Settings,
            Some("opencloud-rs:folders") => self.go(Page::Folders),
            Some("opencloud-rs:share") => self.page = Page::Share,
            Some("opencloud-rs:recover") => self.go(Page::Recover),
            _ => {}
        }
        if let Some(p) = arg("--versions") {
            self.open_versions(p);
        }
        if let Some(p) = arg("--trash") {
            self.page = Page::Recover;
            self.recover_tab = 0;
            let canon = std::fs::canonicalize(&p).unwrap_or_else(|_| PathBuf::from(&p));
            if let Some(sp) = self.config.spaces.iter().find(|s| std::fs::canonicalize(&s.local_path).is_ok_and(|root| canon.starts_with(root))) {
                self.trash_folder = sp.local_path.display().to_string();
                self.trash_filter = canon
                    .strip_prefix(std::fs::canonicalize(&sp.local_path).unwrap_or_default())
                    .map(|r| r.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                self.load_trash();
            }
        }
        if let Some(p) = arg("--share") {
            self.open_share(p);
        }
    }

    pub(crate) fn open_share(&mut self, path: String) {
        self.page = Page::Share;
        self.share_path = path;
        self.share_link = None;
    }

    pub(crate) fn open_versions(&mut self, path: String) {
        self.page = Page::Recover;
        self.recover_tab = 1;
        self.versions_path = path;
        self.load_versions();
    }

    pub(crate) fn load_versions(&mut self) {
        self.recover_busy = true;
        self.versions.clear();
        self.versions_loaded = false;
        self.recover_error = None;
        self.ask(IpcRequest::ListVersions { local_path: self.versions_path.trim().to_string() }, |r| {
            UiEvent::Versions(r.and_then(|r| match r {
                IpcResponse::Versions { items } => Ok(items),
                _ => Err("Réponse inattendue d'OpenCloud RS.".into()),
            }))
        });
    }

    pub(crate) fn load_trash(&mut self) {
        if self.trash_folder.is_empty() {
            match self.config.spaces.first() {
                Some(s) => self.trash_folder = s.local_path.display().to_string(),
                None => return,
            }
        }
        self.recover_busy = true;
        self.trash.clear();
        self.trash_selected.clear();
        self.recover_error = None;
        self.ask(IpcRequest::ListTrash { local_path: self.trash_folder.clone() }, |r| {
            UiEvent::Trash(r.and_then(|r| match r {
                IpcResponse::Trash { items } => Ok(items),
                _ => Err("Réponse inattendue d'OpenCloud RS.".into()),
            }))
        });
    }

    /// First synced folder (where file pickers start).
    pub(crate) fn default_folder(&self) -> PathBuf {
        self.config.spaces.first().map(|s| s.local_path.clone()).unwrap_or_default()
    }

    /// Where `rel_path` of the space named `space_name` is on this PC.
    pub(crate) fn local_path_of(&self, space_name: &str, rel_path: &str) -> Option<PathBuf> {
        let sp = self.config.spaces.iter().find(|s| s.name == space_name)?;
        Some(sp.local_path.join(rel_path.replace('/', "\\")))
    }

    pub(crate) fn space_name(&self, space_id: &str) -> String {
        self.config.spaces.iter().find(|s| s.space_id == space_id).map(|s| s.name.clone()).unwrap_or_default()
    }

    fn nav(&mut self, ui: &mut egui::Ui, report: Option<&DaemonStatusReport>, online: bool) {
        let th = t();
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.add_space(10.0);
            if let Some(logo) = &self.logo {
                ui.add(egui::Image::new(logo).fit_to_exact_size(egui::vec2(22.0, 22.0)));
            }
            ui.label(kit::strong("OpenCloud RS"));
        });
        ui.add_space(14.0);
        let attention = report.map(home::attention_count).unwrap_or(0);
        let home_sel = matches!(self.page, Page::Home | Page::Conflict(_));
        for (page, icon, label, badge, sel) in [
            (Page::Home, ic::HOME, "Accueil", attention, home_sel),
            (Page::Share, ic::LINK, "Partager", 0, self.page == Page::Share),
            (Page::Recover, ic::HISTORY, "Récupérer", 0, self.page == Page::Recover),
            (Page::Folders, ic::FOLDER, "Dossiers", 0, self.page == Page::Folders),
        ] {
            if kit::nav_item(ui, icon, label, sel, badge).clicked() {
                self.go(page);
            }
        }
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            ui.add_space(4.0);
            // Account: who is signed in, to which server, and whether it answers.
            let server = self.config.account.as_ref().map(|a| host_of(&a.server_url)).unwrap_or_default();
            let name = report.and_then(|r| r.user_name.clone()).or_else(|| self.config.account.as_ref().and_then(|a| a.display_name.clone()));
            let expired = report.is_some_and(home::session_expired);
            let (dot, state) = if !online {
                (th.text3, "OpenCloud RS est arrêté")
            } else if expired {
                (th.caution, "Session expirée")
            } else {
                (th.success, "Connecté")
            };
            let resp = ui
                .scope_builder(egui::UiBuilder::new().sense(egui::Sense::click()), |ui| {
                    egui::Frame::new().inner_margin(Margin::symmetric(10, 8)).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            kit::avatar(ui, &kit::initials(name.as_deref().unwrap_or(&server)), 32.0);
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 0.0;
                                ui.add(egui::Label::new(kit::strong(name.clone().unwrap_or_else(|| "Votre compte".into()))).truncate());
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    ui.label(RichText::new("●").size(9.0).color(dot));
                                    ui.add(egui::Label::new(kit::caption(if server.is_empty() { state.to_string() } else { server.clone() })).truncate());
                                });
                            });
                        });
                    });
                })
                .response
                .on_hover_text(state);
            if resp.hovered() {
                ui.painter().rect_filled(resp.rect, 4.0, th.hover);
            }
            if resp.clicked() {
                self.go(Page::Settings);
            }
            ui.painter().hline(resp.rect.x_range(), resp.rect.top() - 4.0, egui::Stroke::new(1.0_f32, th.divider));
            ui.add_space(8.0);
            if kit::nav_item(ui, ic::SETTINGS, "Paramètres", self.page == Page::Settings, 0).clicked() {
                self.go(Page::Settings);
            }
        });
    }

    pub(crate) fn go(&mut self, page: Page) {
        self.page = page;
        match page {
            Page::Recover if self.recover_tab == 0 && !self.trash_loaded && !self.recover_busy => self.load_trash(),
            Page::Folders if self.remote_spaces.is_empty() && !self.spaces_loading => self.fetch_remote_spaces(),
            _ => {}
        }
    }

    fn draw_toasts(&mut self, ctx: &egui::Context) {
        let th = t();
        let now = Instant::now();
        self.toasts.retain(|t| now.duration_since(t.born) < Duration::from_secs(if t.tone == Tone::Error { 10 } else { 5 }));
        if self.toasts.is_empty() {
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(500));
        let mut close = None;
        egui::Area::new(egui::Id::new("toasts"))
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-20.0, -20.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                for (i, toast) in self.toasts.iter().enumerate().rev().take(3) {
                    let (fg, icon) = match toast.tone {
                        Tone::Success => (th.success, ic::DONE),
                        Tone::Error => (th.critical, ic::ERROR),
                        Tone::Info => (th.accent, ic::INFO),
                    };
                    egui::Frame::popup(ui.style()).inner_margin(Margin::symmetric(14, 12)).show(ui, |ui| {
                        ui.set_max_width(380.0);
                        ui.horizontal(|ui| {
                            ui.label(kit::glyph(icon, 16.0, fg));
                            ui.add(egui::Label::new(&toast.text).wrap());
                            if kit::text_button(ui, kit::glyph('\u{E711}', 10.0, th.text2)).on_hover_text("Fermer").clicked() {
                                close = Some(i);
                            }
                        });
                    });
                    ui.add_space(8.0);
                }
            });
        if let Some(i) = close {
            self.toasts.remove(i);
        }
    }

    fn draw_confirm(&mut self, ctx: &egui::Context) {
        let Some(pending) = self.confirm.clone() else { return };
        let (heading, body, action) = match &pending {
            Pending::RemoveFolder { name, .. } => (
                format!("Arrêter de synchroniser « {name} » ?"),
                "Les fichiers déjà sur ce PC y restent, et rien n'est supprimé sur le serveur. Les prochaines modifications ne seront plus synchronisées.".to_string(),
                "Arrêter la synchronisation",
            ),
            Pending::RestoreVersion { when, .. } => (
                "Restaurer cette version ?".to_string(),
                format!("La version enregistrée {when} redevient la version actuelle. L'actuelle reste disponible dans l'historique."),
                "Restaurer",
            ),
        };
        let mut decided: Option<bool> = None;
        let modal = egui::Modal::new(egui::Id::new("confirm")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.label(kit::subtitle(heading));
            ui.add_space(4.0);
            ui.add(egui::Label::new(body).wrap());
            ui.add_space(20.0);
            ui.horizontal(|ui| {
                kit::trailing(ui, |ui| {
                    if kit::button(ui, "Annuler").clicked() {
                        decided = Some(false);
                    }
                    if kit::primary_button(ui, action).clicked() {
                        decided = Some(true);
                    }
                });
            });
        });
        if modal.should_close() && decided.is_none() {
            decided = Some(false);
        }
        match decided {
            Some(true) => {
                self.confirm = None;
                self.run_pending(pending);
            }
            Some(false) => self.confirm = None,
            None => {}
        }
    }

    fn run_pending(&mut self, pending: Pending) {
        match pending {
            Pending::RemoveFolder { space_id, name } => match self.update_config(|c| c.spaces.retain(|s| s.space_id != space_id)) {
                Ok(()) => self.toast(Tone::Success, format!("« {name} » n'est plus synchronisé.")),
                Err(e) => self.toast(Tone::Error, e.to_string()),
            },
            Pending::RestoreVersion { path, key, .. } => {
                self.recover_busy = true;
                self.ask(IpcRequest::RestoreVersion { local_path: path, key }, |r| {
                    UiEvent::RecoverDone(r.map(|_| "Version restaurée. Elle est maintenant la version actuelle.".to_string()))
                });
            }
        }
    }
}

impl eframe::App for OpenCloudApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.frames += 1;
        // Follows the light/dark mode and accent chosen in Windows.
        if self.frames % 120 == 1 {
            theme::refresh(ctx);
        }
        if self.frames <= 3 {
            theme::title_bar(t());
        }
        self.process_events();
        let request = self.pending_request.lock().unwrap().take();
        if let Some(args) = request {
            self.apply_request(&args);
        }
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
        if let Some(first) = dropped.first() {
            self.open_share(first.display().to_string());
        }

        let online = *self.daemon_online.lock().unwrap();
        let report = self.status.lock().unwrap().clone();
        let th = t();

        if self.config.account.is_none() || self.config.spaces.is_empty() {
            egui::CentralPanel::default().frame(egui::Frame::new().fill(th.layer).inner_margin(Margin::same(32))).show(ctx, |ui| {
                self.ui_onboarding(ui);
            });
        } else {
            egui::SidePanel::left("nav")
                .exact_width(232.0)
                .resizable(false)
                .show_separator_line(false)
                .frame(egui::Frame::new().fill(th.base).inner_margin(Margin::symmetric(8, 8)))
                .show(ctx, |ui| self.nav(ui, report.as_ref(), online));
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(th.layer).stroke(egui::Stroke::new(1.0_f32, th.divider)).inner_margin(Margin { left: 36, right: 36, top: 28, bottom: 20 }))
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                        // Long lines are hard to follow on a wide window.
                        let w = ui.available_width().min(920.0);
                        ui.set_max_width(w);
                        match self.page {
                            Page::Home => self.ui_home(ui, online, report.as_ref()),
                            Page::Conflict(id) => self.ui_conflict(ui, id, report.as_ref()),
                            Page::Share => self.ui_share(ui),
                            Page::Recover => self.ui_recover(ui),
                            Page::Folders => self.ui_folders(ui, report.as_ref()),
                            Page::Settings => self.ui_settings(ui, report.as_ref()),
                        }
                        ui.add_space(24.0);
                    });
                });
        }
        self.draw_add_folder(ctx);
        self.draw_confirm(ctx);
        self.draw_toasts(ctx);
    }
}

/// "cloud.exemple.fr" from "https://cloud.exemple.fr/".
pub(crate) fn host_of(url: &str) -> String {
    let s = url.split("://").nth(1).unwrap_or(url);
    s.split('/').next().unwrap_or(s).to_string()
}

/// "5A / Forensic" for "5A/Forensic/rapport.docx" in Personnel (the space name alone at its
/// root).
pub(crate) fn location(space: &str, rel_path: &str) -> String {
    let parent = Path::new(rel_path).parent().map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_default();
    if parent.is_empty() { space.to_string() } else { parent.replace('/', " / ") }
}

pub(crate) fn file_name(rel_path: &str) -> String {
    rel_path.rsplit(['/', '\\']).next().unwrap_or(rel_path).to_string()
}

/// A technical error said in the user's words: what happened and what to do.
pub(crate) fn humanize(raw: &str) -> String {
    let l = raw.to_lowercase();
    if l.contains("401") || l.contains("unauthorized") || l.contains("invalid_grant") {
        "Votre session a expiré. Reconnectez-vous dans Paramètres.".into()
    } else if l.contains("dns") || l.contains("connect") || l.contains("timed out") || l.contains("timeout") {
        "Le serveur ne répond pas. Vérifiez votre connexion et l'adresse du serveur.".into()
    } else if l.contains("quota") || l.contains("507") {
        "Votre espace sur le serveur est plein.".into()
    } else if l.contains("not inside a synced") || l.contains("not in a synced") || l.contains("no synced") {
        "Ce fichier n'est pas dans un dossier synchronisé.".into()
    } else if l.contains("404") || l.contains("not found") {
        "Introuvable sur le serveur : l'élément a peut-être été déplacé ou supprimé.".into()
    } else {
        let first = raw.lines().next().unwrap_or(raw).trim();
        let mut s: String = first.chars().take(160).collect();
        if first.chars().count() > 160 {
            s.push('…');
        }
        s
    }
}

async fn send_ipc_req(port: u16, req: &IpcRequest) -> anyhow::Result<IpcResponse> {
    Ok(oc_core::ipc_types::send_request(port, req).await?)
}

/// What the Folders page and the first start need from a remote space.
pub(crate) fn new_space_config(sp: &SpaceInfo, folder: &str, vfs: bool) -> SpaceSyncConfig {
    let path = if folder.trim().is_empty() {
        dirs::home_dir().unwrap_or_else(|| PathBuf::from("C:\\")).join("OpenCloud").join(&sp.name)
    } else {
        PathBuf::from(folder.trim())
    };
    SpaceSyncConfig {
        space_id: sp.id.clone(),
        name: sp.name.clone(),
        local_path: path,
        dav_url: sp.webdav_url.clone(),
        mode: if vfs { oc_core::config::SyncMode::Vfs } else { oc_core::config::SyncMode::Local },
        paused: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_and_errors_read_plainly() {
        assert_eq!(host_of("https://cloud.exemple.fr/"), "cloud.exemple.fr");
        assert_eq!(location("Personnel", "5A/Forensic/r.docx"), "5A / Forensic");
        assert_eq!(location("Personnel", "r.docx"), "Personnel");
        assert_eq!(file_name("5A/Forensic/r.docx"), "r.docx");
        assert!(humanize("HTTP 401 Unauthorized").starts_with("Votre session a expiré"));
        assert!(humanize("error sending request: dns error").starts_with("Le serveur ne répond pas"));
    }
}
