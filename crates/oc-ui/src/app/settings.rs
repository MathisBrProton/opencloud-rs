//! Settings: account, Windows integration, updates; the technical settings are folded under
//! "Avancé".

use eframe::egui::{self, RichText};
use oc_core::config::SpaceSyncConfig;
use oc_core::ipc_types::{DaemonStatusReport, IpcRequest};

use super::{host_of, OpenCloudApp};
use crate::kit::{self, Tone};
use crate::theme::t;

pub(crate) fn read_syncignore(space: Option<&SpaceSyncConfig>) -> String {
    space
        .and_then(|s| std::fs::read_to_string(s.local_path.join(".syncignore")).ok())
        .unwrap_or_else(|| "# Un nom ou un motif par ligne, par exemple :\n# node_modules\n# *.tmp\n".into())
}

impl OpenCloudApp {
    pub(crate) fn ui_settings(&mut self, ui: &mut egui::Ui, report: Option<&DaemonStatusReport>) {
        let th = t();
        kit::title(ui, "Paramètres");
        ui.add_space(18.0);

        // Account
        kit::section(ui, "Compte");
        let server = self.config.account.as_ref().map(|a| a.server_url.clone()).unwrap_or_default();
        let known = report.and_then(|r| r.user_name.clone());
        let name = known.clone().unwrap_or_else(|| "Votre compte".into());
        let initials = kit::initials(known.as_deref().unwrap_or(&host_of(&server)));
        let expired = report.is_some_and(super::home::session_expired);
        egui::Frame::new().inner_margin(egui::Margin::symmetric(4, 12)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 14.0;
                kit::avatar(ui, &initials, 44.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.label(kit::strong(&name));
                    ui.label(kit::caption(host_of(&server)));
                    if expired {
                        ui.label(RichText::new("Session expirée").size(crate::theme::CAPTION).color(th.caution));
                    }
                });
                kit::trailing(ui, |ui| {
                    let relogin = if expired { kit::primary_button(ui, "Se reconnecter") } else { kit::button(ui, "Se reconnecter") };
                    if relogin.clicked() && !self.login_busy {
                        self.start_login(server.clone());
                    }
                    if kit::button(ui, "Ouvrir dans le navigateur").clicked() {
                        let _ = oc_core::win_integration::open_url(&server);
                    }
                });
            });
        });
        if self.login_busy {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(kit::secondary("Terminez la connexion dans votre navigateur…"));
            });
        }
        if let Some(e) = self.login_error.clone() {
            kit::notice(ui, Tone::Error, &e);
        }
        ui.add_space(22.0);

        // Windows
        kit::section(ui, "Général");
        let mut autostart = self.autostart_enabled;
        kit::setting_row(ui, "Lancer OpenCloud RS au démarrage de Windows", Some("La synchronisation reprend dès que vous ouvrez votre session."), |ui| {
            kit::toggle(ui, &mut autostart);
        });
        if autostart != self.autostart_enabled {
            self.autostart_enabled = autostart;
            if let Ok(cur) = std::env::current_exe() {
                if let Err(e) = oc_core::win_integration::set_autostart(autostart, &cur.with_file_name("opencloud-rs-app.exe")) {
                    self.toast(Tone::Error, e.to_string());
                }
            }
        }
        let mut menu = self.context_menu_enabled;
        kit::setting_row(
            ui,
            "Actions dans le clic droit de l'Explorateur",
            Some("Partager, versions précédentes et éléments supprimés, dans vos dossiers synchronisés."),
            |ui| {
                kit::toggle(ui, &mut menu);
            },
        );
        if menu != self.context_menu_enabled {
            self.context_menu_enabled = menu;
            if let Ok(cur) = std::env::current_exe() {
                let roots: Vec<_> = self.config.spaces.iter().map(|s| s.local_path.clone()).collect();
                if let Err(e) = oc_core::win_integration::set_context_menu(menu, &cur.with_file_name("opencloud-rs.exe"), &roots) {
                    self.toast(Tone::Error, e.to_string());
                }
            }
        }
        ui.add_space(22.0);

        // Updates
        kit::section(ui, "Mises à jour");
        let version = env!("CARGO_PKG_VERSION");
        let state = match report.map(|r| r.update.clone()) {
            Some(u) if u.installing => format!("Installation de la version {}…", u.available.unwrap_or_default()),
            Some(u) if u.available.is_some() => format!("La version {} est disponible.", u.available.unwrap_or_default()),
            Some(u) if u.last_error.is_some() => "La dernière recherche a échoué. Un jeton GitHub est peut-être nécessaire.".to_string(),
            Some(u) if u.last_check_unix > 0 => format!("À jour. Dernière recherche {}.", kit::ago(u.last_check_unix)),
            _ => "Aucune recherche pour l'instant.".to_string(),
        };
        let mut search = false;
        kit::setting_row(ui, &format!("OpenCloud RS {version}"), Some(&state), |ui| {
            search = kit::button(ui, "Rechercher des mises à jour").clicked();
        });
        if search {
            self.send(IpcRequest::CheckUpdate);
            self.toast(Tone::Info, "Recherche de mises à jour…");
        }
        let mut auto = self.config.update.enabled;
        kit::setting_row(ui, "Installer les mises à jour automatiquement", Some("Quand aucun fichier n'est en cours de transfert. L'application redémarre d'elle-même."), |ui| {
            kit::toggle(ui, &mut auto);
        });
        if auto != self.config.update.enabled {
            if let Err(e) = self.update_config(|c| c.update.enabled = auto) {
                self.toast(Tone::Error, e.to_string());
            }
        }
        let saved = self.update_token_saved;
        kit::setting_row(
            ui,
            "Jeton d'accès GitHub",
            Some("Nécessaire tant que le dépôt des versions est privé. Il est rangé dans le Gestionnaire d'identification Windows."),
            |ui| {
                if kit::button(ui, "Enregistrer").clicked() {
                    match oc_protocol::update::save_token(&self.update_token_input) {
                        Ok(()) => {
                            self.update_token_saved = !self.update_token_input.trim().is_empty();
                            self.update_token_input.clear();
                            self.toast(Tone::Success, if self.update_token_saved { "Jeton enregistré." } else { "Jeton retiré." });
                            self.send(IpcRequest::CheckUpdate);
                        }
                        Err(e) => self.toast(Tone::Error, e.to_string()),
                    }
                }
                ui.add(egui::TextEdit::singleline(&mut self.update_token_input).password(true).hint_text(if saved { "Enregistré" } else { "Aucun" }).desired_width(200.0));
            },
        );
        ui.add_space(22.0);

        // Technical settings, folded.
        egui::CollapsingHeader::new(kit::strong("Avancé")).id_salt("advanced").show(ui, |ui| {
            ui.add_space(6.0);
            ui.label(kit::secondary("Exclusions : fichiers et dossiers jamais synchronisés."));
            if self.config.spaces.len() > 1 {
                let before = self.syncignore_space_idx;
                egui::ComboBox::from_id_salt("syncignore-space")
                    .selected_text(self.config.spaces.get(self.syncignore_space_idx).map(|s| s.name.clone()).unwrap_or_default())
                    .show_ui(ui, |ui| {
                        for (i, sp) in self.config.spaces.iter().enumerate() {
                            ui.selectable_value(&mut self.syncignore_space_idx, i, &sp.name);
                        }
                    });
                if before != self.syncignore_space_idx {
                    self.syncignore_text = read_syncignore(self.config.spaces.get(self.syncignore_space_idx));
                }
            }
            ui.add(egui::TextEdit::multiline(&mut self.syncignore_text).code_editor().desired_rows(5).desired_width(f32::INFINITY));
            if kit::button(ui, "Enregistrer les exclusions").clicked() {
                if let Some(sp) = self.config.spaces.get(self.syncignore_space_idx) {
                    match std::fs::write(sp.local_path.join(".syncignore"), &self.syncignore_text) {
                        Ok(()) => {
                            self.send(IpcRequest::ReloadConfig);
                            self.toast(Tone::Success, "Exclusions enregistrées.");
                        }
                        Err(e) => self.toast(Tone::Error, e.to_string()),
                    }
                }
            }
            ui.add_space(18.0);
            ui.label(kit::secondary("Performances. Les valeurs par défaut conviennent dans presque tous les cas."));
            egui::Grid::new("perf").num_columns(2).spacing([24.0, 12.0]).show(ui, |ui| {
                ui.label("Délai avant d'envoyer une modification");
                ui.add(egui::Slider::new(&mut self.perf_debounce_ms, 50..=1000).suffix(" ms"));
                ui.end_row();
                ui.label("Transferts simultanés");
                ui.add(egui::Slider::new(&mut self.perf_concurrency, 1..=16));
                ui.end_row();
                ui.label("Envoyer par morceaux au-delà de");
                ui.add(egui::Slider::new(&mut self.perf_tus_mb, 1..=50).suffix(" Mo"));
                ui.end_row();
                ui.label("Vérification complète toutes les");
                ui.add(egui::Slider::new(&mut self.perf_poll_secs, 15..=300).suffix(" s"));
                ui.end_row();
            });
            if kit::button(ui, "Appliquer").clicked() {
                let (d, c, tus, p) = (self.perf_debounce_ms, self.perf_concurrency, self.perf_tus_mb * 1_000_000, self.perf_poll_secs);
                match self.update_config(|cfg| {
                    cfg.performance.debounce_ms = d;
                    cfg.performance.max_concurrent_transfers = c;
                    cfg.performance.tus_threshold_bytes = tus;
                    cfg.performance.fallback_poll_secs = p;
                }) {
                    Ok(()) => self.toast(Tone::Success, "Réglages appliqués."),
                    Err(e) => self.toast(Tone::Error, e.to_string()),
                }
            }
            ui.add_space(18.0);
            ui.label(kit::secondary("Diagnostic"));
            if let Some(r) = report {
                let live = if r.snapshot.sse_connected { "reçues en direct" } else { "vérifiées périodiquement" };
                ui.label(kit::caption(format!("Mémoire utilisée par le service : {:.0} Mo. Modifications du serveur {live}.", r.rss_mb)));
            }
            if kit::button(ui, "Ouvrir le dossier des journaux").clicked() {
                if let Some(dir) = dirs::data_local_dir() {
                    let _ = oc_core::win_integration::open_path(&dir.join("opencloud-rs").join("logs"));
                }
            }
        });
    }
}
