use super::{App, Graph, Vcs, egui, git, ic};
use git::HistoryFilter;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::mpsc::{Receiver, TryRecvError, channel};

pub(super) enum HistoryUpdate {
    Cached(Graph),
    Finished(Result<(Graph, HistoryFilter), String>),
}

/// A branch, here and on origin.
struct Branch {
    references: Vec<Vec<u8>>,
    name: String,
    remote: bool,
}

#[derive(Default)]
pub(super) struct State {
    pub(super) selected: HistoryFilter,
    branches: Option<Result<Vec<Branch>, String>>,
    branches_rx: Option<Receiver<Result<Vec<Branch>, String>>>,
    query: String,
    matches: Vec<usize>,
}

fn branch_name(reference: &[u8]) -> String {
    String::from_utf8_lossy(
        reference
            .strip_prefix(b"refs/heads/")
            .or_else(|| reference.strip_prefix(b"refs/remotes/origin/"))
            .or_else(|| reference.strip_prefix(b"refs/remotes/"))
            .unwrap_or(reference),
    )
    .into_owned()
}

fn branches(references: Vec<Vec<u8>>) -> Vec<Branch> {
    let mut branches: Vec<Branch> = Vec::new();
    // Local branches come first, so one on origin finds its own.
    let mut rows = HashMap::new();
    for reference in references {
        let remote = reference.starts_with(b"refs/remotes/");
        if remote
            && let Some(local) = git::same_branch(&reference)
            && let Some(&row) = rows.get(&local)
        {
            let branch: &mut Branch = &mut branches[row];
            branch.references.push(reference);
            branch.remote = true;
            continue;
        }
        rows.insert(reference.clone(), branches.len());
        branches.push(Branch {
            name: branch_name(&reference),
            references: vec![reference],
            remote,
        });
    }
    branches.sort_by(|a, b| a.name.cmp(&b.name));
    branches
}

impl State {
    fn show(&mut self, ui: &mut egui::Ui, repo: &Path, current: &str) -> Option<HistoryFilter> {
        let label = match &self.selected {
            HistoryFilter::All => "All branches".into(),
            HistoryFilter::Current if current.is_empty() || current == "HEAD" => "Current branch: HEAD".into(),
            HistoryFilter::Current => format!("Current branch: {current}"),
            HistoryFilter::Picked(refs) => {
                let names: BTreeSet<_> = refs.iter().map(|reference| branch_name(reference)).collect();
                match names.first() {
                    Some(name) if names.len() == 1 => name.clone(),
                    _ => format!("{} branches", names.len()),
                }
            }
        };
        let button = ui
            .scope(|ui| {
                ui.set_max_width(ui.available_width().min(220.0));
                ui.add(egui::Button::new(format!("{} {label}", ic::GIT_BRANCH)).truncate())
                    .on_hover_text(label)
            })
            .inner;
        egui::Popup::menu(&button)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                if button.clicked() {
                    self.branches = None;
                    self.branches_rx = None;
                    self.query.clear();
                }
                if self.branches.is_none() && self.branches_rx.is_none() {
                    let (tx, rx) = channel();
                    let repo = repo.to_path_buf();
                    let ctx = ui.ctx().clone();
                    std::thread::spawn(move || {
                        let result = git::branch_refs(&repo).map(branches);
                        let _ = tx.send(result);
                        ctx.request_repaint();
                    });
                    self.branches_rx = Some(rx);
                }
                self.contents(ui)
            })
            .and_then(|popup| popup.inner)
            .filter(|filter| *filter != self.selected)
    }

    fn contents(&mut self, ui: &mut egui::Ui) -> Option<HistoryFilter> {
        let mut changed = false;
        if let Some(rx) = &self.branches_rx {
            let result = match rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Err("Could not load branches".into())),
            };
            if let Some(result) = result {
                self.branches = Some(result);
                self.branches_rx = None;
                changed = true;
            }
        }

        ui.set_width(270.0);
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
        for (label, filter) in [("All branches", HistoryFilter::All), ("Current branch", HistoryFilter::Current)] {
            if ui.selectable_label(self.selected == filter, label).clicked() {
                ui.close();
                return Some(filter);
            }
        }
        changed |= ui
            .add(egui::TextEdit::singleline(&mut self.query).hint_text("Filter branches"))
            .changed();
        let branches = match &self.branches {
            Some(Ok(branches)) => branches,
            Some(Err(error)) => {
                ui.label(error).on_hover_text(error);
                return None;
            }
            None => {
                ui.label("Loading branches…");
                return None;
            }
        };
        if changed {
            let query = self.query.to_lowercase();
            self.matches.clear();
            self.matches.extend(
                branches
                    .iter()
                    .enumerate()
                    .filter_map(|(i, branch)| (query.is_empty() || branch.name.to_lowercase().contains(&query)).then_some(i)),
            );
        }
        if self.matches.is_empty() {
            ui.label(if branches.is_empty() {
                "No branches"
            } else {
                "No matching branches"
            });
            return None;
        }

        let mut selection = None;
        let row_height = ui.spacing().interact_size.y.max(ui.text_style_height(&egui::TextStyle::Button));
        egui::ScrollArea::vertical().max_height(240.0).auto_shrink([false, true]).show_rows(
            ui,
            row_height,
            self.matches.len(),
            |ui, rows| {
                for row in rows {
                    let branch = &branches[self.matches[row]];
                    let mut checked =
                        matches!(&self.selected, HistoryFilter::Picked(refs) if branch.references.iter().any(|r| refs.contains(r)));
                    if ui
                        .push_id(&branch.references[0], |ui| {
                            let size = egui::vec2(ui.available_width(), row_height);
                            ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                ui.set_min_size(size);
                                let cloud = if branch.remote { ic::CLOUD } else { "" };
                                ui.checkbox(&mut checked, format!("{} {cloud}", branch.name))
                            })
                            .inner
                        })
                        .inner
                        .on_hover_text(String::from_utf8_lossy(&branch.references.join(&b'\n')))
                        .changed()
                    {
                        selection = Some((&branch.references, checked));
                    }
                }
            },
        );
        let (references, checked) = selection?;
        let mut refs = match &self.selected {
            HistoryFilter::Picked(refs) => refs.clone(),
            _ => Default::default(),
        };
        for reference in references {
            if checked {
                refs.insert(reference.clone());
            } else {
                refs.remove(reference);
            }
        }
        Some(if refs.is_empty() {
            HistoryFilter::All
        } else {
            HistoryFilter::Picked(refs)
        })
    }
}

impl App {
    pub(super) fn graph_filter_ui(&mut self, ui: &mut egui::Ui) {
        let (Some(Vcs::Git), Some(repo)) = (self.vcs, self.repo.as_deref()) else {
            return;
        };
        if let Some(filter) = self.graph_filter.show(ui, repo, &self.status.branch) {
            self.graph_filter.selected = filter;
            self.graph_limit = Self::INITIAL_GRAPH_LIMIT;
            self.graph_previous_limit = None;
            self.load_graph(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, FullOutput, Modifiers, PointerButton, Pos2};
    use std::path::PathBuf;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    struct TestRepo(PathBuf);

    impl Drop for TestRepo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn click(pos: Pos2) -> Vec<Event> {
        let mut events = vec![Event::PointerMoved(pos)];
        for pressed in [true, false] {
            events.push(Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            });
        }
        events
    }

    fn label(output: &FullOutput, name: &str) -> Option<Pos2> {
        output.shapes.iter().find_map(|shape| match &shape.shape {
            egui::Shape::Text(shape) if shape.galley.text().trim_end_matches(ic::CLOUD).trim_end().ends_with(name) => {
                Some(shape.visual_bounding_rect().center())
            }
            _ => None,
        })
    }

    fn render(ctx: &egui::Context, state: &mut State, repo: &Path, events: Vec<Event>) -> FullOutput {
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, egui::vec2(600.0, 500.0))),
                events,
                ..Default::default()
            },
            |ui| {
                ui.horizontal(|ui| {
                    if let Some(filter) = state.show(ui, repo, "main") {
                        state.selected = filter;
                    }
                });
            },
        );
        output.textures_delta.clear();
        output
    }

    #[test]
    fn branch_picker_filters_and_stays_open_while_toggling() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let repo = TestRepo(std::env::temp_dir().join(format!("edittr-branch-picker-{}-{unique}", std::process::id())));
        std::fs::create_dir(&repo.0).unwrap();
        let git = |args: &[&str]| git::run(&repo.0, args).unwrap();
        git(&["init", "-b", "main"]);
        git(&["config", "user.name", "Test Author"]);
        git(&["config", "user.email", "author@example.invalid"]);
        git(&["config", "core.hooksPath", ".git/test-hooks"]);
        git(&["-c", "commit.gpgsign=false", "commit", "--allow-empty", "-m", "Initial"]);
        git(&["update-ref", "refs/remotes/origin/feature/x", "HEAD"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&["update-ref", "refs/remotes/fork/main", "HEAD"]);
        let listed: Vec<_> = branches(git::branch_refs(&repo.0).unwrap())
            .into_iter()
            .map(|branch| (branch.name, branch.references.len(), branch.remote))
            .collect();
        assert_eq!(
            listed,
            [
                ("feature/x".into(), 1, true),
                ("fork/main".into(), 1, true),
                ("main".into(), 2, true)
            ]
        );

        let ctx = egui::Context::default();
        let mut state = State::default();
        let first = render(&ctx, &mut state, &repo.0, Vec::new());
        let open = label(&first, "All branches").unwrap();
        render(&ctx, &mut state, &repo.0, click(open));

        let deadline = Instant::now() + Duration::from_secs(5);
        let ready = loop {
            let frame = render(&ctx, &mut state, &repo.0, Vec::new());
            if label(&frame, "feature/x").is_some() {
                break frame;
            }
            assert!(Instant::now() < deadline, "branch picker did not load");
            std::thread::sleep(Duration::from_millis(10));
        };
        let search = label(&ready, "Filter branches").unwrap();
        render(&ctx, &mut state, &repo.0, click(search));
        render(&ctx, &mut state, &repo.0, vec![Event::Text("FEATURE".into())]);
        let filtered = render(&ctx, &mut state, &repo.0, Vec::new());
        assert!(label(&filtered, "main").is_none());
        let branch = label(&filtered, "feature/x").unwrap();
        assert!(branch.x < 110.0, "the names start at the left: {branch:?}");

        render(&ctx, &mut state, &repo.0, click(branch));
        assert_eq!(
            state.selected,
            HistoryFilter::Picked([b"refs/remotes/origin/feature/x".to_vec()].into())
        );
        let open = render(&ctx, &mut state, &repo.0, Vec::new());
        assert!(label(&open, "Current branch").is_some());
        render(&ctx, &mut state, &repo.0, click(branch));
        assert_eq!(state.selected, HistoryFilter::All);
        let open = render(&ctx, &mut state, &repo.0, Vec::new());
        let current = label(&open, "Current branch").unwrap();
        render(&ctx, &mut state, &repo.0, click(current));
        assert_eq!(state.selected, HistoryFilter::Current);
        let closed = render(&ctx, &mut state, &repo.0, Vec::new());
        assert!(label(&closed, "Current branch: main").is_some());
        assert!(label(&closed, "feature/x").is_none());
    }
}
