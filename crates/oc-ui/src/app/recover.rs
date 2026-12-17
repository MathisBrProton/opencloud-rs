//! Recover: items deleted from the server's trash bin, and earlier versions of a file.

use eframe::egui::{self, RichText};
use oc_core::ipc_types::{IpcRequest, IpcResponse};

use super::{file_name, location, OpenCloudApp, Pending, UiEvent};
use crate::kit::{self, ic};
use crate::theme::t;

/// Rows shown at most (the search narrows the rest).
const MAX_ROWS: usize = 300;

impl OpenCloudApp {
    pub(crate) fn ui_recover(&mut self, ui: &mut egui::Ui) {
        kit::title(ui, "Récupérer");
        ui.add_space(12.0);
        let before = self.recover_tab;
        kit::selector(ui, &mut self.recover_tab, &["Éléments supprimés", "Versions d'un fichier"]);
        if before != self.recover_tab {
            self.recover_error = None;
        }
        if before != self.recover_tab && self.recover_tab == 0 && !self.trash_loaded && !self.recover_busy {
            self.load_trash();
        }
        ui.add_space(14.0);
        if self.recover_tab == 0 {
            self.ui_trash(ui);
        } else {
            self.ui_versions(ui);
        }
    }

    fn ui_trash(&mut self, ui: &mut egui::Ui) {
        let th = t();
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut self.trash_filter).hint_text("Rechercher un nom ou un dossier").desired_width(320.0));
            if self.config.spaces.len() > 1 {
                let current = self.config.spaces.iter().find(|s| s.local_path.display().to_string() == self.trash_folder).map(|s| s.name.clone()).unwrap_or_default();
                let mut pick = None;
                egui::ComboBox::from_id_salt("trash-space").selected_text(current).show_ui(ui, |ui| {
                    for sp in &self.config.spaces {
                        let p = sp.local_path.display().to_string();
                        if ui.selectable_label(self.trash_folder == p, &sp.name).clicked() {
                            pick = Some(p);
                        }
                    }
                });
                if let Some(p) = pick {
                    self.trash_folder = p;
                    self.load_trash();
                }
            }
            kit::trailing(ui, |ui| {
                if kit::icon_button(ui, ic::REFRESH, "Actualiser").clicked() && !self.recover_busy {
                    self.load_trash();
                }
            });
        });
        ui.add_space(10.0);

        if self.recover_busy && !self.trash_loaded {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(kit::secondary("Chargement de la corbeille du serveur…"));
            });
            return;
        }
        if let Some(e) = self.recover_error.clone() {
            if kit::empty_state(ui, ic::WARNING, "Impossible d'afficher la corbeille", &e, Some("Réessayer")) {
                self.load_trash();
            }
            return;
        }
        if self.trash_loaded && self.trash.is_empty() {
            kit::empty_state(ui, ic::DELETE, "La corbeille du serveur est vide", "Ce que vous supprimez y reste un temps avant d'être effacé.", None);
            return;
        }
        let space = self.config.spaces.iter().find(|s| s.local_path.display().to_string() == self.trash_folder).map(|s| s.name.clone()).unwrap_or_default();
        let filter = self.trash_filter.trim().to_lowercase();
        let shown: Vec<_> = self.trash.iter().filter(|i| filter.is_empty() || i.original_location.to_lowercase().contains(&filter)).cloned().collect();
        if shown.is_empty() {
            ui.label(kit::secondary("Aucun élément supprimé ne correspond à cette recherche."));
            return;
        }
        let n = shown.len().min(MAX_ROWS);
        for (i, item) in shown.iter().take(MAX_ROWS).enumerate() {
            let mut checked = self.trash_selected.contains(&item.key);
            let name = file_name(&item.original_location);
            let (toggled, resp) = kit::row(ui, None, i + 1 < n, |ui| {
                let toggled = ui.checkbox(&mut checked, "").changed();
                kit::file_glyph(ui, &name, item.is_dir, 24.0);
                kit::two_lines(ui, RichText::new(&name), kit::caption(location(&space, &item.original_location)), 230.0);
                kit::trailing(ui, |ui| {
                    ui.add_sized([90.0, 20.0], egui::Label::new(kit::caption(if item.is_dir { String::new() } else { kit::size(item.size) })));
                    ui.add_sized([120.0, 20.0], egui::Label::new(kit::caption(format!("Supprimé {}", kit::ago(item.deleted_unix)))));
                });
                toggled
            });
            if resp.clicked() && !toggled {
                checked = !checked;
            }
            if checked {
                self.trash_selected.insert(item.key.clone());
            } else {
                self.trash_selected.remove(&item.key);
            }
        }
        if shown.len() > MAX_ROWS {
            ui.add_space(8.0);
            ui.label(kit::caption(format!("{} autres éléments : affinez la recherche pour les voir.", shown.len() - MAX_ROWS)));
        }

        ui.add_space(16.0);
        let selected: Vec<_> = self.trash.iter().filter(|i| self.trash_selected.contains(&i.key)).cloned().collect();
        ui.horizontal(|ui| {
            if !selected.is_empty() {
                let n = selected.len();
                ui.label(kit::secondary(if n > 1 { format!("{n} éléments sélectionnés") } else { "1 élément sélectionné".into() }));
                if kit::text_button(ui, RichText::new("Tout désélectionner").color(th.accent)).clicked() {
                    self.trash_selected.clear();
                }
            }
            kit::trailing(ui, |ui| {
                let go = ui.add_enabled_ui(!selected.is_empty() && !self.recover_busy, |ui| kit::primary_button(ui, "Restaurer")).inner.clicked();
                if go {
                    self.restore_from_trash(selected);
                }
            });
        });
    }

    /// Puts the items back where they were, one after the other.
    fn restore_from_trash(&mut self, items: Vec<oc_protocol::recovery::TrashItem>) {
        self.recover_busy = true;
        let keys: Vec<String> = items.iter().map(|i| i.key.clone()).collect();
        self.trash.retain(|i| !keys.contains(&i.key));
        self.trash_selected.clear();
        let port = self.config.ipc_port;
        let folder = self.trash_folder.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let mut done = 0usize;
            let mut errors = Vec::new();
            for it in &items {
                let req = IpcRequest::RestoreTrash { local_path: folder.clone(), key: it.key.clone(), original_location: it.original_location.clone() };
                match oc_core::ipc_types::send_request(port, &req).await {
                    Ok(IpcResponse::Path { .. }) | Ok(IpcResponse::Ok) => done += 1,
                    Ok(IpcResponse::Error { message }) => errors.push(format!("{} : {}", file_name(&it.original_location), super::humanize(&message))),
                    _ => errors.push(file_name(&it.original_location)),
                }
            }
            let res = if errors.is_empty() {
                Ok(if done > 1 { format!("{done} éléments restaurés à leur emplacement.") } else { "Élément restauré à son emplacement.".into() })
            } else {
                Err(format!("{} restauré(s), {} en échec. {}", done, errors.len(), errors.join(" ; ")))
            };
            let _ = tx.send(UiEvent::RecoverDone(res));
        });
    }

    fn ui_versions(&mut self, ui: &mut egui::Ui) {
        if self.versions_path.trim().is_empty() {
            if kit::empty_state(ui, ic::HISTORY, "Retrouvez une version précédente", "Le serveur garde les anciennes versions de vos fichiers. Choisissez un fichier pour les voir.", Some("Choisir un fichier")) {
                if let Some(f) = rfd::FileDialog::new().set_directory(self.default_folder()).pick_file() {
                    self.open_versions(f.display().to_string());
                }
            }
            return;
        }
        let path = self.versions_path.trim().to_string();
        let name = file_name(&path);
        let parent = std::path::Path::new(&path).parent().and_then(|p| p.file_name()).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 14.0;
            kit::file_glyph(ui, &name, false, 32.0);
            kit::two_lines(ui, kit::strong(&name), kit::caption(parent), 110.0);
            kit::trailing(ui, |ui| {
                if kit::button(ui, "Changer").clicked() {
                    if let Some(f) = rfd::FileDialog::new().set_directory(self.default_folder()).pick_file() {
                        self.open_versions(f.display().to_string());
                    }
                }
            });
        });
        ui.add_space(18.0);
        if self.recover_busy && !self.versions_loaded {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(kit::secondary("Recherche des versions…"));
            });
            return;
        }
        if let Some(e) = self.recover_error.clone() {
            kit::notice(ui, kit::Tone::Error, &e);
            ui.add_space(8.0);
            if kit::button(ui, "Réessayer").clicked() {
                self.load_versions();
            }
            return;
        }
        if self.versions_loaded && self.versions.is_empty() {
            ui.label(kit::secondary("Ce fichier n'a pas encore d'ancienne version."));
            return;
        }
        kit::section(ui, "Versions précédentes");
        let n = self.versions.len();
        let mut action: Option<(bool, String, String)> = None;
        for (i, v) in self.versions.iter().enumerate() {
            let when = kit::when(v.modified_unix);
            kit::row(ui, None, i + 1 < n, |ui| {
                ui.label(kit::glyph(ic::HISTORY, 20.0, t().text2));
                kit::two_lines(ui, RichText::new(capitalize(&when)), kit::caption(kit::size(v.size)), 200.0);
                kit::trailing(ui, |ui| {
                    if kit::button(ui, "Restaurer").clicked() {
                        action = Some((true, v.key.clone(), when.clone()));
                    }
                    if kit::button(ui, "Ouvrir").clicked() {
                        action = Some((false, v.key.clone(), when.clone()));
                    }
                });
            });
        }
        match action {
            Some((true, key, when)) => self.confirm = Some(Pending::RestoreVersion { path, key, when }),
            Some((false, key, _)) => {
                self.recover_busy = true;
                self.ask(IpcRequest::OpenVersion { local_path: path, key }, |r| {
                    UiEvent::RecoverDone(r.and_then(|r| match r {
                        IpcResponse::Path { path } => {
                            let _ = oc_core::win_integration::open_path(std::path::Path::new(&path));
                            Ok("Version ouverte en lecture (copie temporaire).".to_string())
                        }
                        _ => Err("Réponse inattendue d'OpenCloud RS.".into()),
                    }))
                });
            }
            None => {}
        }
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}
