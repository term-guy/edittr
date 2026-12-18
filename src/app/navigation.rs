use super::{App, Side, Tab, VcsOperation, background, fuzzy_filter, fuzzy_filter_with_bonus, project_files, receive};
use crate::commands::{self, COMMANDS, Command};
use crate::vcs::{Stash, Vcs};
use crate::{symbols, tasks, workspace};
use eframe::egui::{self, Key, Modifiers};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

const DEBOUNCE: Duration = Duration::from_millis(150);
/// More than any difference in length or position: among commands that match equally well
/// (all start with the query, all contain it, ...), the recently used ones come first.
const RECENT_COMMAND_BONUS: i64 = 1 << 40;

#[derive(Clone, Copy)]
enum Mode {
    Commands,
    Bookmarks,
    Document { id: u64, version: u64 },
    Workspace,
    Stashes(Command),
    Tasks,
}

impl Mode {
    fn title(self) -> &'static str {
        match self {
            Self::Commands => commands::entry(Command::Palette).title,
            Self::Bookmarks => commands::entry(Command::Bookmarks).title,
            Self::Document { .. } => commands::entry(Command::DocumentSymbols).title,
            Self::Workspace => commands::entry(Command::WorkspaceSymbols).title,
            Self::Stashes(command) => commands::entry(command).title,
            Self::Tasks => commands::entry(Command::RunTask).title,
        }
    }
}

enum Action {
    Command(Command),
    Symbol(symbols::Symbol),
    Stash(Command, Stash),
    Task(Arc<tasks::File>, String),
}

struct Row {
    title: String,
    detail: String,
    action: Action,
}

impl Row {
    fn symbol(symbol: symbols::Symbol, root: Option<&Path>) -> Self {
        let title = match &symbol.container {
            Some(container) => format!("{} ({container})", symbol.name),
            None => symbol.name.clone(),
        };
        let line = symbol.line.saturating_add(1);
        let detail = match root.and_then(|root| workspace::relative_path(root, &symbol.path)) {
            Some(path) => format!("{}  {path}:{line}", symbol.kind),
            None => format!("{}  Line {line}", symbol.kind),
        };
        Self {
            title,
            detail,
            action: Action::Symbol(symbol),
        }
    }
}

pub(super) struct Picker {
    mode: Mode,
    previous_focus: Option<egui::Id>,
    query: String,
    rows: Vec<Row>,
    lower: Vec<String>,
    /// The first rows are recently used commands, most recent first.
    recent_count: usize,
    matches: Vec<usize>,
    selected: usize,
    reveal_selected: bool,
    deadline: Option<Instant>,
    rx: Option<Receiver<Vec<Row>>>,
    cancel: Arc<AtomicBool>,
}

#[cfg(feature = "tour")]
impl Picker {
    pub(super) fn set_query_for_tour(&mut self, query: &str) {
        self.query = query.into();
        self.rank();
    }
}

impl Drop for Picker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Synonyms stay out of the visible command title and shortcut settings.
fn command_aliases(command: Command) -> &'static [&'static str] {
    use Command::*;
    match command {
        QuickOpen => &["quick open", "file picker", "search files"],
        OpenFile => &["browse files"],
        OpenFolder => &["open project", "open workspace"],
        OpenSettings => &["preferences", "configuration"],
        Find => &["search text"],
        FindInFiles => &["global search", "project search", "replace in files"],
        FormatDocument => &["clean", "prettify", "reformat"],
        SourceControl => &["git", "version control", "changes", "svn"],
        History => &["git log", "commit graph"],
        FileHistory => &["git log file", "revisions"],
        GoToLine => &["jump to line"],
        GoToDefinition => &["jump to definition"],
        SwitchPane => &["switch pane", "switch split"],
        ToggleTerminal => &["shell", "console"],
        Activity => &["messages", "background jobs", "errors"],
        _ => &[],
    }
}

impl Picker {
    fn new(mode: Mode) -> Self {
        Self {
            mode,
            previous_focus: None,
            query: String::new(),
            rows: Vec::new(),
            lower: Vec::new(),
            recent_count: 0,
            matches: Vec::new(),
            selected: 0,
            reveal_selected: false,
            deadline: None,
            rx: None,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    fn set_rows(&mut self, rows: Vec<Row>) {
        if !matches!(self.mode, Mode::Workspace) {
            self.lower = rows.iter().map(|row| row.title.to_lowercase()).collect();
        }
        self.rows = rows;
        self.rank();
    }

    fn rank(&mut self) {
        self.selected = 0;
        self.reveal_selected = true;
        self.matches = if matches!(self.mode, Mode::Workspace) {
            (0..self.rows.len()).collect()
        } else if matches!(self.mode, Mode::Commands) {
            self.rank_commands()
        } else {
            fuzzy_filter(&self.lower, &self.query, symbols::LIMIT, None)
        };
    }

    fn rank_commands(&self) -> Vec<usize> {
        let query = self.query.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        if query.is_empty() {
            return (0..self.rows.len()).collect();
        }
        let mut matches = fuzzy_filter_with_bonus(&self.lower, &query, self.rows.len(), Some(self.recent_count), RECENT_COMMAND_BONUS);
        let mut aliases = Vec::new();
        for (index, row) in self.rows.iter().enumerate() {
            let Action::Command(command) = row.action else { continue };
            if command_aliases(command).iter().any(|alias| alias.starts_with(&query)) {
                aliases.push(index);
            }
        }
        // Preserve the fuzzy scorer's ordering within each tier. Exact titles
        // always win, then exact aliases, title prefixes, and looser matches.
        let mut seen = vec![false; self.rows.len()];
        matches.extend(aliases);
        matches.retain(|&i| !std::mem::replace(&mut seen[i], true));
        matches.sort_by_cached_key(|&i| {
            let Action::Command(command) = self.rows[i].action else {
                unreachable!()
            };
            let title = self.lower[i].trim_end_matches('…');
            let aliases = command_aliases(command);
            if title == query {
                0
            } else if aliases.contains(&query.as_str()) {
                1
            } else if title.starts_with(&query) {
                2
            } else if title.contains(&query) {
                3
            } else if aliases.iter().any(|s| s.starts_with(&query)) {
                4
            } else {
                5
            }
        });
        matches
    }

    fn schedule_workspace_search(&mut self, ctx: &egui::Context) {
        self.cancel.store(true, Ordering::Relaxed);
        self.cancel = Arc::new(AtomicBool::new(false));
        self.rx = None;
        self.set_rows(Vec::new());
        self.deadline = None;
        if !self.query.trim().is_empty() {
            self.deadline = Some(Instant::now() + DEBOUNCE);
            ctx.request_repaint_after(DEBOUNCE);
        }
    }

    fn show(&mut self, ctx: &egui::Context) -> (Option<usize>, bool) {
        let id = egui::Id::unique("navigation_picker");
        let area = egui::Modal::default_area(id).anchor(egui::Align2::CENTER_TOP, [0.0, 60.0]);
        let response = egui::Modal::new(id).area(area).show(ctx, |ui| {
            let width = (ctx.content_rect().width() - 32.0).clamp(160.0, 520.0);
            ui.set_width(width);
            let (up, down, enter) = ui.input_mut(|input| {
                (
                    input.consume_key(Modifiers::NONE, Key::ArrowUp),
                    input.consume_key(Modifiers::NONE, Key::ArrowDown),
                    input.consume_key(Modifiers::NONE, Key::Enter),
                )
            });
            let input = ui.add(
                egui::TextEdit::singleline(&mut self.query)
                    .id_salt(self.mode.title())
                    .hint_text(self.mode.title())
                    .desired_width(f32::INFINITY),
            );
            input.request_focus();
            if input.changed() {
                if matches!(self.mode, Mode::Workspace) {
                    self.schedule_workspace_search(ctx);
                } else {
                    self.rank();
                }
            }
            if self.matches.is_empty() {
                let status = if self.deadline.is_some() || self.rx.is_some() {
                    "Finding symbols…"
                } else if matches!(self.mode, Mode::Commands) {
                    "No matching commands"
                } else if matches!(self.mode, Mode::Tasks) {
                    "No matching tasks"
                } else if matches!(self.mode, Mode::Workspace) && self.query.trim().is_empty() {
                    "Type a symbol name to search the workspace"
                } else {
                    "No matching symbols"
                };
                ui.weak(status);
                return None;
            }

            if up {
                self.selected = self.selected.saturating_sub(1);
            }
            if down {
                self.selected = (self.selected + 1).min(self.matches.len() - 1);
            }
            let mut chosen = enter.then(|| self.matches[self.selected]);
            let row_height = ui.spacing().interact_size.y;
            let step = row_height + ui.spacing().item_spacing.y;
            let reveal = std::mem::take(&mut self.reveal_selected) || up || down;
            egui::ScrollArea::vertical()
                .max_height(320.0)
                .auto_shrink([false, false])
                .show_rows(ui, row_height, self.matches.len(), |ui, range| {
                    if reveal {
                        let y = ui.max_rect().top() + (self.selected as f32 - range.start as f32) * step;
                        let rect = egui::Rect::from_min_size(egui::pos2(ui.min_rect().left(), y), egui::vec2(1.0, row_height));
                        ui.scroll_to_rect_animation(rect, None, egui::style::ScrollAnimation::none());
                    }
                    for i in range {
                        let index = self.matches[i];
                        let row = &self.rows[index];
                        let button = egui::Button::selectable(i == self.selected, &row.title)
                            .shortcut_text(&row.detail)
                            .wrap_mode(egui::TextWrapMode::Truncate);
                        if ui.add_sized([ui.available_width(), row_height], button).clicked() {
                            chosen = Some(index);
                        }
                    }
                });
            chosen
        });
        (response.inner, response.should_close())
    }
}

impl App {
    pub(super) fn shortcuts(&mut self, ctx: &egui::Context) {
        // Settings > Keyboard shortcuts is waiting for keys: they are the new shortcut.
        if self.record_shortcut(ctx) {
            return;
        }
        if self.save_batch_pending()
            || self.confirm.is_some()
            || self.search_replace.confirming()
            || self.deletion.is_some()
            || self.renaming.is_some()
            || self.stash_dialog_open()
            || self.remotes_dialog_open()
        {
            return;
        }
        // Mouse back / forward buttons.
        let (back, forward) = ctx.input(|i| {
            (
                i.pointer.button_pressed(egui::PointerButton::Extra1),
                i.pointer.button_pressed(egui::PointerButton::Extra2),
            )
        });
        if back {
            self.run_command(Command::GoBack);
        }
        if forward {
            self.run_command(Command::GoForward);
        }
        let in_terminal = self.terminals.focused(ctx);
        let mac = ctx.os() == egui::os::OperatingSystem::Mac;
        for command in commands::dispatch_order()
            .iter()
            .filter(|c| c.id != Command::Commit && c.dispatches())
        {
            if command.id == Command::SwitchSourceHeader && !ctx.input(|input| input.key_pressed(Key::O) && self.can_switch_source_header())
            {
                continue;
            }
            // Markdown shortcuts (Ctrl+B, ...) only apply in Markdown files: elsewhere the keys stay free.
            if matches!(command.id, Command::Markdown(_)) && (!self.markdown_active() || self.preview_editing()) {
                continue;
            }
            let pressed = ctx.input_mut(|input| {
                if in_terminal {
                    command.consume_in_terminal(input, mac)
                } else {
                    command.consume(input)
                }
            });
            if pressed {
                self.run_command(command.id);
            }
        }
    }

    pub(super) fn run_command(&mut self, cmd: Command) {
        match cmd {
            Command::Palette | Command::DocumentSymbols | Command::WorkspaceSymbols => self.start_picker(cmd),
            Command::SwitchSourceHeader => self.switch_source_header(),
            Command::OpenFile => self.open_request = Some(super::OpenKind::File),
            Command::OpenFolder => self.request_open_folder(false),
            Command::OpenFolderInNewWindow => self.request_open_folder(true),
            Command::NewWindow => self.new_window(None),
            Command::NewFile => self.new_untitled(),
            Command::NewFolder => self.request_new_entry(None, true),
            Command::Delete => self.delete_active_file(),
            Command::RenameFile => self.rename_active_file(),
            Command::CloseFolder => self.close_folder(false),
            Command::QuickOpen => self.start_quick_open(),
            Command::GoToLine => self.open_goto_line(),
            Command::Find => self.show_find(false),
            Command::Replace => self.show_find(true),
            Command::FindInFiles => {
                let selection = match self.tabs.get(self.active) {
                    Some(Tab::File(doc)) => doc.selected_text(),
                    _ => None,
                };
                self.show_search();
                if let Some(text) = selection {
                    self.search.opts.query = if self.search.opts.regex { regex::escape(&text) } else { text };
                    self.start_search(&self.ctx.clone());
                }
            }
            Command::GoToDefinition => {
                if let Some(Tab::File(doc)) = self.tabs.get(self.active) {
                    self.go_to_definition(doc.cursor, &self.ctx.clone());
                }
            }
            Command::GoBack => self.go_back(),
            Command::GoForward => self.go_forward(),
            Command::FindReferences => self.find_references(),
            Command::RenameSymbol => self.start_rename(),
            Command::CodeActions => self.request_code_actions(),
            Command::SignatureHelp => self.request_signature_help(true),
            Command::ShowCallHierarchy => self.show_call_hierarchy(),
            Command::ToggleHighlight => {
                let term = match self.tabs.get_mut(self.active) {
                    Some(Tab::File(doc)) => doc.ed.highlight_term(&doc.text, doc.version),
                    _ => None,
                };
                match term {
                    Some(term) => crate::editor::highlights::toggle(&mut self.highlights, term),
                    None => self.message = "Highlight: put the caret on a word or select text on one line".into(),
                }
            }
            Command::ClearHighlights => self.highlights.clear(),
            Command::Explorer => {
                self.side = Side::Explorer;
                self.side_open = true;
            }
            Command::ShowNotes => {
                self.side = Side::Notes;
                self.side_open = true;
            }
            Command::ToggleSidebar => self.side_open = !self.side_open,
            Command::ToggleTerminal => self.toggle_terminal(),
            Command::NewTerminal => {
                self.new_terminal();
            }
            Command::CloseTerminal => self.close_terminal(),
            Command::ClearTerminal => self.clear_terminal(),
            Command::MoveTerminal => self.move_current_terminal(),
            Command::RunInTerminal => self.run_in_terminal(),
            Command::RunTask => self.run_task(),
            Command::RunBuildTask => self.run_build_task(),
            Command::RerunTask => self.rerun_task(),
            Command::StopTask => self.stop_task(),
            Command::ConfigureTasks => self.configure_tasks(),
            Command::SourceControl => {
                self.side = Side::Changes;
                self.side_open = true;
            }
            Command::StashChanges => self.prompt_stash_changes(),
            Command::ManageRemotes => self.open_remotes(),
            Command::ShowStashes => self.reveal_stashes(),
            Command::StashEntry(_) | Command::ViewStash => self.start_picker(cmd),
            Command::NextChange
            | Command::PreviousChange
            | Command::StageHunk
            | Command::UnstageHunk
            | Command::RevertHunk
            | Command::StageSelectedLines
            | Command::UnstageSelectedLines
            | Command::RevertSelectedLines => self.hunk_command(cmd),
            Command::History => {
                if self.repository().is_some() {
                    self.open_graph();
                } else {
                    self.message = "No repository history available".into();
                }
            }
            Command::FileHistory => self.active_history(false),
            Command::SelectionHistory => self.active_history(true),
            Command::CopyLineReference => self.copy_line_reference(),
            Command::MarkdownPreview => self.open_markdown_preview(self.active),
            Command::NewNote => self.new_note(),
            Command::CopyForJira => self.copy_for_jira(false),
            Command::CopyForJiraReset => {
                self.jira_steps = None;
                self.message = "Copy for Jira starts over: the next copy is the text with the first image".into();
            }
            Command::CopyJiraMarkup => self.copy_for_jira(true),
            Command::CopyNoteImages => self.copy_note_images(),
            Command::Markdown(action) => self.markdown_format(action),
            Command::InsertImage => self.request_insert_image(),
            Command::RevealInFileManager => match self.active_path().map(Path::to_owned) {
                Some(path) if path.exists() => self.reveal_in_file_manager(&path),
                _ => self.message = "Save the file first: it isn't on disk yet".into(),
            },
            Command::SelectForComparison => {
                if let Some(path) = self.active_path().map(Path::to_owned) {
                    self.select_for_compare(path);
                }
            }
            Command::CompareWithSelected => {
                if let Some(path) = self.active_path().map(Path::to_owned) {
                    self.compare_with_selected(path);
                }
            }
            Command::Refresh => {
                self.invalidate_tree(|_| true);
                self.refresh_vcs();
                self.refresh_history();
            }
            Command::Commit => {
                if self.can_commit() {
                    let draft = self.commit_msg.clone();
                    let amend = self.vcs.is_some_and(|vcs| vcs.has_index()) && self.amend;
                    let message = draft.trim().to_string();
                    self.spawn_vcs(VcsOperation::Commit(draft, amend), move |vcs, repo| {
                        vcs.commit(repo, &message, amend)
                    });
                }
            }
            Command::Save => self.save_active(),
            Command::SaveAll => self.save_all(None),
            Command::ReopenWithEncoding(encoding) => {
                let index = self.focused_document_index();
                self.reopen_with_encoding(index, encoding);
            }
            Command::SaveWithEncoding(encoding) => {
                let index = self.focused_document_index();
                self.save_with_encoding(index, encoding);
            }
            Command::ChangeLineEndings(crlf) => {
                let index = self.focused_document_index();
                self.change_line_endings(index, crlf);
            }
            Command::SaveAs => {
                let index = self.focused_document_index();
                self.request_save_as(index);
            }
            Command::FormatDocument => self.format_document(self.focused_document_index()),
            Command::CSettings => self.open_c_settings(),
            Command::OpenSettings => self.open_settings(),
            Command::GenerateCompileDatabase => self.plan_compile_database(),
            Command::Activity => self.activity.open = !self.activity.open,
            Command::SwitchPane => self.switch_pane(),
            Command::SplitEditor => {
                if self.preview.take().is_some() {
                    return;
                }
                if self.split.is_some() {
                    self.close_split();
                } else if matches!(self.tabs.get(self.active), Some(Tab::File(_))) {
                    self.show_in_split(self.active);
                }
            }
            Command::CloseTab => self.close_tab(self.active, false),
            Command::CloseAllTabs => self.close_unpinned_tabs((0..self.tabs.len()).collect()),
            Command::ToggleTheme => {
                let preference = match self.ctx.theme() {
                    egui::Theme::Dark => egui::ThemePreference::Light,
                    egui::Theme::Light => egui::ThemePreference::Dark,
                };
                self.set_theme_preference(preference);
            }

            Command::TabSize(n) => self.set_tab_size(n),
            Command::Editor(action) => {
                let index = self.split.filter(|_| self.split_focused).unwrap_or(self.active);
                let same = self.split_focused && self.split == Some(self.active);
                if let Some(Tab::File(doc)) = self.tabs.get_mut(index) {
                    if same {
                        doc.swap_view();
                    }
                    if doc.ed.run(&mut doc.text, &mut doc.version, action) {
                        doc.edited_at = Some(Instant::now());
                    }
                    if same {
                        doc.swap_view();
                    }
                } else {
                    self.message = "Open a file first".into();
                }
            }
            Command::AffixLines => self.open_affix(),
            Command::Bookmarks => self.start_picker(Command::Bookmarks),
            Command::ToggleStickyKind(kind) => {
                self.settings.sticky_shown.toggle(kind);
                self.save_settings(&self.ctx.clone());
            }
            Command::ToggleSetting(setting) => {
                let value = setting.value(&mut self.settings);
                *value = !*value;
                self.save_settings(&self.ctx.clone());
                match setting {
                    commands::Setting::ColorWindow => self.settings.themes.apply(&self.ctx, self.settings.color_window),
                    commands::Setting::DiffIgnoreEol => self.refresh_diff(),
                    _ => {}
                }
            }
        }
    }

    pub(super) fn can_commit(&self) -> bool {
        self.repo.is_some()
            && self.repo_rx.is_none()
            && self.bg_task.is_none()
            && !self.commit_msg.trim().is_empty()
            && self
                .vcs
                .is_some_and(|vcs| !vcs.has_index() || !self.status.staged.is_empty() || self.amend)
    }

    fn start_picker(&mut self, cmd: Command) {
        if self.confirm.is_some() || self.install_prompt.is_some() || self.open_folder.is_some() || self.open_folder_choice.is_some() {
            return;
        }
        let picker = match cmd {
            Command::Palette => {
                let mut picker = Picker::new(Mode::Commands);
                let mut entries: Vec<_> = COMMANDS
                    .iter()
                    .filter(|entry| !entry.id.git_only() || self.vcs == Some(Vcs::Git))
                    .filter(|entry| {
                        self.vcs != Some(crate::vcs::Vcs::Svn)
                            || !matches!(
                                entry.id,
                                Command::StageHunk | Command::UnstageHunk | Command::StageSelectedLines | Command::UnstageSelectedLines
                            )
                    })
                    .collect();
                // Stable: the others keep their order.
                let recent = |title: &str| self.recent_commands.position(title);
                let markdown = self.markdown_active();
                let in_diff = matches!(self.tabs.get(self.active), Some(Tab::Diff(_)));
                entries.sort_by_key(|entry| {
                    let relevant = match entry.id {
                        Command::Markdown(_) | Command::MarkdownPreview | Command::InsertImage => markdown,
                        Command::NextChange | Command::PreviousChange | Command::StageHunk | Command::RevertHunk => in_diff,
                        Command::SwitchPane => self.split.is_some(),
                        Command::OpenFile | Command::OpenFolder | Command::NewFile => self.tabs.is_empty(),
                        _ => false,
                    };
                    (recent(entry.title).unwrap_or(usize::MAX), !relevant)
                });
                picker.recent_count = entries.iter().take_while(|entry| recent(entry.title).is_some()).count();
                picker.set_rows(
                    entries
                        .into_iter()
                        .map(|entry| Row {
                            title: entry.title.to_owned(),
                            detail: entry.shortcut_text(&self.ctx),
                            action: Action::Command(entry.id),
                        })
                        .collect(),
                );
                picker
            }
            Command::Bookmarks => {
                let mut picker = Picker::new(Mode::Bookmarks);
                let root = self.root.clone();
                let mut rows = Vec::new();
                for tab in &mut self.tabs {
                    let Tab::File(doc) = tab else { continue };
                    let path = doc.path.clone();
                    let shown = root
                        .as_deref()
                        .and_then(|root| workspace::relative_path(root, &path))
                        .unwrap_or_else(|| path.display().to_string());
                    for line in doc.ed.bookmark_lines(&doc.text, doc.version) {
                        let ix = doc.ed.index(&doc.text, doc.version);
                        let text = doc.text[ix.line_range(&doc.text, line)].trim().to_string();
                        rows.push(Row {
                            title: if text.is_empty() { format!("Line {}", line + 1) } else { text },
                            detail: format!("{shown}:{}", line + 1),
                            action: Action::Symbol(symbols::Symbol {
                                name: String::new(),
                                kind: "bookmark".into(),
                                detail: None,
                                container: None,
                                path: path.clone(),
                                line,
                                cols: (0..0).into(),
                                lines: line..=line,
                                children: Vec::new(),
                            }),
                        });
                    }
                }
                if rows.is_empty() {
                    self.message = format!(
                        "No bookmarks: add one with {}",
                        commands::entry(Command::Editor(crate::editor::Action::ToggleBookmark)).shortcut_text(&self.ctx)
                    );
                    return;
                }
                picker.set_rows(rows);
                picker
            }
            Command::DocumentSymbols => {
                let Some(Tab::File(doc)) = self.tabs.get(self.active) else {
                    self.message = "Open a file to go to a symbol in it".into();
                    return;
                };
                let mut picker = Picker::new(Mode::Document {
                    id: doc.id,
                    version: doc.version,
                });
                let (path, text, revision) = (doc.path.clone(), doc.text.clone(), (doc.id, doc.version));
                let client = self.document_symbol_client(doc).cloned();
                let root = self.root.clone();
                let ignored = self.ignored.clone();
                let cache = self.symbol_snapshot();
                picker.rx = Some(background(&self.ctx, move || {
                    let project = root.as_deref().map(|root| (root, ignored.as_slice()));
                    symbols::flatten(symbols::document(&path, &text, revision, client, project, cache.as_deref()))
                        .into_iter()
                        .map(|symbol| Row::symbol(symbol, None))
                        .collect()
                }));
                picker
            }
            Command::WorkspaceSymbols => {
                if self.root.is_none() {
                    self.message = "Open a folder to go to a workspace symbol".into();
                    return;
                }
                Picker::new(Mode::Workspace)
            }
            Command::StashEntry(_) | Command::ViewStash if self.vcs == Some(Vcs::Git) => {
                if self.stash.entries.is_empty() {
                    self.message = "No stashes to select".into();
                    return;
                }
                let mut picker = Picker::new(Mode::Stashes(cmd));
                picker.set_rows(
                    self.stash
                        .entries
                        .iter()
                        .map(|stash| Row {
                            title: stash.title(),
                            detail: stash.commit.date.clone(),
                            action: Action::Stash(cmd, stash.clone()),
                        })
                        .collect(),
                );
                picker
            }
            _ => return,
        };
        self.show_picker(picker);
    }

    /// Choose among `order` (indices into the file's tasks).
    pub(super) fn pick_task(&mut self, file: Arc<tasks::File>, order: Vec<usize>) {
        let mut picker = Picker::new(Mode::Tasks);
        picker.set_rows(
            order
                .into_iter()
                .map(|i| {
                    let task = &file.tasks[i];
                    Row {
                        title: task.label.clone(),
                        detail: task.detail.clone().unwrap_or_else(|| task.source.to_owned()),
                        action: Action::Task(file.clone(), task.label.clone()),
                    }
                })
                .collect(),
        );
        self.show_picker(picker);
    }

    fn show_picker(&mut self, mut picker: Picker) {
        picker.previous_focus = match &self.picker {
            Some(previous) => previous.previous_focus,
            None => self.ctx.memory(|memory| memory.focused()),
        };
        self.quick_open = None;
        self.picker = Some(picker);
        self.ctx.request_repaint();
    }

    pub(super) fn clear_stash_picker(&mut self) {
        if self
            .picker
            .as_ref()
            .is_some_and(|picker| matches!(picker.mode, Mode::Commands | Mode::Stashes(_)))
        {
            self.picker = None;
        }
    }

    pub(super) fn refresh_workspace_symbols(&mut self) {
        if let Some(picker) = &mut self.picker
            && matches!(picker.mode, Mode::Workspace)
        {
            picker.schedule_workspace_search(&self.ctx);
        }
    }

    pub(super) fn poll_picker(&mut self) {
        let cache = self.symbol_snapshot();
        let project_vcs = self.project_vcs();
        let Some(picker) = &mut self.picker else { return };
        if let Some(rows) = receive(&mut picker.rx) {
            picker.set_rows(rows);
        }
        let Some(deadline) = picker.deadline else { return };
        if let Some(delay) = deadline.checked_duration_since(Instant::now()) {
            self.ctx.request_repaint_after(delay);
            return;
        }
        picker.deadline = None;
        let Some(root) = self.root.clone() else { return };
        let mut clients: Vec<_> = self.lsp.clients().cloned().collect();
        clients.sort_by_key(|client| client.name);
        let (query, cancel, vcs, ignored) = (
            picker.query.trim().to_owned(),
            picker.cancel.clone(),
            project_vcs,
            self.ignored.clone(),
        );
        picker.rx = Some(background(&self.ctx, move || {
            symbols::project(&root, &ignored, clients, &query, &cancel, cache.as_deref(), || {
                project_files(&root, vcs, &ignored)
            })
            .into_iter()
            .map(|symbol| Row::symbol(symbol, Some(&root)))
            .collect()
        }));
    }

    pub(super) fn picker_dialog(&mut self, ctx: &egui::Context) {
        let Some(picker) = &mut self.picker else { return };
        let (chosen, close) = picker.show(ctx);
        if !close && chosen.is_none() {
            return;
        }
        let mut picker = self.picker.take().unwrap();
        if let Some(focus) = picker.previous_focus {
            ctx.memory_mut(|memory| memory.request_focus(focus));
        }
        if !close && let Some(index) = chosen {
            match picker.rows.swap_remove(index).action {
                Action::Command(cmd) => {
                    self.recent_commands.record(cmd);
                    self.run_command(cmd);
                }
                Action::Symbol(symbol) => self.reveal_symbol(picker.mode, symbol),
                Action::Stash(command, stash) => self.select_stash(command, stash),
                Action::Task(file, label) => self.prepare_task(file, label),
            }
        }
    }

    fn reveal_symbol(&mut self, mode: Mode, symbol: symbols::Symbol) {
        if self.path_is_ignored(&symbol.path) {
            return;
        }
        if let Mode::Document { id, version } = mode {
            if let Some(Tab::File(doc)) = self.tabs.get_mut(self.active)
                && doc.id == id
                && doc.version == version
            {
                let from = (doc.path.clone(), doc.cursor);
                doc.goto = Some(symbols::selection(&doc.text, symbol.line, symbol.cols));
                self.push_nav(from);
            } else {
                self.message = "File changed while finding symbols".into();
            }
        } else {
            let from = match self.tabs.get(self.active) {
                Some(Tab::File(doc)) => Some((doc.path.clone(), doc.cursor)),
                _ => None,
            };
            self.open_at(&symbol.path, symbol.line, symbol.cols);
            if let Some(from) = from
                && matches!(self.tabs.get(self.active), Some(Tab::File(doc)) if doc.path == symbol.path)
            {
                self.push_nav(from);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_switch_preserves_active_tab_and_targets_the_other_editor() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let (writer, worker) = crate::settings::SettingsWriter::start();
        let startup = crate::session::Startup {
            root: None,
            file: None,
            restore: false,
            window: Default::default(),
        };
        let mut app = App::new(&cc, startup, Default::default(), writer, None);
        app.new_untitled();
        app.new_untitled();
        app.show_in_split(0);
        app.run_command(Command::SwitchPane);
        assert_eq!(app.active, 1);
        assert_eq!(app.focused_document_index(), 0);
        assert!(matches!(&app.tabs[0], Tab::File(doc) if doc.focus_pane == Some(1)));
        app.run_command(Command::SwitchPane);
        assert_eq!(app.focused_document_index(), 1);
        app.show_in_split(1);
        app.run_command(Command::SwitchPane);
        assert!(app.split_focused);
        assert!(matches!(&app.tabs[1], Tab::File(doc) if doc.focus_pane == Some(1)));
        drop(app);
        worker.join().unwrap();
    }

    #[test]
    fn palette_lists_recently_used_commands_first() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let (writer, worker) = crate::settings::SettingsWriter::start();
        let startup = crate::session::Startup {
            root: None,
            file: None,
            restore: false,
            window: Default::default(),
        };
        let mut app = App::new(&cc, startup, Default::default(), writer, None);
        let titles = |app: &mut App, query: &str| -> Vec<String> {
            app.start_picker(Command::Palette);
            let picker = app.picker.as_mut().unwrap();
            picker.query = query.into();
            picker.rank();
            picker.matches.iter().map(|&i| picker.rows[i].title.clone()).collect()
        };
        let choose = |app: &mut App, command: Command| {
            app.start_picker(Command::Palette);
            app.picker.as_mut().unwrap().query = commands::entry(command).title.into();
            app.picker.as_mut().unwrap().rank();
            let events = vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }];
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| app.picker_dialog(ui.ctx()),
            );
            output.textures_delta.clear();
            assert!(app.picker.is_none());
        };
        for (query, expected) in [
            ("preferences", Command::OpenSettings),
            ("quick open", Command::QuickOpen),
            ("replace in files", Command::FindInFiles),
            ("messages", Command::Activity),
        ] {
            let found = titles(&mut app, query);
            assert_eq!(found[0], commands::entry(expected).title);
            assert_eq!(found.iter().filter(|t| **t == found[0]).count(), 1);
        }
        let before = titles(&mut app, "");
        let (explorer, sidebar) = (
            commands::entry(Command::Explorer).title,
            commands::entry(Command::ToggleSidebar).title,
        );
        choose(&mut app, Command::Explorer);
        choose(&mut app, Command::ToggleSidebar);

        let after = titles(&mut app, "");
        assert_eq!(after[..2], [sidebar, explorer]);
        // Nothing is lost, and the others keep their order.
        let others: Vec<_> = before.iter().filter(|t| *t != explorer && *t != sidebar).collect();
        assert_eq!(after[2..].iter().collect::<Vec<_>>(), others);

        // Recent commands lead equally good matches, but not a better one.
        assert_eq!(titles(&mut app, &sidebar[..3])[0], sidebar);
        let find = commands::entry(Command::Find).title;
        assert_eq!(titles(&mut app, find)[0], find);
        drop(app);
        worker.join().unwrap();
    }
}
