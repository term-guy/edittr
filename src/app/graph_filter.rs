use super::{App, Graph, Vcs, egui, git, ic};
use git::HistoryFilter;
use std::path::Path;
use std::sync::mpsc::{Receiver, TryRecvError, channel};

pub(super) enum HistoryUpdate {
    Cached(Graph),
    Finished(Result<(Graph, HistoryFilter), String>),
}

struct Branch {
    reference: Vec<u8>,
    name: String,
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
            .or_else(|| reference.strip_prefix(b"refs/remotes/"))
            .unwrap_or(reference),
    )
    .into_owned()
}

impl State {
    fn show(&mut self, ui: &mut egui::Ui, repo: &Path, current: &str) -> Option<HistoryFilter> {
        let label = match &self.selected {
            HistoryFilter::All => "All branches".into(),
            HistoryFilter::Current if current.is_empty() || current == "HEAD" => "Current branch: HEAD".into(),
            HistoryFilter::Current => format!("Current branch: {current}"),
            HistoryFilter::Picked(refs) if refs.len() == 1 => branch_name(refs.first().unwrap()),
            HistoryFilter::Picked(refs) => format!("{} branches", refs.len()),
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
                        let result = git::branch_refs(&repo).map(|refs| {
                            refs.into_iter()
                                .map(|reference| Branch {
                                    name: branch_name(&reference),
                                    reference,
                                })
                                .collect()
                        });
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
                    let mut checked = matches!(&self.selected, HistoryFilter::Picked(refs) if refs.contains(&branch.reference));
                    if ui
                        .push_id(&branch.reference, |ui| {
                            let size = egui::vec2(ui.available_width(), row_height);
                            ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                ui.set_min_size(size);
                                ui.checkbox(&mut checked, &branch.name)
                            })
                            .inner
                        })
                        .inner
                        .on_hover_text(String::from_utf8_lossy(&branch.reference))
                        .changed()
                    {
                        selection = Some((&branch.reference, checked));
                    }
                }
            },
        );
        let (reference, checked) = selection?;
        let mut refs = match &self.selected {
            HistoryFilter::Picked(refs) => refs.clone(),
            _ => Default::default(),
        };
        if checked {
            refs.insert(reference.clone());
        } else {
            refs.remove(reference);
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
            egui::Shape::Text(shape) if shape.galley.text().ends_with(name) => Some(shape.visual_bounding_rect().center()),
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

        let ctx = egui::Context::default();
        let mut state = State::default();
        let first = render(&ctx, &mut state, &repo.0, Vec::new());
        let open = label(&first, "All branches").unwrap();
        render(&ctx, &mut state, &repo.0, click(open));

        let deadline = Instant::now() + Duration::from_secs(5);
        let ready = loop {
            let frame = render(&ctx, &mut state, &repo.0, Vec::new());
            if label(&frame, "origin/feature/x").is_some() {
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
        let branch = label(&filtered, "origin/feature/x").unwrap();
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
        assert!(label(&closed, "origin/feature/x").is_none());
    }
}
