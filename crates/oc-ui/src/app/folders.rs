//! Folders: what is synced to where, and adding or removing a folder.

use eframe::egui::{self, RichText};
use oc_core::config::SyncMode;
use oc_core::ipc_types::DaemonStatusReport;

use super::{new_space_config, OpenCloudApp, Pending};
use crate::kit::{self, ic, Tone};
use crate::theme::t;

impl OpenCloudApp {
    pub(crate) fn ui_folders(&mut self, ui: &mut egui::Ui, _report: Option<&DaemonStatusReport>) {
        ui.horizontal(|ui| {
            kit::title(ui, "Dossiers");
            kit::trailing(ui, |ui| {
                if kit::button(ui, &format!("{}  Ajouter un dossier", ic::ADD)).clicked() {
                    self.open_add_folder();
                }
            });
        });
        ui.label(kit::secondary("Les espaces OpenCloud synchronisés avec ce PC."));
        ui.add_space(18.0);

        let spaces = self.config.spaces.clone();
        let n = spaces.len();
        let mut toggle = None;
        for (i, sp) in spaces.iter().enumerate() {
            let mode = match sp.mode {
                SyncMode::Vfs => "Fichiers à la demande",
                SyncMode::Local => "Tous les fichiers sur ce PC",
            };
            let state = if sp.paused { format!("{mode} · suspendu") } else { mode.to_string() };
            let (_, resp) = kit::row(ui, None, i + 1 < n, |ui| {
                ui.label(kit::glyph(ic::FOLDER, 28.0, kit::file_icon("", true).1));
                kit::two_lines(ui, kit::strong(&sp.name), kit::caption(format!("{} · {state}", sp.local_path.display())), 140.0);
                kit::trailing(ui, |ui| {
                    ui.menu_button(kit::glyph(ic::MORE, 15.0, t().text), |ui| {
                        if ui.button(if sp.paused { "Reprendre la synchronisation" } else { "Suspendre la synchronisation" }).clicked() {
                            toggle = Some((sp.space_id.clone(), !sp.paused));
                            ui.close_menu();
                        }
                        if ui.button("Voir les éléments supprimés").clicked() {
                            self.trash_folder = sp.local_path.display().to_string();
                            self.recover_tab = 0;
                            self.go(super::Page::Recover);
                            self.load_trash();
                            ui.close_menu();
                        }
                        ui.separator();
                        if ui.button("Arrêter de synchroniser…").clicked() {
                            self.confirm = Some(Pending::RemoveFolder { space_id: sp.space_id.clone(), name: sp.name.clone() });
                            ui.close_menu();
                        }
                    });
                    if kit::button(ui, "Ouvrir").clicked() {
                        let _ = oc_core::win_integration::open_path(&sp.local_path);
                    }
                });
            });
            if resp.double_clicked() {
                let _ = oc_core::win_integration::open_path(&sp.local_path);
            }
        }
        if let Some((id, paused)) = toggle {
            let res = self.update_config(|c| {
                if let Some(s) = c.spaces.iter_mut().find(|s| s.space_id == id) {
                    s.paused = paused;
                }
            });
            if let Err(e) = res {
                self.toast(Tone::Error, e.to_string());
            }
        }
    }

    fn open_add_folder(&mut self) {
        self.add_folder_open = true;
        self.new_space_folder.clear();
        self.new_space_vfs = true;
        if self.remote_spaces.is_empty() && !self.spaces_loading {
            self.fetch_remote_spaces();
        }
    }

    /// Choice of the space, the place on this PC and the mode (used by Folders and the
    /// first start). Returns true when the user confirms.
    pub(crate) fn space_picker(&mut self, ui: &mut egui::Ui) {
        if self.spaces_loading {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(kit::secondary("Chargement de vos espaces…"));
            });
            return;
        }
        let synced: Vec<String> = self.config.spaces.iter().map(|s| s.space_id.clone()).collect();
        let free: Vec<usize> = (0..self.remote_spaces.len()).filter(|i| !synced.contains(&self.remote_spaces[*i].id)).collect();
        if free.is_empty() {
            ui.label(kit::secondary("Tous vos espaces sont déjà synchronisés."));
            return;
        }
        if !free.contains(&self.new_space_idx) {
            self.new_space_idx = free[0];
        }
        let label = |s: &oc_protocol::graph::SpaceInfo| if s.drive_type.eq_ignore_ascii_case("personal") { format!("{} (vos fichiers)", s.name) } else { s.name.clone() };
        egui::Grid::new("space-picker").num_columns(2).spacing([24.0, 14.0]).show(ui, |ui| {
            ui.label("Espace OpenCloud");
            egui::ComboBox::from_id_salt("space").width(300.0).selected_text(label(&self.remote_spaces[self.new_space_idx])).show_ui(ui, |ui| {
                for &i in &free {
                    let l = label(&self.remote_spaces[i]);
                    ui.selectable_value(&mut self.new_space_idx, i, l);
                }
            });
            ui.end_row();
            ui.label("Emplacement sur ce PC");
            ui.horizontal(|ui| {
                let default = dirs::home_dir().unwrap_or_default().join("OpenCloud").join(&self.remote_spaces[self.new_space_idx].name);
                ui.add(egui::TextEdit::singleline(&mut self.new_space_folder).hint_text(default.display().to_string()).desired_width(300.0));
                if kit::button(ui, "Parcourir…").clicked() {
                    if let Some(f) = rfd::FileDialog::new().pick_folder() {
                        self.new_space_folder = f.display().to_string();
                    }
                }
            });
            ui.end_row();
        });
        ui.add_space(14.0);
        for (vfs, name, help) in [
            (true, "Fichiers à la demande (recommandé)", "Tous vos fichiers apparaissent dans l'Explorateur, mais ne sont téléchargés que lorsque vous les ouvrez."),
            (false, "Tous les fichiers sur ce PC", "Tout est téléchargé, et disponible sans connexion. Demande plus d'espace disque."),
        ] {
            let (radio, resp) = kit::row(ui, None, false, |ui| {
                let r = ui.radio(self.new_space_vfs == vfs, "").clicked();
                kit::two_lines(ui, RichText::new(name), kit::caption(help), 0.0);
                r
            });
            if radio || resp.clicked() {
                self.new_space_vfs = vfs;
            }
        }
    }

    /// Adds the chosen space; false if nothing could be added.
    pub(crate) fn add_chosen_space(&mut self) -> bool {
        let Some(sp) = self.remote_spaces.get(self.new_space_idx).cloned() else { return false };
        let cfg = new_space_config(&sp, &self.new_space_folder, self.new_space_vfs);
        if let Err(e) = std::fs::create_dir_all(&cfg.local_path) {
            self.toast(Tone::Error, format!("Impossible de créer {} : {e}", cfg.local_path.display()));
            return false;
        }
        let name = cfg.name.clone();
        // The service registers the cloud folder itself when it reloads.
        match self.update_config(|c| {
            c.spaces.retain(|s| s.space_id != cfg.space_id);
            c.spaces.push(cfg);
        }) {
            Ok(()) => {
                self.toast(Tone::Success, format!("« {name} » est maintenant synchronisé."));
                true
            }
            Err(e) => {
                self.toast(Tone::Error, e.to_string());
                false
            }
        }
    }

    pub(crate) fn draw_add_folder(&mut self, ctx: &egui::Context) {
        if !self.add_folder_open {
            return;
        }
        let mut close = false;
        let modal = egui::Modal::new(egui::Id::new("add-folder")).show(ctx, |ui| {
            ui.set_width(560.0);
            ui.label(kit::subtitle("Ajouter un dossier"));
            ui.label(kit::secondary("Choisissez un espace OpenCloud et où le placer sur ce PC."));
            ui.add_space(18.0);
            self.space_picker(ui);
            ui.add_space(20.0);
            ui.horizontal(|ui| {
                kit::trailing(ui, |ui| {
                    let ready = !self.spaces_loading && !self.remote_spaces.is_empty();
                    if ui.add_enabled_ui(ready, |ui| kit::primary_button(ui, "Ajouter")).inner.clicked() && self.add_chosen_space() {
                        close = true;
                    }
                    if kit::button(ui, "Annuler").clicked() {
                        close = true;
                    }
                });
            });
        });
        if close || modal.should_close() {
            self.add_folder_open = false;
        }
    }
}
