//! The Notes view in the sidebar: every note (Markdown file) in the notes folder as a tree of
//! folders, sorted by name or date, with a filter; notes and folders move by drag and drop
//! (relative image and link paths in the moved notes are rewritten so they keep working).

use super::*;
use std::collections::HashSet;
use std::time::SystemTime;

#[derive(Clone, Debug)]
pub(super) struct Node {
    path: PathBuf,
    /// A note's first heading (else its file name); a folder's name.
    title: String,
    folder: bool,
    modified: SystemTime,
    children: Vec<Node>,
}

#[derive(Clone, Copy, PartialEq, Default)]
enum Sort {
    #[default]
    Name,
    /// Newest first.
    Modified,
}

enum Dialog {
    NewFolder {
        parent: PathBuf,
        name: String,
        error: Option<String>,
    },
    Rename {
        path: PathBuf,
        name: String,
        error: Option<String>,
    },
    Delete {
        path: PathBuf,
        folder: bool,
        error: Option<String>,
    },
}

/// What is being dragged in the Notes view.
#[derive(Clone)]
struct NoteDrag(PathBuf);

#[derive(Default)]
pub(super) struct NotesPanel {
    tree: Option<Node>,
    rx: Option<Receiver<Node>>,
    /// Read the folder again (when the view is shown) after this moment.
    stale_at: Option<Instant>,
    loaded: bool,
    expanded: HashSet<PathBuf>,
    sort: Sort,
    filter: String,
    dialog: Option<Dialog>,
    /// The clicked note or folder (and whether it is a folder): Delete and F2 act on it.
    selected: Option<(PathBuf, bool)>,
    /// Its row, to tell whether it still has the keyboard focus.
    selected_row: Option<egui::Id>,
}

impl NotesPanel {
    #[cfg(feature = "tour")]
    pub(super) fn expand(&mut self, dir: PathBuf) {
        self.expanded.insert(dir);
    }

    /// Read the notes again (soon: a save may still be writing).
    pub(super) fn mark_stale(&mut self) {
        let at = Instant::now() + std::time::Duration::from_millis(600);
        self.stale_at = Some(self.stale_at.map_or(at, |old| old.min(at)));
    }
}

enum Act {
    /// A row was clicked (`true`: take the keyboard focus) or the selected row was drawn.
    Select(PathBuf, bool, egui::Id, bool),
    Open(PathBuf),
    Toggle(PathBuf),
    NewNote(PathBuf),
    NewFolder(PathBuf),
    Rename(PathBuf),
    Delete(PathBuf, bool),
    Move(PathBuf, PathBuf),
    Reveal(PathBuf),
    Copy(String),
}

fn is_note(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("markdown"))
}

/// A note's first heading, else its file name without extension.
fn title(path: &Path) -> String {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let Ok(file) = std::fs::File::open(path) else { return stem };
    let mut head = Vec::new();
    let _ = std::io::Read::read_to_end(&mut std::io::Read::take(file, 4096), &mut head);
    let head = String::from_utf8_lossy(&head);
    head.lines()
        .find_map(|line| {
            line.trim_start()
                .strip_prefix('#')
                .map(|h| h.trim_start_matches('#').trim().to_owned())
        })
        .filter(|h| !h.is_empty())
        .unwrap_or(stem)
}

/// The notes under `dir`: Markdown files and the folders holding them (not `images` folders
/// or hidden ones).
fn scan(dir: &Path) -> Node {
    let modified = |path: &Path| std::fs::metadata(path).and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
    let mut children = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            if path.is_dir() {
                if name != "images" {
                    children.push(scan(&path));
                }
            } else if is_note(&path) {
                children.push(Node {
                    title: title(&path),
                    modified: modified(&path),
                    path,
                    folder: false,
                    children: Vec::new(),
                });
            }
        }
    }
    Node {
        title: dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        modified: modified(dir),
        path: dir.to_owned(),
        folder: true,
        children,
    }
}

fn count_notes(node: &Node) -> usize {
    node.children
        .iter()
        .map(|child| if child.folder { count_notes(child) } else { 1 })
        .sum()
}

fn sorted(children: &[Node], sort: Sort) -> Vec<&Node> {
    let mut list: Vec<&Node> = children.iter().collect();
    list.sort_by(|a, b| {
        b.folder.cmp(&a.folder).then_with(|| match (sort, a.folder) {
            (Sort::Modified, false) => b.modified.cmp(&a.modified),
            _ => a.title.to_lowercase().cmp(&b.title.to_lowercase()),
        })
    });
    list
}

/// Lexically resolve `.` and `..`.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// `to` relative to the folder `from`, with `/` separators.
fn relative(from: &Path, to: &Path) -> String {
    let (from, to) = (normalize(from), normalize(to));
    let a: Vec<_> = from.components().collect();
    let b: Vec<_> = to.components().collect();
    let common = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let mut parts: Vec<String> = vec!["..".into(); a.len() - common];
    parts.extend(b[common..].iter().map(|c| c.as_os_str().to_string_lossy().into_owned()));
    parts.join("/")
}

/// The note at `old` moves to `new`: rewrite its relative image and link targets so they still
/// point at the same files. Targets inside `moved` (the note itself, or a moved folder) move
/// along and are kept.
pub(super) fn rebase_links(text: &str, old: &Path, new: &Path, moved: &Path) -> String {
    use pulldown_cmark::{Event, Options, Parser, Tag};
    let (Some(new_dir), true) = (new.parent(), old.parent().is_some()) else {
        return text.to_owned();
    };
    let mut edits = Vec::new();
    for (event, range) in Parser::new_ext(text, Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS).into_offset_iter() {
        let (Event::Start(Tag::Image { dest_url, .. }) | Event::Start(Tag::Link { dest_url, .. })) = event else {
            continue;
        };
        let dest = dest_url.as_ref();
        if dest.is_empty() || dest.starts_with('#') || Path::new(dest).is_absolute() || url::Url::parse(dest).is_ok() {
            continue;
        }
        let Some(target) = crate::jira::local_path(old, dest) else {
            continue;
        };
        let target = normalize(&target);
        if target.starts_with(normalize(moved)) {
            continue;
        }
        let rewritten = relative(new_dir, &target).replace(' ', "%20");
        // The target as written, after the "](" of this image or link.
        let source = &text[range.clone()];
        let Some(open) = source.rfind("](") else { continue };
        if let Some(at) = source[open..].find(dest) {
            let start = range.start + open + at;
            edits.push((start..start + dest.len(), rewritten));
        }
    }
    let mut out = text.to_owned();
    for (range, rewritten) in edits.into_iter().rev() {
        out.replace_range(range, &rewritten);
    }
    out
}

fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                files_under(&path, out);
            } else if is_note(&path) {
                out.push(path);
            }
        }
    }
}

/// Move (or rename) a note or folder from `from` to `to`, rewriting the moved notes' links.
fn relocate(from: &Path, to: &Path) -> Result<(), String> {
    if to.exists() {
        return Err(format!("{} already exists", to.display()));
    }
    if to.starts_with(from) {
        return Err("A folder can't go inside itself".into());
    }
    std::fs::rename(from, to).map_err(|err| format!("Could not move {}: {err}", from.display()))?;
    let mut notes = Vec::new();
    if to.is_dir() {
        files_under(to, &mut notes);
    } else {
        notes.push(to.to_owned());
    }
    for note in notes {
        let old = from.join(note.strip_prefix(to).unwrap_or(Path::new("")));
        let old = if to.is_dir() { old } else { from.to_owned() };
        if let Ok(text) = std::fs::read_to_string(&note) {
            let rebased = rebase_links(&text, &old, &note, from);
            if rebased != text {
                std::fs::write(&note, rebased).map_err(|err| format!("Could not update {}: {err}", note.display()))?;
            }
        }
    }
    Ok(())
}

fn row_ui(ui: &mut egui::Ui, node: &Node, depth: usize, panel: &NotesPanel, active: Option<&Path>, acts: &mut Vec<Act>) {
    let expanded = panel.expanded.contains(&node.path);
    let text = if node.folder {
        let caret = if expanded { ic::CARET_DOWN } else { ic::CARET_RIGHT };
        let icon = if expanded { ic::FOLDER_OPEN } else { ic::FOLDER };
        format!("{caret} {icon} {}", node.title)
    } else {
        format!("     {} {}", ic::FILE, node.title)
    };
    let row = ui
        .horizontal(|ui| {
            ui.add_space(depth as f32 * 12.0);
            let selected = panel.selected.as_ref().is_some_and(|(path, _)| *path == node.path);
            ui.add(egui::Button::selectable(selected || active == Some(node.path.as_path()), text).truncate())
        })
        .inner;
    // The row itself also senses drags (a separate drag area on top would swallow the clicks):
    // a click opens, a press that moves drags.
    let row = row.interact(egui::Sense::click_and_drag());
    row.dnd_set_drag_payload(NoteDrag(node.path.clone()));
    let clicked = row.clicked() || row.secondary_clicked();
    if clicked || panel.selected.as_ref().is_some_and(|(path, _)| *path == node.path) {
        acts.push(Act::Select(node.path.clone(), node.folder, row.id, clicked));
    }
    if row.clicked() {
        acts.push(if node.folder {
            Act::Toggle(node.path.clone())
        } else {
            Act::Open(node.path.clone())
        });
    }
    if !node.folder {
        let name = node.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        row.clone().on_hover_text(name);
    }
    // Dropping on a note puts the dragged item in that note's folder.
    let target = if node.folder {
        node.path.clone()
    } else {
        node.path.parent().map(Path::to_owned).unwrap_or_default()
    };
    if row.dnd_hover_payload::<NoteDrag>().is_some_and(|dragged| dragged.0 != node.path) {
        let stroke = egui::Stroke::new(1.5, ui.visuals().selection.stroke.color);
        ui.painter().rect_stroke(row.rect, 3.0, stroke, egui::StrokeKind::Inside);
    }
    if let Some(dragged) = row.dnd_release_payload::<NoteDrag>()
        && dragged.0 != node.path
    {
        acts.push(Act::Move(dragged.0.clone(), target.clone()));
    }
    row.context_menu(|ui| {
        let mut item = |ui: &mut egui::Ui, label: &str, act: Act| {
            if ui.button(label).clicked() {
                acts.push(act);
                ui.close();
            }
        };
        if node.folder {
            item(ui, "New note here", Act::NewNote(node.path.clone()));
            item(ui, "New folder here…", Act::NewFolder(node.path.clone()));
        } else {
            item(ui, "Open", Act::Open(node.path.clone()));
            item(ui, "New note in this folder", Act::NewNote(target.clone()));
        }
        ui.separator();
        item(ui, "Rename…", Act::Rename(node.path.clone()));
        item(ui, "Delete…", Act::Delete(node.path.clone(), node.folder));
        ui.separator();
        item(ui, crate::reveal::LABEL, Act::Reveal(node.path.clone()));
        item(ui, "Copy path", Act::Copy(node.path.display().to_string()));
    });
    if node.folder && expanded {
        for child in sorted(&node.children, panel.sort) {
            row_ui(ui, child, depth + 1, panel, active, acts);
        }
    }
}

/// Notes matching the filter (title or file name), with their folder.
fn matches<'a>(node: &'a Node, filter: &str, out: &mut Vec<&'a Node>) {
    for child in &node.children {
        if child.folder {
            matches(child, filter, out);
        } else {
            let name = child
                .path
                .file_name()
                .map(|n| n.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if child.title.to_lowercase().contains(filter) || name.contains(filter) {
                out.push(child);
            }
        }
    }
}

impl App {
    pub(super) fn notes_view(&mut self, ui: &mut egui::Ui) {
        let root = self.settings.notes_folder();
        let panel = &mut self.notes_panel;
        if let Some(tree) = receive(&mut panel.rx) {
            panel.tree = Some(tree);
        }
        let stale = !panel.loaded || panel.stale_at.is_some_and(|at| Instant::now() >= at);
        if stale && panel.rx.is_none() {
            panel.loaded = true;
            panel.stale_at = None;
            let dir = root.clone();
            panel.rx = Some(background(ui.ctx(), move || scan(&dir)));
        } else if let Some(at) = panel.stale_at {
            ui.ctx().request_repaint_after(at.saturating_duration_since(Instant::now()));
        }
        let mut acts = Vec::new();
        ui.horizontal(|ui| {
            let count = self.notes_panel.tree.as_ref().map(count_notes).unwrap_or_default();
            ui.strong(if count > 0 { format!("NOTES ({count})") } else { "NOTES".into() });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if icon_button(ui, ic::ARROWS_CLOCKWISE).on_hover_text("Refresh").clicked() {
                    self.notes_panel.loaded = false;
                }
                let sort = self.notes_panel.sort;
                let (label, next) = match sort {
                    Sort::Name => ("Sorted by name: click to sort by date", Sort::Modified),
                    Sort::Modified => ("Sorted by date (newest first): click to sort by name", Sort::Name),
                };
                if icon_button(ui, ic::LIST).on_hover_text(label).clicked() {
                    self.notes_panel.sort = next;
                }
                if icon_button(ui, ic::FOLDER_PLUS).on_hover_text("New folder").clicked() {
                    acts.push(Act::NewFolder(root.clone()));
                }
                let entry = commands::entry(Command::NewNote);
                if icon_button(ui, ic::PENCIL_SIMPLE)
                    .on_hover_text(format!("{} ({})", entry.title, entry.shortcut_text(ui.ctx())))
                    .clicked()
                {
                    acts.push(Act::NewNote(root.clone()));
                }
            });
        });
        let folder = ui
            .add(
                egui::Label::new(RichText::new(root.display().to_string()).weak().small())
                    .truncate()
                    .sense(egui::Sense::click()),
            )
            .on_hover_text(format!(
                "{}\nClick to show it in the file manager. Change it in Settings → Notes.",
                root.display()
            ));
        if folder.clicked() {
            acts.push(Act::Reveal(root.clone()));
        }
        ui.add(
            egui::TextEdit::singleline(&mut self.notes_panel.filter)
                .hint_text("Filter notes")
                .desired_width(f32::INFINITY),
        );
        ui.separator();
        let active = self.active_path().map(Path::to_owned);
        let panel = &self.notes_panel;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            let Some(tree) = &panel.tree else {
                ui.weak("Reading notes…");
                return;
            };
            if tree.children.is_empty() {
                ui.weak("No notes yet. New note (Ctrl/Cmd+Alt+N) starts one.");
            }
            let filter = panel.filter.trim().to_lowercase();
            if filter.is_empty() {
                for child in sorted(&tree.children, panel.sort) {
                    row_ui(ui, child, 0, panel, active.as_deref(), &mut acts);
                }
            } else {
                let mut found = Vec::new();
                matches(tree, &filter, &mut found);
                if found.is_empty() {
                    ui.weak("No notes match");
                }
                if panel.sort == Sort::Modified {
                    found.sort_by_key(|a| std::cmp::Reverse(a.modified));
                }
                for note in found {
                    let selected = active.as_deref() == Some(note.path.as_path())
                        || panel.selected.as_ref().is_some_and(|(path, _)| *path == note.path);
                    let folder = note
                        .path
                        .parent()
                        .and_then(|p| p.strip_prefix(&tree.path).ok())
                        .map(|p| p.display().to_string())
                        .unwrap_or_default();
                    let row = ui.add(egui::Button::selectable(selected, format!("{} {}", ic::FILE, note.title)).truncate());
                    if !folder.is_empty() {
                        ui.weak(RichText::new(format!("      {folder}")).small());
                    }
                    let clicked = row.clicked();
                    if clicked || panel.selected.as_ref().is_some_and(|(path, _)| *path == note.path) {
                        acts.push(Act::Select(note.path.clone(), false, row.id, clicked));
                    }
                    if clicked {
                        acts.push(Act::Open(note.path.clone()));
                    }
                }
            }
            // The empty space below the tree is the notes folder itself, as a drop target.
            let rest = ui.available_rect_before_wrap();
            let space = ui.allocate_rect(
                rest.with_min_y(rest.top()).with_max_y(rest.bottom().max(rest.top() + 40.0)),
                egui::Sense::hover(),
            );
            if space.dnd_hover_payload::<NoteDrag>().is_some() {
                ui.painter().rect_stroke(
                    space.rect.shrink(2.0),
                    3.0,
                    egui::Stroke::new(1.5, ui.visuals().selection.stroke.color),
                    egui::StrokeKind::Inside,
                );
            }
            if let Some(dragged) = space.dnd_release_payload::<NoteDrag>() {
                acts.push(Act::Move(dragged.0.clone(), tree.path.clone()));
            }
        });
        // What is being dragged follows the pointer.
        if let Some(dragged) = egui::DragAndDrop::payload::<NoteDrag>(ui.ctx())
            && let Some(pos) = ui.ctx().pointer_interact_pos()
        {
            let name = dragged.0.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
            let painter = ui
                .ctx()
                .layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::unique("note-drag")));
            painter.text(
                pos + egui::vec2(14.0, 4.0),
                egui::Align2::LEFT_TOP,
                format!("{} {name}", ic::FILE),
                egui::FontId::proportional(13.0),
                ui.visuals().strong_text_color(),
            );
        }
        for act in acts {
            self.notes_act(act, ui.ctx());
        }
    }

    fn notes_act(&mut self, act: Act, ctx: &egui::Context) {
        match act {
            Act::Select(path, folder, row, focus) => {
                if focus {
                    ctx.memory_mut(|m| m.request_focus(row));
                }
                self.notes_panel.selected = Some((path, folder));
                self.notes_panel.selected_row = Some(row);
            }
            Act::Open(path) => self.open_file(&path),
            Act::Toggle(path) => {
                if !self.notes_panel.expanded.remove(&path) {
                    self.notes_panel.expanded.insert(path);
                }
            }
            Act::NewNote(dir) => {
                self.new_note_in(dir.clone());
                self.notes_panel.expanded.insert(dir);
                self.notes_panel.mark_stale();
            }
            Act::NewFolder(parent) => {
                self.notes_panel.dialog = Some(Dialog::NewFolder {
                    parent,
                    name: String::new(),
                    error: None,
                })
            }
            Act::Rename(path) => {
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                self.notes_panel.dialog = Some(Dialog::Rename { path, name, error: None });
            }
            Act::Delete(path, folder) => self.notes_panel.dialog = Some(Dialog::Delete { path, folder, error: None }),
            Act::Move(from, to_dir) => {
                if from.parent() == Some(to_dir.as_path()) {
                    return;
                }
                let Some(name) = from.file_name() else { return };
                let to = to_dir.join(name);
                match self.relocate_note(&from, &to) {
                    Ok(()) => {
                        self.message = format!("Moved {} to {}", name.to_string_lossy(), to_dir.display());
                        self.notes_panel.expanded.insert(to_dir);
                    }
                    Err(err) => self.message = err,
                }
            }
            Act::Reveal(path) => self.reveal_in_file_manager(&path),
            Act::Copy(text) => ctx.copy_text(text),
        }
    }

    /// Delete (or Cmd+Backspace on macOS) and F2 on the selected Notes row: delete or rename it.
    /// Runs before the global shortcuts, where F2 renames a symbol.
    pub(super) fn notes_key_shortcuts(&mut self, ctx: &egui::Context) {
        let panel = &self.notes_panel;
        let (Some((path, folder)), Some(row)) = (&panel.selected, panel.selected_row) else {
            return;
        };
        if self.side != Side::Notes
            || !self.side_open
            || panel.dialog.is_some()
            || egui::Popup::is_any_open(ctx)
            || ctx.memory(|m| m.top_modal_layer().is_some() || m.focused() != Some(row))
        {
            return;
        }
        let (path, folder) = (path.clone(), *folder);
        let mac = ctx.os().is_mac();
        let (delete, rename) = ctx.input_mut(|input| {
            let (mut delete, mut rename) = (false, false);
            input.events.retain(|event| {
                let egui::Event::Key {
                    key,
                    pressed: true,
                    repeat: false,
                    modifiers,
                    ..
                } = event
                else {
                    return true;
                };
                let is_delete = (*key == Key::Delete && *modifiers == Modifiers::NONE)
                    || (mac && *key == Key::Backspace && *modifiers == (Modifiers::MAC_CMD | Modifiers::COMMAND));
                let is_rename = *key == Key::F2 && *modifiers == Modifiers::NONE;
                delete |= is_delete;
                rename |= is_rename;
                !(is_delete || is_rename)
            });
            (delete, rename)
        });
        if delete {
            self.notes_act(Act::Delete(path, folder), ctx);
        } else if rename {
            self.notes_act(Act::Rename(path), ctx);
        }
    }

    /// Move or rename a note or folder, and follow it in the open tabs.
    fn relocate_note(&mut self, from: &Path, to: &Path) -> Result<(), String> {
        relocate(from, to)?;
        for i in 0..self.tabs.len() {
            let Tab::File(doc) = &self.tabs[i] else { continue };
            let Ok(rest) = doc.path.strip_prefix(from) else { continue };
            let new_path = if rest.as_os_str().is_empty() {
                to.to_owned()
            } else {
                to.join(rest)
            };
            let old_path = doc.path.clone();
            self.retarget(i, new_path.clone());
            // The open text gets the same link changes as the file.
            if let Tab::File(doc) = &mut self.tabs[i] {
                let rebased = rebase_links(&doc.text, &old_path, &new_path, from);
                if rebased != doc.text {
                    let clean = !doc.dirty();
                    let len = doc.text.len();
                    doc.ed.replace(&mut doc.text, 0..len, &rebased);
                    doc.version += 1;
                    doc.disk_version = doc.version;
                    if clean {
                        let (crlf, encoding) = (doc.crlf, doc.encoding);
                        doc.mark_saved(rebased, crlf, encoding);
                    }
                }
            }
        }
        if self.notes_panel.expanded.remove(from) {
            self.notes_panel.expanded.insert(to.to_owned());
        }
        if let Some((path, _)) = &mut self.notes_panel.selected
            && let Ok(rest) = path.strip_prefix(from)
        {
            *path = if rest.as_os_str().is_empty() {
                to.to_owned()
            } else {
                to.join(rest)
            };
        }
        self.notes_panel.loaded = false;
        Ok(())
    }

    pub(super) fn notes_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = &mut self.notes_panel.dialog else { return };
        let mut done = None;
        egui::Modal::new(egui::Id::unique("notes_dialog")).show(ctx, |ui| {
            ui.set_width(420.0);
            let (title, field, error) = match dialog {
                Dialog::NewFolder { name, error, .. } => ("New folder", Some(name), error),
                Dialog::Rename { name, error, .. } => ("Rename", Some(name), error),
                Dialog::Delete { path, folder, error } => {
                    let what = if *folder { "folder and the notes in it" } else { "note" };
                    ui.heading("Delete");
                    ui.label(format!(
                        "Move the {what} \"{}\" to the trash?",
                        path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()
                    ));
                    ("", None, error)
                }
            };
            if let Some(name) = field {
                ui.heading(title);
                let response = ui.add(egui::TextEdit::singleline(name).desired_width(f32::INFINITY));
                if !response.has_focus() && !response.lost_focus() {
                    response.request_focus();
                }
                if response.changed() {
                    *error = None;
                }
            }
            if let Some(err) = error {
                ui.colored_label(ui.visuals().error_fg_color, err.as_str());
            }
            ui.horizontal(|ui| {
                let ok = if matches!(dialog, Dialog::Delete { .. }) { "Delete" } else { "OK" };
                if ui.button(ok).clicked() || ui.input(|i| i.key_pressed(Key::Enter)) {
                    done = Some(true);
                }
                if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                    done = Some(false);
                }
            });
        });
        match done {
            Some(true) => {}
            Some(false) => {
                self.notes_panel.dialog = None;
                return;
            }
            None => return,
        }
        let Some(dialog) = self.notes_panel.dialog.take() else { return };
        let result = match &dialog {
            Dialog::NewFolder { parent, name, .. } => {
                let name = name.trim();
                if name.is_empty() || name.contains(['/', '\\']) || name == "images" {
                    Err("Enter a folder name (not \"images\", without / or \\)".to_owned())
                } else {
                    let path = parent.join(name);
                    std::fs::create_dir(&path)
                        .map_err(|err| format!("Could not create {}: {err}", path.display()))
                        .map(|()| {
                            self.notes_panel.expanded.insert(parent.clone());
                            self.notes_panel.loaded = false;
                        })
                }
            }
            Dialog::Rename { path, name, .. } => {
                let mut name = name.trim().to_owned();
                if path.is_file() && is_note(path) && !is_note(Path::new(&name)) {
                    name.push_str(".md");
                }
                if name.is_empty() || name.contains(['/', '\\']) {
                    Err("Enter a name without / or \\".to_owned())
                } else {
                    let to = path.with_file_name(&name);
                    if to == *path { Ok(()) } else { self.relocate_note(path, &to) }
                }
            }
            Dialog::Delete { path, .. } => trash::delete(path)
                .map_err(|err| format!("Could not move it to the trash: {err}"))
                .map(|()| {
                    let open: Vec<usize> = self
                        .tabs
                        .iter()
                        .enumerate()
                        .filter(|(_, t)| matches!(t, Tab::File(d) if d.path.starts_with(path)))
                        .map(|(i, _)| i)
                        .collect();
                    self.close_tabs(open, false);
                    self.notes_panel.selected = None;
                    self.notes_panel.loaded = false;
                }),
        };
        if let Err(err) = result {
            let mut dialog = dialog;
            match &mut dialog {
                Dialog::NewFolder { error, .. } | Dialog::Rename { error, .. } | Dialog::Delete { error, .. } => *error = Some(err),
            }
            self.notes_panel.dialog = Some(dialog);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dragging_a_note_onto_a_folder_moves_it() {
        let root = std::env::temp_dir().join(format!("edittr-notes-dnd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("work")).unwrap();
        std::fs::write(root.join("bug.md"), "# Login bug\n").unwrap();
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let (writer, worker) = SettingsWriter::start();
        let startup = Startup {
            root: None,
            file: None,
            restore: false,
            window: Default::default(),
        };
        let mut app = App::new(&cc, startup, Default::default(), writer, None);
        app.settings.notes_folder = Some(root.clone());
        let frame = |events: Vec<egui::Event>, app: &mut App| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(300.0, 400.0))),
                    events,
                    ..Default::default()
                },
                |ui| app.notes_view(ui),
            );
            output.textures_delta.clear();
            output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(text) => Some((text.galley.text().to_owned(), text.visual_bounding_rect().center())),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let find = |texts: &[(String, egui::Pos2)], part: &str| texts.iter().find(|(t, _)| t.contains(part)).map(|(_, p)| *p);
        let mut texts = Vec::new();
        for _ in 0..200 {
            texts = frame(vec![], &mut app);
            if find(&texts, "Login bug").is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let note = find(&texts, "Login bug").expect("the note is listed by its heading");
        let folder = find(&texts, "work").expect("the folder is listed");
        let click = |pos| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Default::default(),
                },
            ]
        };
        // A click opens the note, and a click on a folder expands it.
        frame(click(note), &mut app);
        assert!(
            app.open_jobs.iter().any(|job| job.path == root.join("bug.md")),
            "clicking a note opens it"
        );
        frame(click(folder), &mut app);
        assert!(
            app.notes_panel.expanded.contains(&root.join("work")),
            "clicking a folder expands it"
        );
        frame(click(folder), &mut app);
        assert!(!app.notes_panel.expanded.contains(&root.join("work")));
        // A right-click shows the menu, and its items work.
        let secondary = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: Default::default(),
        };
        frame(vec![egui::Event::PointerMoved(note), secondary(note, true)], &mut app);
        frame(vec![secondary(note, false)], &mut app);
        let menu = frame(vec![], &mut app);
        let rename = find(&menu, "Rename").expect("right-click shows the menu");
        assert!(find(&menu, "Delete").is_some() && find(&menu, crate::reveal::LABEL).is_some());
        frame(click(rename), &mut app);
        assert!(
            matches!(&app.notes_panel.dialog, Some(Dialog::Rename { path, .. }) if *path == root.join("bug.md")),
            "Rename… opens the rename dialog"
        );
        app.notes_panel.dialog = None;
        frame(vec![], &mut app);
        // The clicked note is selected: F2 renames it and Delete deletes it.
        frame(click(note), &mut app);
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        };
        for (pressed, expect_rename) in [(Key::F2, true), (Key::Delete, false)] {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events: vec![key(pressed)],
                    ..Default::default()
                },
                |ui| {
                    app.side = Side::Notes;
                    app.side_open = true;
                    app.notes_key_shortcuts(ui.ctx());
                    app.notes_view(ui);
                },
            );
            output.textures_delta.clear();
            let path = root.join("bug.md");
            match &app.notes_panel.dialog {
                Some(Dialog::Rename { path: p, .. }) if expect_rename => assert_eq!(*p, path),
                Some(Dialog::Delete {
                    path: p, folder: false, ..
                }) if !expect_rename => assert_eq!(*p, path),
                _ => panic!("{pressed:?} on the selected note: no dialog"),
            }
            app.notes_panel.dialog = None;
            frame(click(note), &mut app);
        }
        frame(vec![egui::Event::PointerMoved(egui::pos2(290.0, 390.0))], &mut app);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        frame(vec![egui::Event::PointerMoved(note), button(note, true)], &mut app);
        for step in 1..=6 {
            let pos = note + (folder - note) * (step as f32 / 6.0);
            frame(vec![egui::Event::PointerMoved(pos)], &mut app);
        }
        frame(vec![button(folder, false)], &mut app);
        frame(vec![], &mut app);
        assert!(root.join("work/bug.md").is_file(), "{}", app.message);
        assert!(!root.join("bug.md").exists());
        drop(app);
        worker.join().unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn relative_paths() {
        assert_eq!(relative(Path::new("/n/a"), Path::new("/n/images/x.png")), "../images/x.png");
        assert_eq!(relative(Path::new("/n"), Path::new("/n/a/images/x.png")), "a/images/x.png");
        assert_eq!(relative(Path::new("/n/a/b"), Path::new("/n/a/../c/x.png")), "../../c/x.png");
    }

    #[test]
    fn moving_a_note_keeps_its_images_and_links() {
        let text = "# T\n\n![shot](images/a%20b.png) [doc](other.md) [web](https://x.io) [here](#t) ![s](<images/c d.png>)\n";
        let moved = rebase_links(text, Path::new("/n/note.md"), Path::new("/n/work/note.md"), Path::new("/n/note.md"));
        assert_eq!(
            moved,
            "# T\n\n![shot](../images/a%20b.png) [doc](../other.md) [web](https://x.io) [here](#t) ![s](<../images/c%20d.png>)\n"
        );
        // Inside a moved folder, targets that moved along stay as they are.
        let inside = rebase_links(
            "![a](images/a.png) ![b](../b.png)",
            Path::new("/n/w/x.md"),
            Path::new("/n/z/w/x.md"),
            Path::new("/n/w"),
        );
        assert_eq!(inside, "![a](images/a.png) ![b](../../b.png)");
    }

    #[test]
    fn relocating_notes_and_folders_on_disk() {
        let root = std::env::temp_dir().join(format!("edittr-notes-panel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("images")).unwrap();
        std::fs::create_dir_all(root.join("work")).unwrap();
        std::fs::write(root.join("images/a.png"), b"x").unwrap();
        std::fs::write(root.join("note.md"), "# Login bug\n\n![a](images/a.png)\n").unwrap();
        std::fs::write(root.join("work/plan.md"), "plan").unwrap();

        relocate(&root.join("note.md"), &root.join("work/note.md")).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("work/note.md")).unwrap(),
            "# Login bug\n\n![a](../images/a.png)\n"
        );
        assert!(relocate(&root.join("work"), &root.join("work/inner")).is_err());
        std::fs::create_dir_all(root.join("archive")).unwrap();
        relocate(&root.join("work"), &root.join("archive/work")).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("archive/work/note.md")).unwrap(),
            "# Login bug\n\n![a](../../images/a.png)\n"
        );

        let tree = scan(&root);
        assert_eq!(count_notes(&tree), 2);
        let names: Vec<_> = sorted(&tree.children, Sort::Name).iter().map(|n| n.title.clone()).collect();
        assert_eq!(names, ["archive"], "images folders are hidden");
        let archive = &tree.children[0].children[0];
        let titles: Vec<_> = archive.children.iter().map(|n| n.title.as_str()).collect();
        assert!(titles.contains(&"Login bug") && titles.contains(&"plan"), "{titles:?}");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
