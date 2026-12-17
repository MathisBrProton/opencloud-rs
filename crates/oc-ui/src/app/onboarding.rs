//! First start: sign in, then choose what to sync. Nothing else is shown until it is done.

use eframe::egui;

use super::OpenCloudApp;
use crate::kit::{self, Tone};

impl OpenCloudApp {
    pub(crate) fn ui_onboarding(&mut self, ui: &mut egui::Ui) {
        let signed_in = self.config.account.is_some();
        ui.add_space((ui.available_height() * 0.12).max(16.0));
        ui.vertical_centered(|ui| {
            ui.set_max_width(520.0);
            if let Some(logo) = &self.logo {
                ui.add(egui::Image::new(logo).fit_to_exact_size(egui::vec2(56.0, 56.0)));
            }
            ui.add_space(16.0);
            if !signed_in {
                kit::title(ui, "Bienvenue dans OpenCloud RS");
                ui.label(kit::secondary("Synchronisez vos fichiers OpenCloud avec ce PC."));
            } else {
                kit::title(ui, "Que voulez-vous synchroniser ?");
                ui.label(kit::secondary("Vous pourrez en ajouter d'autres plus tard, dans Dossiers."));
            }
        });
        ui.add_space(28.0);
        let width = 520.0f32.min(ui.available_width());
        let pad = ((ui.available_width() - width) / 2.0).max(0.0);
        ui.horizontal(|ui| {
            ui.add_space(pad);
            ui.vertical(|ui| {
                ui.set_width(width);
                if signed_in {
                    self.space_picker(ui);
                    ui.add_space(22.0);
                    let ready = !self.spaces_loading && !self.remote_spaces.is_empty();
                    if ui.add_enabled_ui(ready, |ui| kit::primary_button(ui, "Commencer la synchronisation")).inner.clicked() {
                        self.add_chosen_space();
                    }
                    if !self.spaces_loading && self.remote_spaces.is_empty() {
                        ui.add_space(8.0);
                        if kit::button(ui, "Réessayer").clicked() {
                            self.fetch_remote_spaces();
                        }
                    }
                    return;
                }
                ui.label("Adresse de votre serveur");
                let edit = ui.add(egui::TextEdit::singleline(&mut self.server_input).hint_text("cloud.exemple.fr").desired_width(f32::INFINITY));
                ui.add_space(16.0);
                let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let label = if self.login_busy { "Connexion…" } else { "Se connecter" };
                let go = ui.add_enabled_ui(!self.login_busy, |ui| kit::primary_button(ui, label)).inner.clicked() || (enter && !self.login_busy);
                if go {
                    let url = self.server_input.trim().to_string();
                    if url.is_empty() {
                        self.login_error = Some("Saisissez l'adresse de votre serveur OpenCloud.".into());
                    } else {
                        let url = if url.contains("://") { url } else { format!("https://{url}") };
                        self.start_login(url);
                    }
                }
                ui.add_space(12.0);
                if self.login_busy {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(kit::secondary("Terminez la connexion dans la page qui s'est ouverte dans votre navigateur."));
                    });
                } else if let Some(e) = self.login_error.clone() {
                    kit::notice(ui, Tone::Error, &e);
                } else {
                    ui.label(kit::caption("Une page de connexion s'ouvrira dans votre navigateur. Votre mot de passe n'est jamais saisi dans cette application."));
                }
            });
        });
    }
}
