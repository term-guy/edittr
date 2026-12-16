//! The Git Graph (or Subversion history) tab: the toolbar, the commits and the details below them.

use super::graph_menu::GraphMenu;
use super::graph_search::SearchAction;
use super::{App, commit_view, ic};
use crate::git::Status;
use crate::graph::{View, secondary_text_color};
use crate::session::Side;
use eframe::egui;

impl App {
    /// Ctrl+F in the graph: in the diff below if that was used last, else a search for commits.
    pub(super) fn graph_find(&mut self) {
        if self.graph_detail_active && self.graph_sel.is_some() {
            self.graph_detail.open_find();
        } else {
            self.graph_search.open();
        }
    }

    fn graph_toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            self.graph_filter_ui(ui);
            let find = ui.add(egui::Button::new(format!("{} Find commits", ic::MAGNIFYING_GLASS)).frame_when_inactive(false));
            if find.clicked() {
                self.graph_search.open();
            }
            let Some(graph) = &self.graph else { return };
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // The filter's result replaces the list when it is there.
                if self.graph_rx.is_some() {
                    ui.add(egui::Spinner::new().size(12.0));
                }
                let count = format!("{}{} commits", graph.commits.len(), if graph.more { "+" } else { "" });
                let label = egui::RichText::new(count).color(secondary_text_color(ui.visuals()));
                ui.add(egui::Label::new(label).truncate());
            });
        });
    }

    pub(super) fn graph_tab(&mut self, ui: &mut egui::Ui) {
        self.graph_toolbar(ui);
        let Some(graph) = self.graph.clone() else {
            ui.label(if self.graph_rx.is_some() {
                "Loading history…"
            } else {
                "No history to show."
            });
            return;
        };
        let loading = self.graph_rx.is_some();
        match self.graph_search.ui(ui, &graph, self.graph_sel, graph.more, loading) {
            SearchAction::None => {}
            SearchAction::Select(row) => {
                self.graph_sel = Some(row);
                self.graph_compare = None;
                self.graph_reveal = true;
            }
            SearchAction::LoadMore => {
                // Asked for: try again even if the last attempt failed.
                self.graph_more_blocked = false;
                self.load_more_history();
            }
        }
        // The selection can outlive a shorter, reloaded history: never index blindly.
        let selected = self.graph_sel.and_then(|row| graph.commits.get(row));
        // Rows move when the history is reloaded.
        if let Some((row, hash)) = &mut self.graph_compare
            && graph.commits.get(*row).is_none_or(|commit| commit.hash != *hash)
        {
            match graph.commits.iter().position(|commit| commit.hash == *hash) {
                Some(found) => *row = found,
                None => self.graph_compare = None,
            }
        }
        let compared = self.graph_compare.as_ref().map(|&(row, _)| row);
        let compared = compared.filter(|&row| selected.is_some() && Some(row) != self.graph_sel);

        let mut definition = None;
        let detail = egui::Panel::bottom("commit_detail")
            .resizable(true)
            .default_size(260.0)
            .show(ui, |ui| {
                // egui persists a panel's size from its content: a short "Loading…" or
                // "Select a commit" would shrink it for good (slow svn loads hit this).
                ui.set_min_height(ui.available_height());
                let (Some(commit), Some(repo), Some(vcs)) = (selected, &self.repo, self.vcs) else {
                    let hint = "Select a commit to see its details. Ctrl/Cmd+click a second one to compare them.";
                    ui.colored_label(secondary_text_color(ui.visuals()), hint);
                    return;
                };
                let cx = commit_view::ViewCx {
                    settings: &self.settings,
                    highlights: &self.highlights,
                };
                definition = match compared.map(|row| (row, &graph.commits[row])) {
                    // Newest first, so the one further down is the old side.
                    Some((row, other)) if Some(row) > self.graph_sel => self.graph_detail.show_compare(ui, other, commit, repo, vcs, &cx),
                    Some((_, other)) => self.graph_detail.show_compare(ui, commit, other, repo, vcs, &cx),
                    None => self.graph_detail.show(ui, commit, repo, vcs, &cx),
                };
            })
            .response;
        // Where the mouse was last pressed decides what Ctrl+F finds in.
        if let Some(pos) = ui.input(|i| i.pointer.any_pressed().then(|| i.pointer.interact_pos()).flatten())
            && ui.clip_rect().contains(pos)
        {
            self.graph_detail_active = detail.rect.contains(pos);
        }

        let mut action = None;
        let menu = self.vcs.map(|vcs| GraphMenu {
            vcs,
            status: &self.status,
            branches: &self.branches,
            busy: self.bg_task.is_some(),
            selected,
        });
        let uncommitted = uncommitted_text(&self.status);
        let view = View {
            selected: self.graph_sel,
            compared,
            uncommitted: uncommitted.as_deref(),
            found: self.graph_search.matches(&graph),
            reveal: std::mem::take(&mut self.graph_reveal),
            keyboard: !self.graph_detail_active && !egui::Popup::is_any_open(ui.ctx()) && ui.memory(|m| m.top_modal_layer().is_none()),
        };
        let out = egui::CentralPanel::default()
            .show(ui, |ui| {
                graph.ui(ui, &view, |ui, commit, reference| {
                    if let Some(menu) = &menu
                        && let Some(chosen) = menu.show(ui, commit, reference)
                    {
                        action = Some(chosen);
                    }
                })
            })
            .inner;

        if let Some(row) = out.selected {
            self.graph_sel = Some(row);
            self.graph_compare = None;
            ui.ctx().request_repaint();
        }
        if let Some(row) = out.compare {
            // The same commit again ends the comparison.
            self.graph_compare = (compared != Some(row)).then(|| (row, graph.commits[row].hash.clone()));
            ui.ctx().request_repaint();
        }
        if out.near_end {
            self.load_more_history();
        }
        if out.open_changes {
            self.side = Side::Changes;
            self.side_open = true;
        }
        if let Some((path, text, idx)) = definition {
            self.go_to_definition_in(&path, &text, idx, ui.ctx());
        }
        if let Some(action) = action {
            self.handle_graph_action(action);
        }
    }
}

/// "3 uncommitted changes on main", or None without any.
fn uncommitted_text(status: &Status) -> Option<String> {
    let count = status.staged.len() + status.unstaged.len();
    let changes = match count {
        0 => return None,
        1 => "1 uncommitted change".to_owned(),
        _ => format!("{count} uncommitted changes"),
    };
    Some(if status.branch.is_empty() {
        changes
    } else {
        format!("{changes} on {}", status.branch)
    })
}
