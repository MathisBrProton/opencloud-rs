//! Share: a public link to a synced file or folder, with who can do what and until when.

use eframe::egui::{self, RichText};
use oc_core::ipc_types::{IpcRequest, IpcResponse};
use oc_protocol::graph::{LinkAccess, LinkOptions};

use super::{file_name, OpenCloudApp, UiEvent};
use crate::kit::{self, ic, Tone};
use crate::theme::t;

const EXPIRY: [&str; 5] = ["Jamais", "Dans 1 jour", "Dans 7 jours", "Dans 30 jours", "À une date précise"];

/// "Toute personne ayant le lien peut voir et télécharger, jusqu'au 24 décembre."
pub(crate) fn describe_link(access: LinkAccess, until: Option<chrono::NaiveDate>) -> String {
    let what = match access {
        LinkAccess::Read => "voir et télécharger",
        LinkAccess::Edit => "modifier",
        LinkAccess::Upload => "déposer des fichiers",
    };
    match until {
        Some(d) => format!("Toute personne ayant le lien peut {what}, jusqu'au {}.", d.format("%d/%m/%Y")),
        None => format!("Toute personne ayant le lien peut {what}."),
    }
}

impl OpenCloudApp {
    /// The chosen expiry date: none, or the day it ends; an error if the typed date is wrong.
    pub(crate) fn share_expiry_date(&self) -> Result<Option<chrono::NaiveDate>, String> {
        let today = chrono::Local::now().date_naive();
        Ok(match self.share_expiry {
            1 => Some(today + chrono::Days::new(1)),
            2 => Some(today + chrono::Days::new(7)),
            3 => Some(today + chrono::Days::new(30)),
            4 => {
                let d = chrono::NaiveDate::parse_from_str(self.share_date.trim(), "%d/%m/%Y").map_err(|_| "Saisissez une date au format JJ/MM/AAAA.".to_string())?;
                if d <= today {
                    return Err("Choisissez une date à venir.".into());
                }
                Some(d)
            }
            _ => None,
        })
    }

    pub(crate) fn ui_share(&mut self, ui: &mut egui::Ui) {
        let th = t();
        kit::title(ui, "Partager");
        ui.add_space(16.0);

        if self.share_path.trim().is_empty() {
            if kit::empty_state(ui, ic::LINK, "Partagez un fichier ou un dossier", "Glissez-le sur cette fenêtre, ou choisissez-le dans vos dossiers synchronisés.", Some("Choisir un fichier")) {
                if let Some(f) = rfd::FileDialog::new().set_directory(self.default_folder()).pick_file() {
                    self.open_share(f.display().to_string());
                }
            }
            ui.vertical_centered(|ui| {
                if kit::text_button(ui, RichText::new("Choisir un dossier").color(th.accent)).clicked() {
                    if let Some(f) = rfd::FileDialog::new().set_directory(self.default_folder()).pick_folder() {
                        self.open_share(f.display().to_string());
                    }
                }
            });
            return;
        }

        let path = std::path::PathBuf::from(self.share_path.trim());
        let is_dir = path.is_dir();
        let name = file_name(&self.share_path);
        let parent = path.parent().and_then(|p| p.file_name()).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        let size = if is_dir { "Dossier".to_string() } else { std::fs::metadata(&path).map(|m| kit::size(m.len())).unwrap_or_default() };
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 14.0;
            kit::file_glyph(ui, &name, is_dir, 32.0);
            kit::two_lines(ui, kit::strong(&name), kit::caption(format!("{parent} · {size}")), 110.0);
            kit::trailing(ui, |ui| {
                if kit::button(ui, "Changer").clicked() {
                    let pick = if is_dir { rfd::FileDialog::new().pick_folder() } else { rfd::FileDialog::new().set_directory(self.default_folder()).pick_file() };
                    if let Some(f) = pick {
                        self.open_share(f.display().to_string());
                    }
                }
            });
        });
        ui.add_space(22.0);

        if !is_dir && self.share_access == LinkAccess::Upload {
            self.share_access = LinkAccess::Read;
        }
        let before = (self.share_access, self.share_expiry, self.share_date.clone(), self.share_password.clone());
        egui::Grid::new("share-options").num_columns(2).spacing([32.0, 16.0]).min_col_width(220.0).show(ui, |ui| {
            ui.label("Les personnes ayant le lien peuvent");
            let label = |a: LinkAccess| match a {
                LinkAccess::Read => "Voir et télécharger",
                LinkAccess::Edit => "Modifier",
                LinkAccess::Upload => "Déposer des fichiers",
            };
            egui::ComboBox::from_id_salt("access").width(260.0).selected_text(label(self.share_access)).show_ui(ui, |ui| {
                ui.selectable_value(&mut self.share_access, LinkAccess::Read, label(LinkAccess::Read));
                ui.selectable_value(&mut self.share_access, LinkAccess::Edit, label(LinkAccess::Edit));
                if is_dir {
                    ui.selectable_value(&mut self.share_access, LinkAccess::Upload, label(LinkAccess::Upload));
                }
            });
            ui.end_row();

            ui.label("Le lien expire");
            ui.vertical(|ui| {
                egui::ComboBox::from_id_salt("expiry").width(260.0).selected_text(EXPIRY[self.share_expiry]).show_ui(ui, |ui| {
                    for (i, l) in EXPIRY.iter().enumerate() {
                        ui.selectable_value(&mut self.share_expiry, i, *l);
                    }
                });
                if self.share_expiry == 4 {
                    ui.add(egui::TextEdit::singleline(&mut self.share_date).hint_text("JJ/MM/AAAA").desired_width(260.0));
                }
            });
            ui.end_row();

            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 1.0;
                ui.label("Mot de passe");
                ui.label(kit::caption("Facultatif"));
            });
            ui.add(egui::TextEdit::singleline(&mut self.share_password).password(true).hint_text("Aucun").desired_width(260.0));
            ui.end_row();
        });
        if before != (self.share_access, self.share_expiry, self.share_date.clone(), self.share_password.clone()) {
            self.share_link = None;
        }
        let date = self.share_expiry_date();
        if let (Err(e), true) = (&date, self.share_expiry == 4 && !self.share_date.trim().is_empty()) {
            ui.label(RichText::new(e).size(crate::theme::CAPTION).color(th.critical));
        }
        ui.add_space(20.0);

        if let Some((url, what)) = self.share_link.clone() {
            kit::notice(ui, Tone::Success, &format!("Lien copié dans le presse-papiers. {what}"));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.add(egui::Label::new(RichText::new(&url).color(th.text2)).truncate());
                kit::trailing(ui, |ui| {
                    if kit::button(ui, "Ouvrir").clicked() {
                        let _ = oc_core::win_integration::open_url(&url);
                    }
                    if kit::button(ui, "Copier").clicked() {
                        let _ = oc_core::win_integration::copy_to_clipboard(&url);
                        self.toast(Tone::Success, "Lien copié.");
                    }
                });
            });
        } else {
            let label = if self.share_busy { "Création du lien…" } else { "Copier le lien" };
            let clicked = ui.add_enabled_ui(!self.share_busy, |ui| kit::primary_button(ui, label)).inner.clicked();
            if clicked {
                match date {
                    Err(e) => self.toast(Tone::Error, e),
                    Ok(until) => {
                        self.share_busy = true;
                        let options = LinkOptions {
                            access: self.share_access,
                            password: Some(self.share_password.clone()).filter(|p| !p.is_empty()),
                            expire_date: until.map(|d| d.format("%Y-%m-%d").to_string()),
                        };
                        // The service creates the link with its own session: two processes
                        // refreshing the same sign-in could sign each other out.
                        self.ask(IpcRequest::CreateShare { local_path: self.share_path.trim().to_string(), options: Some(options) }, |r| {
                            UiEvent::ShareDone(r.and_then(|r| match r {
                                IpcResponse::ShareLink { url } => Ok(url),
                                _ => Err("Réponse inattendue d'OpenCloud RS.".into()),
                            }))
                        });
                    }
                }
            }
        }
        ui.add_space(28.0);
        ui.label(kit::caption("Vous pouvez aussi glisser un fichier sur cette fenêtre, ou faire un clic droit dessus dans l'Explorateur."));
    }
}
