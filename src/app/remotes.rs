//! Source control > Remotes: see, add, edit and remove the Git remotes of the active repository.

use super::{App, VcsOperation, background, receive};
use crate::git::remotes::{self, Remote};
use crate::icons as ic;
use crate::vcs::Vcs;
use eframe::egui;
use std::path::PathBuf;
use std::sync::mpsc::Receiver;

#[derive(Default)]
pub(super) struct State {
    dialog: Option<Dialog>,
}

struct Dialog {
    repo: PathBuf,
    load: Option<Receiver<Result<Vec<Remote>, String>>>,
    rows: Vec<Row>,
    new_name: String,
    new_url: String,
    /// The last result (or problem), shown in the dialog.
    status: Option<String>,
    /// The remote whose Remove button was clicked once.
    confirm_remove: Option<String>,
}

struct Row {
    saved: Remote,
    name: String,
    url: String,
    push_url: String,
}

impl Row {
    fn new(saved: Remote) -> Self {
        Self {
            name: saved.name.clone(),
            url: saved.url.clone(),
            push_url: saved.push_url.clone().unwrap_or_default(),
            saved,
        }
    }

    fn edited(&self) -> Remote {
        let push = self.push_url.trim();
        Remote {
            name: self.name.trim().to_string(),
            url: self.url.trim().to_string(),
            push_url: (!push.is_empty() && push != self.url.trim()).then(|| push.to_string()),
        }
    }

    fn dirty(&self) -> bool {
        self.edited() != self.saved
    }
}

enum Action {
    Save(Remote, Remote),
    Remove(String),
    Add(String, String),
}

impl App {
    pub(super) fn remotes_dialog_open(&self) -> bool {
        self.remotes.dialog.is_some()
    }

    pub(super) fn open_remotes(&mut self) {
        let Some((repo, Vcs::Git)) = self.repository() else { return };
        let mut dialog = Dialog {
            repo,
            load: None,
            rows: Vec::new(),
            new_name: String::new(),
            new_url: String::new(),
            status: None,
            confirm_remove: None,
        };
        self.load_remotes(&mut dialog);
        self.remotes.dialog = Some(dialog);
    }

    fn load_remotes(&self, dialog: &mut Dialog) {
        let repo = dialog.repo.clone();
        dialog.load = Some(background(&self.ctx, move || remotes::list(&repo)));
    }

    /// A remote operation finished (`self.message` says how): show it and read the remotes again.
    pub(super) fn remotes_changed(&mut self) {
        let Some(mut dialog) = self.remotes.dialog.take() else { return };
        dialog.status = Some(self.message.clone());
        self.load_remotes(&mut dialog);
        self.remotes.dialog = Some(dialog);
    }

    /// The repository changed: its remotes dialog no longer applies.
    pub(super) fn close_remotes(&mut self) {
        self.remotes = State::default();
    }

    pub(super) fn remotes_dialog(&mut self, ctx: &egui::Context) {
        let busy = self.bg_task.is_some();
        let Some(dialog) = &mut self.remotes.dialog else { return };
        if let Some(loaded) = receive(&mut dialog.load) {
            match loaded {
                Ok(list) => {
                    // The remote being added is there: the fields are free for another one.
                    if list
                        .iter()
                        .any(|r| r.name == dialog.new_name.trim() && r.url == dialog.new_url.trim())
                    {
                        dialog.new_name.clear();
                        dialog.new_url.clear();
                    }
                    // Rows being edited keep their edits; the others show what git has now.
                    let mut old = std::mem::take(&mut dialog.rows);
                    dialog.rows = list
                        .into_iter()
                        .map(|remote| match old.iter().position(|row| row.saved == remote && row.dirty()) {
                            Some(i) => old.swap_remove(i),
                            None => Row::new(remote),
                        })
                        .collect();
                }
                Err(e) => dialog.status = Some(format!("Couldn't read the remotes: {e}")),
            }
        }
        let mut action = None;
        let mut close = false;
        let modal = egui::Modal::new(egui::Id::unique("git_remotes")).show(ctx, |ui| {
            ui.set_width(520.0);
            ui.heading(format!("{} Git Remotes", ic::CLOUD));
            ui.weak(dialog.repo.display().to_string());
            ui.add_space(6.0);
            let field = |ui: &mut egui::Ui, text: &mut String, hint: &str| {
                ui.add(egui::TextEdit::singleline(text).hint_text(hint).desired_width(f32::INFINITY))
            };
            if dialog.load.is_some() && dialog.rows.is_empty() {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.weak("Reading remotes…");
                });
            } else if dialog.rows.is_empty() {
                ui.weak("This repository has no remotes. Add one below.");
            }
            egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                for row in &mut dialog.rows {
                    ui.push_id(row.saved.name.clone(), |ui| {
                        egui::Frame::group(ui.style()).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            egui::Grid::new("fields").num_columns(2).spacing([8.0, 4.0]).show(ui, |ui| {
                                ui.label("Name");
                                field(ui, &mut row.name, "origin");
                                ui.end_row();
                                ui.label("URL");
                                field(ui, &mut row.url, "https://… or git@…");
                                ui.end_row();
                                ui.label("Push URL");
                                field(ui, &mut row.push_url, "Same as URL");
                                ui.end_row();
                            });
                            ui.horizontal(|ui| {
                                let dirty = row.dirty();
                                if ui
                                    .add_enabled(dirty && !busy, egui::Button::new(format!("{} Save", ic::CHECK)))
                                    .clicked()
                                {
                                    action = Some(Action::Save(row.saved.clone(), row.edited()));
                                }
                                if dirty && ui.button("Revert").clicked() {
                                    *row = Row::new(row.saved.clone());
                                }
                                if ui.button(format!("{} Copy URL", ic::FILES)).clicked() {
                                    ui.ctx().copy_text(row.saved.url.clone());
                                }
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if dialog.confirm_remove.as_ref() == Some(&row.saved.name) {
                                        if ui.button("Cancel").clicked() {
                                            dialog.confirm_remove = None;
                                        }
                                        let remove = egui::Button::new(egui::RichText::new("Remove").color(ui.visuals().error_fg_color));
                                        if ui.add_enabled(!busy, remove).clicked() {
                                            action = Some(Action::Remove(row.saved.name.clone()));
                                        }
                                        ui.weak("Also deletes its remote-tracking branches.");
                                    } else if ui.add_enabled(!busy, egui::Button::new(format!("{} Remove", ic::TRASH))).clicked() {
                                        dialog.confirm_remove = Some(row.saved.name.clone());
                                    }
                                });
                            });
                        });
                    });
                }
            });
            ui.add_space(6.0);
            ui.strong("Add remote");
            egui::Grid::new("new_remote").num_columns(2).spacing([8.0, 4.0]).show(ui, |ui| {
                ui.label("Name");
                let hint = if dialog.rows.is_empty() { "origin" } else { "upstream" };
                field(ui, &mut dialog.new_name, hint);
                ui.end_row();
                ui.label("URL");
                let url = field(ui, &mut dialog.new_url, "https://… or git@…");
                ui.end_row();
                let enter = url.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let (name, url) = (dialog.new_name.trim(), dialog.new_url.trim());
                let ready = !busy && !name.is_empty() && !url.is_empty();
                ui.label("");
                let add = ui.add_enabled(ready, egui::Button::new(format!("{} Add", ic::PLUS))).clicked();
                ui.end_row();
                if ready && (add || enter) {
                    match remotes::validate(name, url) {
                        Ok(()) => action = Some(Action::Add(name.to_string(), url.to_string())),
                        Err(e) => dialog.status = Some(e),
                    }
                }
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if busy {
                    ui.spinner();
                }
                if let Some(status) = &dialog.status {
                    ui.label(status);
                }
            });
            ui.separator();
            ui.horizontal(|ui| {
                close = ui.button("Close").clicked();
            });
        });
        // Esc or a click outside closes, unless that would lose edits.
        let edited = dialog.rows.iter().any(Row::dirty) || !dialog.new_name.is_empty() || !dialog.new_url.is_empty();
        if close || (modal.should_close() && !edited) {
            self.remotes.dialog = None;
            return;
        }
        let Some(action) = action else { return };
        dialog.confirm_remove = None;
        dialog.status = None;
        let repo = dialog.repo.clone();
        match action {
            Action::Save(old, new) => self.spawn_vcs_in((repo, Vcs::Git), VcsOperation::Remote("Update remote"), move |_, repo| {
                remotes::update(repo, &old, &new)
            }),
            Action::Remove(name) => self.spawn_vcs_in((repo, Vcs::Git), VcsOperation::Remote("Remove remote"), move |_, repo| {
                remotes::remove(repo, &name)
            }),
            Action::Add(name, url) => self.spawn_vcs_in((repo, Vcs::Git), VcsOperation::Remote("Add remote"), move |_, repo| {
                remotes::add(repo, &name, &url)
            }),
        }
    }
}
