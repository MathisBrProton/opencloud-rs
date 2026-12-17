//! Home: where things stand in one sentence, what needs a decision, then what happened.

use eframe::egui::{self, RichText};
use oc_core::activity::ActivityKind;
use oc_core::conflict::ConflictChoice;
use oc_core::engine::EngineState;
use oc_core::ipc_types::{DaemonStatusReport, IpcRequest, IpcResponse};

use super::{file_name, humanize, location, OpenCloudApp, Page, UiEvent};
use crate::kit::{self, ic};
use crate::theme::t;

/// Items waiting for the user (badge of Home).
pub(crate) fn attention_count(r: &DaemonStatusReport) -> usize {
    r.snapshot.conflict_count + usize::from(r.snapshot.failed_items > 0) + usize::from(session_expired(r))
}

pub(crate) fn session_expired(r: &DaemonStatusReport) -> bool {
    r.snapshot.last_error.as_deref().is_some_and(|e| {
        let l = e.to_lowercase();
        l.contains("401") || l.contains("unauthorized") || l.contains("invalid_grant")
    })
}

impl OpenCloudApp {
    pub(crate) fn ui_home(&mut self, ui: &mut egui::Ui, online: bool, report: Option<&DaemonStatusReport>) {
        let th = t();
        // Where things stand, and the two actions everyone needs.
        let (icon, color, heading, detail) = match report.filter(|_| online) {
            None => (ic::ERROR, th.text3, "OpenCloud RS est arrêté".to_string(), "Vos fichiers ne sont pas synchronisés tant qu'il ne tourne pas.".to_string()),
            Some(r) => {
                let summary = if r.files > 0 {
                    format!("{} fichier{}, {} synchronisés", kit::count(r.files), if r.files > 1 { "s" } else { "" }, kit::size(r.bytes))
                } else {
                    "Vos fichiers sont synchronisés avec le serveur.".to_string()
                };
                let waiting = attention_count(r);
                if r.paused {
                    (ic::PAUSE, th.text2, "Synchronisation suspendue".into(), "Vos modifications seront envoyées à la reprise.".into())
                } else if r.snapshot.state == EngineState::Syncing || r.snapshot.active_transfers > 0 {
                    let n = r.snapshot.active_transfers;
                    let d = if n > 0 { format!("{n} transfert{} en cours", if n > 1 { "s" } else { "" }) } else { summary };
                    (ic::SYNC, th.accent, "Synchronisation en cours…".into(), d)
                } else if waiting > 0 {
                    let h = if waiting > 1 { format!("{waiting} éléments demandent votre attention") } else { "Un élément demande votre attention".into() };
                    (ic::WARNING, th.caution, h, summary)
                } else if r.snapshot.state == EngineState::Error {
                    (ic::WARNING, th.caution, "La synchronisation rencontre un problème".into(), r.snapshot.last_error.as_deref().map(humanize).unwrap_or(summary))
                } else {
                    (ic::DONE, th.success, "Tout est à jour".into(), summary)
                }
            }
        };
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 16.0;
            ui.label(kit::glyph(icon, 32.0, color));
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(kit::subtitle(heading));
                ui.label(kit::secondary(detail));
            });
            kit::trailing(ui, |ui| {
                if !online {
                    if kit::primary_button(ui, "Démarrer").clicked() {
                        if let Ok(cur) = std::env::current_exe() {
                            let _ = std::process::Command::new(cur.with_file_name("opencloud-rs-app.exe")).env("OC_NO_AUTO_UI", "1").spawn();
                        }
                    }
                    return;
                }
                let Some(r) = report else { return };
                if let Some(url) = &r.server_url {
                    if kit::icon_button(ui, ic::OPEN, "Ouvrir OpenCloud dans le navigateur").clicked() {
                        let _ = oc_core::win_integration::open_url(url);
                    }
                }
                let (pi, pt) = if r.paused { (ic::PLAY, "Reprendre la synchronisation") } else { (ic::PAUSE, "Suspendre la synchronisation") };
                if kit::icon_button(ui, pi, pt).clicked() {
                    self.send(IpcRequest::SetPaused { paused: !r.paused });
                }
                if let Some(sp) = self.config.spaces.first() {
                    if kit::primary_button(ui, "Ouvrir le dossier").clicked() {
                        let _ = oc_core::win_integration::open_path(&sp.local_path);
                    }
                }
            });
        });
        ui.add_space(28.0);
        let Some(r) = report.filter(|_| online) else { return };

        // What needs a decision.
        if attention_count(r) > 0 {
            kit::section(ui, "À résoudre");
            let tint = Some(th.caution_bg);
            if session_expired(r) {
                kit::row(ui, tint, false, |ui| {
                    ui.label(kit::glyph(ic::WARNING, 22.0, th.caution));
                    kit::two_lines(ui, RichText::new("Votre session a expiré"), kit::caption("La synchronisation reprendra une fois reconnecté."), 140.0);
                    kit::trailing(ui, |ui| {
                        if kit::button(ui, "Se reconnecter").clicked() {
                            if let Some(a) = &self.config.account {
                                let url = a.server_url.clone();
                                self.start_login(url);
                            }
                        }
                    });
                });
            }
            for c in &r.conflicts {
                let space = self.space_name(&c.space_id);
                let mut open = false;
                kit::row(ui, tint, false, |ui| {
                    kit::file_glyph(ui, &c.rel_path, false, 24.0);
                    kit::two_lines(
                        ui,
                        RichText::new(file_name(&c.rel_path)),
                        kit::caption(format!("Modifié sur ce PC et sur le serveur · {} · {}", location(&space, &c.rel_path), kit::ago(c.created_at))),
                        170.0,
                    );
                    kit::trailing(ui, |ui| open = kit::button(ui, "Choisir la version").clicked());
                });
                if open {
                    self.conflict_choice = ConflictChoice::KeepBoth;
                    self.page = Page::Conflict(c.id);
                }
            }
            if r.snapshot.failed_items > 0 {
                let n = r.snapshot.failed_items;
                let why = r.snapshot.last_error.as_deref().map(humanize).unwrap_or_else(|| "Un nouvel essai est prévu automatiquement.".into());
                kit::row(ui, tint, false, |ui| {
                    ui.label(kit::glyph(ic::WARNING, 22.0, th.caution));
                    let head = if n > 1 { format!("{n} éléments ne se synchronisent pas") } else { "Un élément ne se synchronise pas".into() };
                    kit::two_lines(ui, RichText::new(head), kit::caption(why), 110.0);
                    kit::trailing(ui, |ui| {
                        if kit::button(ui, "Réessayer").clicked() {
                            self.send(IpcRequest::SyncNow);
                        }
                    });
                });
            }
            ui.add_space(24.0);
        }

        // What happened, newest first, by day.
        kit::section(ui, "Activité récente");
        let entries: Vec<_> = r.recent_activity.iter().filter(|e| e.kind != ActivityKind::Info || !e.rel_path.is_empty()).collect();
        if entries.is_empty() {
            ui.add_space(6.0);
            ui.label(kit::secondary("Les fichiers ajoutés ou modifiés, ici ou sur le serveur, apparaîtront ici."));
            return;
        }
        let today = chrono::Local::now().date_naive();
        let mut last_day = String::new();
        let n = entries.len();
        for (i, e) in entries.into_iter().enumerate() {
            let day = kit::day_label(e.timestamp_unix, today);
            if day != last_day {
                kit::day_header(ui, &day);
                last_day = day;
            }
            let (verb, color) = match e.kind {
                ActivityKind::Upload => ("Envoyé", None),
                ActivityKind::Download => ("Reçu", None),
                ActivityKind::Delete => ("Supprimé", None),
                ActivityKind::Conflict => ("Conflit", Some(th.caution)),
                ActivityKind::Error => ("Échec", Some(th.critical)),
                ActivityKind::Info => ("", None),
            };
            let name = if e.rel_path.is_empty() { e.detail.clone() } else { file_name(&e.rel_path) };
            let is_dir = e.bytes == 0 && !name.contains('.') && e.kind != ActivityKind::Error;
            let mut detail = vec![];
            if !verb.is_empty() {
                detail.push(verb.to_string());
            }
            if !e.rel_path.is_empty() {
                detail.push(location(&e.space_name, &e.rel_path));
            }
            if e.bytes > 0 {
                detail.push(kit::size(e.bytes));
            }
            let second = match color {
                Some(c) => RichText::new(detail.join(" · ")).size(crate::theme::CAPTION).color(c),
                None => kit::caption(detail.join(" · ")),
            };
            let local = self.local_path_of(&e.space_name, &e.rel_path).filter(|_| !e.rel_path.is_empty());
            let (_, resp) = kit::row(ui, None, i + 1 < n, |ui| {
                kit::file_glyph(ui, &name, is_dir, 24.0);
                kit::two_lines(ui, RichText::new(&name), second, 60.0);
                kit::trailing(ui, |ui| ui.label(kit::caption(kit::clock(e.timestamp_unix))));
            });
            if let Some(path) = local {
                if resp.double_clicked() {
                    let _ = oc_core::win_integration::open_path(&path);
                }
                let shown = path.display().to_string();
                resp.context_menu(|ui| {
                    if ui.button("Ouvrir").clicked() {
                        let _ = oc_core::win_integration::open_path(&path);
                        ui.close_menu();
                    }
                    if ui.button("Afficher dans le dossier").clicked() {
                        let _ = oc_core::win_integration::reveal_in_explorer(&path);
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.button("Partager…").clicked() {
                        self.open_share(shown.clone());
                        ui.close_menu();
                    }
                    if !is_dir && ui.button("Versions précédentes").clicked() {
                        self.open_versions(shown.clone());
                        ui.close_menu();
                    }
                });
            }
        }
    }

    /// Choosing which version of a conflicting file to keep.
    pub(crate) fn ui_conflict(&mut self, ui: &mut egui::Ui, id: i64, report: Option<&DaemonStatusReport>) {
        let th = t();
        if let Some(r) = report {
            let ids: Vec<i64> = r.conflicts.iter().map(|c| c.id).collect();
            if ids != self.conflict_ids {
                self.conflict_views = r
                    .conflicts
                    .iter()
                    .filter_map(|c| {
                        let root = r.spaces.iter().find(|s| s.space_id == c.space_id)?.local_path.clone();
                        Some(crate::conflicts::build_view(c, &root))
                    })
                    .collect();
                self.conflict_ids = ids;
            }
        }
        if kit::text_button(ui, RichText::new(format!("{}  Accueil", ic::BACK)).color(th.text2)).clicked() {
            self.page = Page::Home;
            return;
        }
        let Some(v) = self.conflict_views.iter().find(|v| v.record.id == id).cloned() else {
            ui.add_space(12.0);
            ui.label(kit::secondary("Ce conflit est déjà réglé."));
            return;
        };
        ui.add_space(10.0);
        let name = file_name(&v.record.rel_path);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 14.0;
            kit::file_glyph(ui, &name, false, 32.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(kit::subtitle(&name));
                ui.label(kit::secondary("A changé sur ce PC et sur le serveur depuis la dernière synchronisation."));
            });
        });
        ui.add_space(22.0);

        ui.columns(2, |cols| {
            for (col, label, ver) in [(0, "Sur ce PC", &v.local), (1, "Sur le serveur", &v.server)] {
                let ui = &mut cols[col];
                ui.label(kit::caption(label));
                let mut line = ver.modified.map(|d| kit::when(d.timestamp())).unwrap_or_else(|| "Introuvable".into());
                if let Some(s) = ver.size {
                    line = format!("{} · {}", capitalize(&line), kit::size(s));
                }
                ui.label(line);
                if ver.online_only {
                    ui.label(kit::caption("Pas encore téléchargée sur ce PC"));
                }
                ui.horizontal(|ui| {
                    if kit::button(ui, "Ouvrir").clicked() {
                        let _ = oc_core::win_integration::open_path(&ver.path);
                    }
                    if kit::button(ui, "Afficher").clicked() {
                        let _ = oc_core::win_integration::reveal_in_explorer(&ver.path);
                    }
                });
            }
        });
        ui.add_space(16.0);
        if v.identical {
            kit::notice(ui, kit::Tone::Info, "Les deux versions ont le même contenu : garder celle du serveur suffit.");
            ui.add_space(8.0);
        } else if let Some((only_local, only_server)) = &v.diff {
            egui::CollapsingHeader::new("Voir les différences").id_salt(("diff", id)).show(ui, |ui| {
                for l in only_local {
                    ui.label(RichText::new(format!("+ {l}")).color(th.success).monospace());
                }
                for l in only_server {
                    ui.label(RichText::new(format!("− {l}")).color(th.critical).monospace());
                }
            });
            ui.add_space(8.0);
        }

        kit::section(ui, "Que voulez-vous garder ?");
        let stem = std::path::Path::new(&name).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let ext = std::path::Path::new(&name).extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
        let options = [
            (ConflictChoice::KeepBoth, "Les deux", format!("Votre version est enregistrée à côté, sous le nom « {stem} (version locale){ext} ». Rien n'est perdu.")),
            (ConflictChoice::KeepLocal, "Ma version", "Elle remplace celle du serveur, qui reste disponible dans ses versions précédentes.".to_string()),
            (ConflictChoice::KeepServer, "La version du serveur", "La vôtre est placée dans la Corbeille de Windows.".to_string()),
        ];
        for (i, (choice, label, help)) in options.iter().enumerate() {
            let selected = self.conflict_choice == *choice;
            let (radio, resp) = kit::row(ui, None, i < 2, |ui| {
                let radio = ui.radio(selected, "").clicked();
                kit::two_lines(ui, RichText::new(*label), kit::caption(help.clone()), 0.0);
                radio
            });
            if resp.clicked() || radio {
                self.conflict_choice = *choice;
            }
        }
        ui.add_space(20.0);
        ui.horizontal(|ui| {
            kit::trailing(ui, |ui| {
                let action = match self.conflict_choice {
                    ConflictChoice::KeepBoth => "Garder les deux",
                    ConflictChoice::KeepLocal => "Garder ma version",
                    ConflictChoice::KeepServer => "Garder celle du serveur",
                };
                let go = ui.add_enabled_ui(!self.conflict_busy, |ui| kit::primary_button(ui, action)).inner.clicked();
                if kit::button(ui, "Plus tard").clicked() {
                    self.page = Page::Home;
                }
                if go {
                    self.conflict_busy = true;
                    let choice = self.conflict_choice;
                    self.ask(IpcRequest::ResolveConflict { id, choice: Some(choice) }, move |r| {
                        UiEvent::ConflictDone(r.and_then(|r| match r {
                            IpcResponse::Ok => Ok(match choice {
                                ConflictChoice::KeepLocal => "Votre version est gardée et va être envoyée.",
                                ConflictChoice::KeepServer => "La version du serveur est gardée. La vôtre est dans la Corbeille.",
                                ConflictChoice::KeepBoth => "Les deux versions sont gardées.",
                            }
                            .to_string()),
                            _ => Err("Réponse inattendue d'OpenCloud RS.".into()),
                        }))
                    });
                }
            });
        });
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}
