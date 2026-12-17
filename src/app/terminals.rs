//! Terminals, shells and running tasks: in the panel below the editor, or each in a tab
//! among the files.

use super::file_open::drop_hint;
use super::{App, Confirm, Tab, all_project_files, background};
use crate::icons as ic;
use crate::terminal::links::Link;
use crate::terminal::{Launch, Terminal, resolve_path, view};
use crate::workspace;
use eframe::egui::{self, RichText};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

/// A shell that ends sooner failed to start: keep its tab, or the reason would flash by.
const SHORT_LIVED: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(super) struct Terminals {
    /// Whether the bottom panel is shown.
    pub(super) open: bool,
    /// Those in the panel and those in a tab of the editor ([`TerminalTab::full`]).
    pub(super) tabs: Vec<TerminalTab>,
    /// The one the panel shows.
    active: u64,
    /// The one used last, which commands are for when both the panel and the editor show one.
    last: u64,
    next_id: u64,
    /// Give this terminal the keyboard when it is drawn next.
    take_focus: Option<u64>,
    /// Where the keyboard goes back to when the panel closes.
    previous_focus: Option<egui::Id>,
    /// A clicked file that is being looked for in the project.
    finding: Option<Finding>,
    /// Where terminals were drawn in the last frame.
    areas: Vec<(u64, egui::Rect)>,
}

/// An Explorer row that is being dragged.
pub(super) struct FileDrag(pub(super) PathBuf);

struct Finding {
    root: PathBuf,
    path: String,
    line: usize,
    col: usize,
    found: Receiver<Vec<String>>,
}

pub(super) struct TerminalTab {
    pub(super) id: u64,
    pub(super) name: String,
    /// Label of the task it runs; `None`: a shell.
    pub(super) task: Option<String>,
    pub(super) term: Terminal,
    started: Instant,
    /// In a tab of the editor (there is a [`Tab::Terminal`] with its id), not in the panel.
    full: bool,
}

fn widget_id(tab: u64) -> egui::Id {
    egui::Id::unique(("terminal", tab))
}

impl Terminals {
    pub(super) fn get(&self, id: u64) -> Option<&TerminalTab> {
        self.tabs.iter().find(|tab| tab.id == id)
    }

    fn get_mut(&mut self, id: u64) -> Option<&mut TerminalTab> {
        self.tabs.iter_mut().find(|tab| tab.id == id)
    }

    fn in_panel(&self) -> impl Iterator<Item = &TerminalTab> {
        self.tabs.iter().filter(|tab| !tab.full)
    }

    /// The terminal in the panel that its tabs have selected.
    pub(super) fn active(&self) -> Option<&TerminalTab> {
        self.in_panel().find(|tab| tab.id == self.active)
    }

    /// Whether a terminal, in the panel or a tab, has the keyboard.
    pub(super) fn focused(&self, ctx: &egui::Context) -> bool {
        let focus = ctx.memory(|m| m.focused());
        focus.is_some() && (self.panel_focused(ctx) || self.tabs.iter().any(|tab| tab.full && focus == Some(widget_id(tab.id))))
    }

    fn panel_focused(&self, ctx: &egui::Context) -> bool {
        self.open && self.active().is_some_and(|tab| ctx.memory(|m| m.has_focus(widget_id(tab.id))))
    }

    /// Add a tab, or put it in the place of `replace` (a task that runs again).
    pub(super) fn add(&mut self, name: String, task: Option<String>, term: Terminal, replace: Option<u64>) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        let mut tab = TerminalTab {
            id,
            name,
            task,
            term,
            started: Instant::now(),
            full: false,
        };
        match replace.and_then(|old| self.get_mut(old)) {
            Some(old) => {
                tab.full = old.full;
                let old = std::mem::replace(old, tab).id;
                if self.active == old {
                    self.active = id;
                }
            }
            None => {
                self.tabs.push(tab);
                if self.active().is_none() {
                    self.active = id;
                }
            }
        }
        id
    }

    /// Show terminal `id` of the panel, with the keyboard if `focus`.
    fn reveal(&mut self, ctx: &egui::Context, id: u64, focus: bool) {
        self.active = id;
        self.last = id;
        self.open = true;
        if focus {
            if !self.panel_focused(ctx) {
                self.previous_focus = ctx.memory(|m| m.focused());
            }
            self.take_focus = Some(id);
        }
    }

    fn hide(&mut self, ctx: &egui::Context) {
        let focused = self.panel_focused(ctx);
        self.open = false;
        if focused && let Some(id) = self.previous_focus.take() {
            ctx.memory_mut(|m| m.request_focus(id));
        }
    }

    /// Before terminal `id` goes away from the panel: select the one next to it, or hide the
    /// panel when it was the only one.
    fn leave_panel(&mut self, ctx: &egui::Context, id: u64) {
        let ids: Vec<u64> = self.in_panel().map(|tab| tab.id).collect();
        let Some(i) = ids.iter().position(|&other| other == id) else {
            return;
        };
        if ids.len() == 1 {
            self.hide(ctx);
        } else if self.active == id {
            let focused = self.panel_focused(ctx);
            self.active = *ids.get(i + 1).unwrap_or(&ids[i.saturating_sub(1)]);
            if focused {
                self.take_focus = Some(self.active);
            }
        }
    }

    fn close(&mut self, ctx: &egui::Context, id: u64) {
        self.leave_panel(ctx, id);
        self.tabs.retain(|tab| tab.id != id);
    }

    /// Where dropped files go to a terminal: those drawn, unless their program has ended.
    pub(super) fn drop_areas(&self) -> impl Iterator<Item = (u64, egui::Rect)> {
        self.areas
            .iter()
            .copied()
            .filter(|(id, _)| self.get(*id).is_some_and(|tab| tab.term.running()))
    }

    /// The terminal files are dropped on with the pointer at `at`; the one with the keyboard
    /// if that isn't known.
    pub(super) fn drop_target(&self, ctx: &egui::Context, at: Option<egui::Pos2>) -> Option<(u64, egui::Rect)> {
        self.drop_areas().find(|(id, area)| match at {
            Some(at) => area.contains(at),
            None => ctx.memory(|m| m.has_focus(widget_id(*id))),
        })
    }
}

impl App {
    pub(super) fn new_terminal(&mut self) -> Option<u64> {
        let cwd = self.root.clone().or_else(dirs::home_dir).unwrap_or_else(|| PathBuf::from("."));
        let launch = Launch {
            command: cfg!(windows).then(windows_shell),
            cwd,
            ..Default::default()
        };
        match Terminal::start(&self.ctx, launch) {
            Ok(term) => {
                let id = self.terminals.add(shell_name(), None, term, None);
                self.reveal_terminal(id, true);
                Some(id)
            }
            Err(err) => {
                self.message = format!("Terminal: {err}");
                None
            }
        }
    }

    /// The terminal the editor's active tab is.
    fn shown_terminal(&self) -> Option<u64> {
        match self.tabs.get(self.active) {
            Some(Tab::Terminal(id)) => Some(*id),
            _ => None,
        }
    }

    /// The terminal commands are for: the one used last of those shown.
    pub(super) fn current_terminal(&self) -> Option<&TerminalTab> {
        let panel = self.terminals.active();
        let Some(shown) = self.shown_terminal().and_then(|id| self.terminals.get(id)) else {
            return panel;
        };
        panel
            .filter(|tab| self.terminals.open && tab.id == self.terminals.last)
            .or(Some(shown))
    }

    /// Show terminal `id` where it is, with the keyboard if `focus`.
    pub(super) fn reveal_terminal(&mut self, id: u64, focus: bool) {
        match self.terminals.get(id) {
            None => {}
            Some(tab) if !tab.full => self.terminals.reveal(&self.ctx, id, focus),
            Some(_) => {
                let Some(i) = self.tabs.iter().position(|tab| matches!(tab, Tab::Terminal(t) if *t == id)) else {
                    return;
                };
                self.unfocus_pending_opens();
                self.activate_tab(i);
                self.split_focused = false;
                self.terminals.last = id;
                if focus {
                    self.terminals.take_focus = Some(id);
                }
            }
        }
    }

    /// The terminal goes from the panel to a tab of the editor, or back.
    pub(super) fn move_terminal(&mut self, id: u64) {
        let Some(full) = self.terminals.get(id).map(|tab| tab.full) else {
            return;
        };
        if !full {
            self.terminals.leave_panel(&self.ctx, id);
            self.tabs.push(Tab::Terminal(id));
        }
        if let Some(tab) = self.terminals.get_mut(id) {
            tab.full = !full;
        }
        if full && let Some(i) = self.tabs.iter().position(|tab| matches!(tab, Tab::Terminal(t) if *t == id)) {
            self.remove_tabs(&[i]);
        }
        self.reveal_terminal(id, true);
    }

    /// The keyboard goes to the active tab's terminal, if it is one.
    pub(super) fn focus_shown_terminal(&mut self) {
        if let Some(id) = self.shown_terminal() {
            self.terminals.last = id;
            self.terminals.take_focus = Some(id);
        }
    }

    pub(super) fn move_current_terminal(&mut self) {
        match self.current_terminal().map(|tab| tab.id) {
            Some(id) => self.move_terminal(id),
            None => self.message = "No terminal is open".into(),
        }
    }

    /// End a terminal without asking.
    pub(super) fn end_terminal(&mut self, id: u64) {
        self.terminals.close(&self.ctx, id);
        self.sync_terminal_tabs();
    }

    /// Remove the editor tabs of terminals that are gone, and return terminals to the panel
    /// whose tabs are (another folder was opened).
    fn sync_terminal_tabs(&mut self) {
        // That question is about tabs by their position.
        if !matches!(self.confirm, Some(Confirm::CloseTabs(_))) {
            let gone: Vec<usize> = (0..self.tabs.len())
                .filter(|&i| matches!(&self.tabs[i], Tab::Terminal(id) if self.terminals.get(*id).is_none()))
                .collect();
            if !gone.is_empty() {
                self.remove_tabs(&gone);
            }
        }
        for tab in self.terminals.tabs.iter_mut().filter(|tab| tab.full) {
            if !self.tabs.iter().any(|t| matches!(t, Tab::Terminal(id) if *id == tab.id)) {
                tab.full = false;
                self.terminals.active = tab.id;
                self.terminals.open = true;
            }
        }
    }

    /// Paste the paths in terminal `id`, and type on there.
    pub(super) fn drop_in_terminal(&mut self, id: u64, paths: &[PathBuf]) {
        let Some(tab) = self.terminals.get(id) else { return };
        for path in paths {
            // One paste each: opencode and Claude Code attach an image when that is all of it.
            let path = quote_path(&workspace::plain_path(path).to_string_lossy(), cfg!(windows));
            tab.term.paste(&format!("{path} "));
        }
        self.reveal_terminal(id, true);
    }

    /// Explorer rows dragged to the terminal.
    pub(super) fn explorer_drops(&mut self, ctx: &egui::Context) {
        if !egui::DragAndDrop::has_payload_of_type::<FileDrag>(ctx) {
            return;
        }
        let Some(at) = ctx.pointer_interact_pos() else { return };
        let Some((id, area)) = self.terminals.drop_target(ctx, Some(at)) else {
            return;
        };
        if !ctx.input(|i| i.pointer.any_released()) {
            drop_hint(ctx, area, "Drop to paste the path");
        } else if let Some(dragged) = egui::DragAndDrop::take_payload::<FileDrag>(ctx) {
            self.drop_in_terminal(id, std::slice::from_ref(&dragged.0));
        }
    }

    #[cfg(feature = "tour")]
    pub(super) fn terminal_for_tour(&mut self, command: &str) {
        self.new_terminal();
        if let Some(tab) = self.terminals.tabs.last_mut() {
            tab.term.run_line(command.to_owned());
        }
    }

    /// The panel. Hidden: show it (with a first shell) and type there. Shown: go to it, then
    /// hide it.
    pub(super) fn toggle_terminal(&mut self) {
        if self.terminals.panel_focused(&self.ctx) {
            self.terminals.hide(&self.ctx);
        } else if let Some(id) = self.terminals.active().map(|tab| tab.id) {
            self.reveal_terminal(id, true);
        } else {
            self.new_terminal();
        }
    }

    /// The activity bar's button: clicking it takes the keyboard away from the terminal, so it
    /// shows or hides whatever has the focus.
    pub(super) fn toggle_terminal_panel(&mut self) {
        if self.terminals.open {
            self.terminals.hide(&self.ctx);
        } else {
            self.toggle_terminal();
        }
    }

    pub(super) fn close_terminal(&mut self) {
        if let Some(id) = self.current_terminal().map(|tab| tab.id) {
            self.request_close_terminal(id);
        }
    }

    /// Close a terminal, but ask first while a command or its task runs in it.
    pub(super) fn request_close_terminal(&mut self, id: u64) {
        match self.terminals.get(id).and_then(TerminalTab::busy) {
            Some(program) => {
                // Keys go to the dialog, not to the program.
                self.ctx.memory_mut(|m| m.surrender_focus(widget_id(id)));
                self.confirm = Some(Confirm::CloseTerminal(id, program));
            }
            None => self.end_terminal(id),
        }
    }

    pub(super) fn clear_terminal(&mut self) {
        if let Some(tab) = self.current_terminal() {
            tab.term.clear();
        }
    }

    /// Run the selected text, or the caret's line, in the panel's shell: one in a tab would
    /// take the place of the file.
    pub(super) fn run_in_terminal(&mut self) {
        let Some(Tab::File(doc)) = self.tabs.get_mut(self.active) else {
            self.message = "Open a file to run a line of it in the terminal".into();
            return;
        };
        let ix = doc.ed.index(&doc.text, doc.version);
        let at = |c: usize| ix.char_to_byte(&doc.text, c);
        let (a, b) = (at(doc.cursor.min(doc.anchor)), at(doc.cursor.max(doc.anchor)));
        let range = if a == b { ix.line_range(&doc.text, ix.line_col(a).0) } else { a..b };
        let text = doc.text[range].trim_end_matches(['\r', '\n']).to_owned();
        if text.trim().is_empty() {
            return;
        }
        let usable = |tab: &&TerminalTab| !tab.full && tab.task.is_none() && tab.term.running();
        let shell = self
            .terminals
            .active()
            .filter(usable)
            .or_else(|| self.terminals.tabs.iter().rev().find(usable))
            .map(|tab| tab.id);
        let Some(id) = shell.or_else(|| self.new_terminal()) else { return };
        // The editor keeps the keyboard, to send the next line.
        self.terminals.take_focus = None;
        self.reveal_terminal(id, false);
        if let Some(tab) = self.terminals.get_mut(id) {
            tab.term.run_line(text);
        }
    }

    /// Open a file printed in terminal `id`: from the folder its shell is in, the one it
    /// started in or the project's, else whichever project file has that name or path end.
    pub(super) fn open_terminal_file(&mut self, id: u64, path: String, line: usize, col: usize) {
        let Some(tab) = self.terminals.get(id) else { return };
        let now = tab.term.current_dir();
        let dirs = [now.as_deref(), Some(tab.term.cwd.as_path()), self.root.as_deref()];
        if let Some(file) = resolve_path(&path, dirs.into_iter().flatten()) {
            self.open_at(&file, line, col..col);
            return;
        }
        let Some(root) = self
            .root
            .clone()
            .filter(|_| !path.starts_with('~') && !Path::new(&path).is_absolute())
        else {
            self.message = format!("No file {path}");
            return;
        };
        let (vcs, ignored) = (self.project_vcs(), self.ignored.clone());
        let (dir, wanted) = (root.clone(), path.clone());
        let found = background(&self.ctx, move || {
            files_ending_with(all_project_files(&dir, vcs, &ignored), &wanted)
        });
        self.terminals.finding = Some(Finding {
            root,
            path,
            line,
            col,
            found,
        });
    }

    fn poll_terminal_file(&mut self) {
        let Some(finding) = self.terminals.finding.take() else { return };
        let files = match finding.found.try_recv() {
            Ok(files) => files,
            Err(TryRecvError::Empty) => {
                self.terminals.finding = Some(finding);
                return;
            }
            Err(TryRecvError::Disconnected) => return,
        };
        let Finding { root, path, line, col, .. } = finding;
        if self.root.as_ref() != Some(&root) {
            return;
        }
        match files.as_slice() {
            [] => self.message = format!("No file {path} in the project"),
            [file] => self.open_at(&root.join(file), line, col..col),
            _ => {
                // Several: let the user choose.
                self.start_quick_open();
                if let Some(quick_open) = &mut self.quick_open {
                    quick_open.query = format!("{}:{}:{}", path_end(&path), line + 1, col + 1);
                }
            }
        }
    }

    pub(super) fn poll_terminals(&mut self) {
        self.poll_terminal_file();
        self.sync_terminal_tabs();
        if self.terminals.tabs.is_empty() {
            return;
        }
        let dark = self.ctx.global_style().visuals.dark_mode;
        let colors = view::Colors::new(self.settings.themes.active(dark), dark);
        let mut finished = Vec::new();
        let in_tab = self.shown_terminal();
        let in_panel = self.terminals.active().map(|tab| tab.id).filter(|_| self.terminals.open);
        // One that isn't shown after all must not take the keyboard later.
        self.terminals.take_focus = self.terminals.take_focus.filter(|id| [in_tab, in_panel].contains(&Some(*id)));
        for tab in &mut self.terminals.tabs {
            tab.term.set_visible([in_tab, in_panel].contains(&Some(tab.id)));
            if tab.term.poll(&colors) {
                if tab.task.is_none() && tab.started.elapsed() > SHORT_LIVED {
                    finished.push(tab.id);
                } else {
                    let how = match tab.term.exit_code() {
                        Some(Some(0)) => "\x1b[32mFinished\x1b[0m".to_owned(),
                        Some(Some(code)) => format!("\x1b[31mExited with code {code}\x1b[0m"),
                        _ => "\x1b[33mStopped\x1b[0m".to_owned(),
                    };
                    tab.term.print(&format!("\r\n{how}\r\n"));
                }
            }
        }
        for id in finished {
            self.end_terminal(id);
        }
    }

    pub(super) fn terminal_panel(&mut self, ui: &mut egui::Ui) {
        self.terminals.areas.clear();
        let Some(id) = self.terminals.active().map(|tab| tab.id).filter(|_| self.terminals.open) else {
            return;
        };
        let max = (ui.available_height() - 80.0).max(90.0);
        let mut action = None;
        let panel = egui::Panel::bottom("terminal")
            .resizable(true)
            .default_size(260.0)
            .size_range(90.0..=max)
            .show(ui, |ui| {
                action = header(ui, &self.terminals);
                self.terminal_screen(ui, id);
            });
        self.terminals.areas.push((id, panel.response.rect));
        if let Some(action) = action {
            self.terminal_action(action);
        }
    }

    /// The editor area while its active tab is terminal `id`.
    pub(super) fn terminal_tab(&mut self, ui: &mut egui::Ui, id: u64) {
        let area = ui.available_rect_before_wrap();
        let Some(tab) = self.terminals.get(id) else { return };
        let mut action = None;
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                action = controls(ui, tab);
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(RichText::new(tab.title()).weak()).truncate());
                });
            });
        });
        self.terminal_screen(ui, id);
        self.terminals.areas.push((id, area));
        if let Some(action) = action {
            self.terminal_action(action);
        }
    }

    /// Terminal `id` in the rest of `ui`.
    fn terminal_screen(&mut self, ui: &mut egui::Ui, id: u64) {
        let dark = ui.visuals().dark_mode;
        let colors = view::Colors::new(self.settings.themes.active(dark), dark);
        let take_focus = self.terminals.take_focus.take_if(|wanted| *wanted == id).is_some();
        let Some(tab) = self.terminals.get_mut(id) else { return };
        let out = view::show(ui, &mut tab.term, widget_id(id), &colors, take_focus);
        if out.focused {
            self.terminals.last = id;
        }
        match out.open {
            Some(Link::Url(url)) => ui.ctx().open_url(egui::OpenUrl::new_tab(url)),
            Some(Link::File { path, line, col }) => self.open_terminal_file(id, path, line, col),
            None => {}
        }
    }

    fn terminal_action(&mut self, action: Action) {
        match action {
            Action::Select(id) => self.reveal_terminal(id, true),
            Action::Close(id) => self.request_close_terminal(id),
            Action::Move(id) => self.move_terminal(id),
            Action::New => {
                self.new_terminal();
            }
            Action::Hide => self.terminals.hide(&self.ctx),
            Action::Rerun(label) => self.run_task_by_label(label),
            Action::Stop(id) => self.stop_terminal(id),
        }
    }

    pub(super) fn stop_terminal(&mut self, id: u64) {
        if let Some(tab) = self.terminals.get_mut(id) {
            tab.term.stop();
        }
    }
}

enum Action {
    Select(u64),
    Close(u64),
    /// From the panel to a tab, or back.
    Move(u64),
    New,
    Hide,
    Rerun(String),
    Stop(u64),
}

fn button(ui: &mut egui::Ui, icon: &str, tip: &str) -> bool {
    ui.add(egui::Button::new(icon).frame(false)).on_hover_text(tip).clicked()
}

/// The buttons for one terminal, from the right.
fn controls(ui: &mut egui::Ui, tab: &TerminalTab) -> Option<Action> {
    let mut action = None;
    if button(ui, ic::TRASH, "Close this terminal and end its program") {
        action = Some(Action::Close(tab.id));
    }
    let (icon, tip) = if tab.full {
        (ic::ARROWS_IN, "Move back to the bottom panel")
    } else {
        (ic::ARROWS_OUT, "Move to a full-size tab")
    };
    if button(ui, icon, tip) {
        action = Some(Action::Move(tab.id));
    }
    if let Some(task) = &tab.task {
        if tab.term.running() {
            if button(ui, ic::STOP, "Stop task") {
                action = Some(Action::Stop(tab.id));
            }
        } else if button(ui, ic::ARROW_CLOCKWISE, "Run task again") {
            action = Some(Action::Rerun(task.clone()));
        }
    }
    action
}

/// The panel's tabs and buttons.
fn header(ui: &mut egui::Ui, terminals: &Terminals) -> Option<Action> {
    let mut action = None;
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if button(ui, ic::X, "Hide the terminal panel") {
                action = Some(Action::Hide);
            }
            if button(ui, ic::PLUS, "New terminal") {
                action = Some(Action::New);
            }
            if let Some(tab) = terminals.active() {
                action = controls(ui, tab).or(action.take());
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                egui::ScrollArea::horizontal().id_salt("terminal-tabs").show(ui, |ui| {
                    for tab in terminals.in_panel() {
                        let active = tab.id == terminals.active;
                        let mut text = RichText::new(tab.label());
                        // On the active tab's fill, red would be hard to read: the icon says it.
                        if tab.failed() && !active {
                            text = text.color(ui.visuals().error_fg_color);
                        }
                        let response = ui.selectable_label(active, text).on_hover_text(tab.title());
                        if response.clicked() {
                            action = Some(Action::Select(tab.id));
                        }
                        if response.middle_clicked() {
                            action = Some(Action::Close(tab.id));
                        }
                        response.context_menu(|ui| {
                            if ui.button("Move to a Tab").clicked() {
                                action = Some(Action::Move(tab.id));
                                ui.close();
                            }
                            if ui.button("Close").clicked() {
                                action = Some(Action::Close(tab.id));
                                ui.close();
                            }
                        });
                    }
                });
            });
        });
    });
    action
}

impl TerminalTab {
    /// What would end with this terminal: its task, or the command that runs in its shell.
    pub(super) fn busy(&self) -> Option<String> {
        match &self.task {
            Some(task) => self.term.running().then(|| format!("Task “{task}”")),
            None => self.term.command(),
        }
    }

    /// A task that ended badly.
    pub(super) fn failed(&self) -> bool {
        self.task.is_some() && matches!(self.term.exit_code(), Some(code) if code != Some(0))
    }

    /// Its name in a tab.
    pub(super) fn label(&self) -> String {
        let icon = match (&self.task, self.term.exit_code()) {
            (None, _) => ic::TERMINAL,
            (Some(_), None) => ic::PLAY,
            (Some(_), Some(Some(0))) => ic::CHECK,
            (Some(_), Some(_)) => ic::X_CIRCLE,
        };
        format!("{icon} {}", shorten(&self.title()))
    }

    pub(super) fn title(&self) -> String {
        match &self.term.title {
            Some(title) if self.task.is_none() => title.trim().to_owned(),
            _ => self.name.clone(),
        }
    }
}

/// `path` with `/` and without leading `./` and `../`: tools print paths from their own folder.
fn path_end(path: &str) -> String {
    let path = if cfg!(windows) { path.replace('\\', "/") } else { path.to_owned() };
    let mut rest = path.as_str();
    while let Some(next) = rest.strip_prefix("./").or_else(|| rest.strip_prefix("../")) {
        rest = next;
    }
    rest.to_owned()
}

/// The files whose path is or ends with `path`; only if there are none, in any letter case.
fn files_ending_with(files: Vec<String>, path: &str) -> Vec<String> {
    let end = path_end(path);
    let matching = |same: fn(&[u8], &[u8]) -> bool| -> Vec<String> {
        let ends = |file: &&String| {
            let (file, end) = (file.as_bytes(), end.as_bytes());
            file.len()
                .checked_sub(end.len())
                .is_some_and(|at| same(&file[at..], end) && (at == 0 || file[at - 1] == b'/'))
        };
        files.iter().filter(ends).cloned().collect()
    };
    let exact = matching(|a, b| a == b);
    if exact.is_empty() {
        matching(<[u8]>::eq_ignore_ascii_case)
    } else {
        exact
    }
}

fn shorten(title: &str) -> String {
    const MAX: usize = 28;
    let n = title.chars().count();
    if n <= MAX {
        return title.to_owned();
    }
    // Shell titles are often a path: its end says the most.
    format!("…{}", title.chars().skip(n - MAX + 1).collect::<String>())
}

/// PowerShell 7 when installed, else the one Windows comes with.
fn windows_shell() -> (String, Vec<String>) {
    let found = std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join("pwsh.exe").is_file()));
    (
        if found { "pwsh.exe" } else { "powershell.exe" }.to_owned(),
        vec!["-NoLogo".to_owned()],
    )
}

/// `path` as one word for the shell (PowerShell on `windows`). Other systems get backslashes
/// rather than quotes, as their own terminals do: programs that take dropped files expect that.
fn quote_path(path: &str, windows: bool) -> String {
    let plain = |c: char| !c.is_ascii() || c.is_ascii_alphanumeric() || "/._-+,:@%=".contains(c);
    if windows {
        return if path.chars().all(|c| c != ',' && c != '@' && plain(c) || c == '\\') {
            path.to_owned()
        } else if path.contains(['$', '`']) {
            format!("'{}'", path.replace('\'', "''"))
        } else {
            format!("\"{path}\"")
        };
    }
    if path.chars().any(char::is_control) {
        // A line break would run the command, also escaped with a backslash.
        let mut text = String::from("$'");
        for c in path.chars() {
            match c {
                '\'' | '\\' => text.extend(['\\', c]),
                c if c.is_control() => {
                    let mut utf8 = [0; 4];
                    text.extend(c.encode_utf8(&mut utf8).bytes().map(|b| format!("\\{b:03o}")));
                }
                c => text.push(c),
            }
        }
        return text + "'";
    }
    let mut text = String::with_capacity(path.len());
    for c in path.chars() {
        if !plain(c) {
            text.push('\\');
        }
        text.push(c);
    }
    text
}

fn shell_name() -> String {
    if cfg!(windows) {
        return "PowerShell".to_owned();
    }
    let shell = std::env::var("SHELL").unwrap_or_default();
    shell
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or("shell")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropped_paths_are_one_word() {
        assert_eq!(quote_path("/a/b-c_1.rs", false), "/a/b-c_1.rs");
        assert_eq!(quote_path("/a b/it's (1).png", false), r"/a\ b/it\'s\ \(1\).png");
        assert_eq!(quote_path("/é/日本.txt", false), "/é/日本.txt");
        assert_eq!(quote_path("/a\nrm -rf 'x'\u{1b}", false), r"$'/a\012rm -rf \'x\'\033'");
        assert_eq!(quote_path(r"C:\a\b.rs", true), r"C:\a\b.rs");
        assert_eq!(quote_path(r"C:\My Files\it's.rs", true), r#""C:\My Files\it's.rs""#);
        assert_eq!(quote_path(r"C:\$x\it's.rs", true), r"'C:\$x\it''s.rs'");
    }

    #[cfg(unix)]
    #[test]
    fn the_shell_reads_dropped_paths_unchanged() {
        for path in ["/a b/it's (1) & $HOME `x` \"q\" #~*?[]{}!;<>|^\\.png", "/a\nb\t\u{85}\\'c"] {
            let shell = if path.contains('\n') { "bash" } else { "sh" };
            let script = format!("printf %s {}", quote_path(path, false));
            let out = std::process::Command::new(shell).args(["-c", &script]).output().unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stdout), path);
        }
    }

    #[test]
    fn finds_project_files_by_the_end_of_their_path() {
        let files = || {
            ["fw/Source/test.c", "fw/Source/mytest.c", "lib/test.c", "README.md"]
                .map(String::from)
                .to_vec()
        };
        assert_eq!(files_ending_with(files(), "Source/test.c"), ["fw/Source/test.c"]);
        assert_eq!(files_ending_with(files(), "../../Source/test.c"), ["fw/Source/test.c"]);
        assert_eq!(files_ending_with(files(), "test.c"), ["fw/Source/test.c", "lib/test.c"]);
        assert_eq!(files_ending_with(files(), "source/Test.c"), ["fw/Source/test.c"]);
        assert_eq!(files_ending_with(files(), "readme.md"), ["README.md"]);
        assert!(files_ending_with(files(), "est.c").is_empty());
    }

    #[cfg(unix)]
    #[derive(Debug)]
    struct Dropped(PathBuf);

    #[cfg(unix)]
    impl egui::DroppedFile for Dropped {
        fn path(&self) -> &Path {
            &self.0
        }

        fn bytes(&self) -> Result<Vec<u8>, String> {
            Err("not needed".into())
        }
    }

    #[cfg(unix)]
    fn test_app(ctx: &egui::Context) -> (App, std::thread::JoinHandle<()>) {
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let (writer, worker) = super::super::SettingsWriter::start();
        let startup = super::super::Startup {
            root: None,
            file: None,
            restore: false,
            window: Default::default(),
        };
        (App::new(&cc, startup, Default::default(), writer, None), worker)
    }

    #[cfg(unix)]
    fn start(ctx: &egui::Context, args: &[&str]) -> Terminal {
        let launch = Launch {
            command: Some(("/bin/sh".to_owned(), args.iter().map(|arg| arg.to_string()).collect())),
            cwd: std::env::temp_dir(),
            ..Default::default()
        };
        Terminal::start(ctx, launch).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn closing_a_terminal_asks_while_a_command_or_task_runs() {
        use egui::{Event, Key, Modifiers, PointerButton};
        let ctx = egui::Context::default();
        let (mut app, worker) = test_app(&ctx);
        let frame = |app: &mut App, events: Vec<Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1600.0, 600.0))),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                app.poll_terminals();
                app.terminal_panel(ui);
                app.dialogs(&ctx);
            });
            output.textures_delta.clear();
            output
        };
        let wait = |app: &mut App, what: &str, done: &dyn Fn(&App) -> bool| {
            let until = Instant::now() + Duration::from_secs(10);
            while !done(app) {
                assert!(Instant::now() < until, "{what}");
                frame(app, vec![]);
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let click = |app: &mut App, text: &str| {
            let output = frame(app, vec![]);
            let pos = output.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Text(shape) if shape.galley.text() == text => Some(shape.pos + egui::vec2(3.0, 3.0)),
                _ => None,
            });
            let pos = pos.unwrap_or_else(|| panic!("no {text}"));
            frame(app, vec![Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                let event = Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                };
                frame(app, vec![event]);
            }
        };
        let escape = || Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };

        // At the prompt: closes right away.
        let id = app.terminals.add("sh".into(), None, start(&ctx, &["-i"]), None);
        app.reveal_terminal(id, true);
        frame(&mut app, vec![]);
        app.close_terminal();
        assert!(app.terminals.tabs.is_empty() && app.confirm.is_none());

        let id = app.terminals.add("sh".into(), None, start(&ctx, &["-i"]), None);
        app.reveal_terminal(id, true);
        app.terminals.tabs[0].term.run_line("cat -v".into());
        wait(&mut app, "command", &|app| app.terminals.tabs[0].term.command().is_some());
        app.close_terminal();
        assert!(matches!(&app.confirm, Some(Confirm::CloseTerminal(tab, name)) if *tab == id && name == "cat"));
        // Keys are for the dialog: Escape keeps the terminal, and none reach the program.
        frame(&mut app, vec![Event::Text("typed".into())]);
        frame(&mut app, vec![escape()]);
        assert!(app.confirm.is_none() && app.terminals.tabs.len() == 1);
        frame(&mut app, vec![]);
        frame(&mut app, vec![]);
        assert!(app.terminals.focused(&ctx));
        frame(&mut app, vec![Event::Text("after".into())]);
        wait(&mut app, "echo", &|app| app.terminals.tabs[0].term.text().contains("after"));
        let text = app.terminals.tabs[0].term.text();
        assert!(!text.contains("typed") && !text.contains("^["), "{text}");
        app.close_terminal();
        click(&mut app, "Close terminal");
        assert!(app.confirm.is_none() && app.terminals.tabs.is_empty() && !app.terminals.open);

        // A task asks until it has ended.
        let task = start(&ctx, &["-c", "read line"]);
        let id = app.terminals.add("build".into(), Some("build".into()), task, None);
        app.reveal_terminal(id, false);
        app.close_terminal();
        assert!(matches!(app.confirm.take(), Some(Confirm::CloseTerminal(..))));
        app.terminals.tabs[0].term.write("\r");
        wait(&mut app, "end", &|app| !app.terminals.tabs[0].term.running());
        app.close_terminal();
        assert!(app.terminals.tabs.is_empty() && app.confirm.is_none());
        drop(app);
        worker.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn terminals_move_to_a_tab_and_back() {
        use egui::Event;
        let ctx = egui::Context::default();
        let (mut app, worker) = test_app(&ctx);
        let frame = |app: &mut App, events: Vec<Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1600.0, 600.0))),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                app.poll_terminals();
                app.terminal_panel(ui);
                egui::CentralPanel::default().show(ui, |ui| app.central(ui));
                app.dialogs(&ctx);
            });
            output.textures_delta.clear();
        };
        let wait = |app: &mut App, what: &str, done: &dyn Fn(&App) -> bool| {
            let until = Instant::now() + Duration::from_secs(10);
            while !done(app) {
                assert!(Instant::now() < until, "{what}");
                frame(app, vec![]);
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let add = |app: &mut App| app.terminals.add("sh".into(), None, start(&ctx, &["-c", "cat; read line"]), None);
        let is_tab = |tab: &Tab, id: u64| matches!(tab, Tab::Terminal(t) if *t == id);

        let (first, second) = (add(&mut app), add(&mut app));
        app.reveal_terminal(second, true);
        frame(&mut app, vec![]);
        app.move_current_terminal();
        assert!(is_tab(&app.tabs[0], second) && app.terminals.open);
        assert_eq!(app.terminals.active().unwrap().id, first);
        // Typing goes on there, and it has the editor's room.
        frame(&mut app, vec![]);
        frame(&mut app, vec![]);
        assert!(app.terminals.focused(&ctx) && !app.terminals.panel_focused(&ctx));
        frame(&mut app, vec![Event::Text("typed".into())]);
        wait(&mut app, "echo", &|app| {
            app.terminals.get(second).unwrap().term.text().contains("typed")
        });
        assert!(!app.terminals.get(first).unwrap().term.text().contains("typed"));
        let at = |app: &App, y: f32| app.terminals.drop_target(&ctx, Some(egui::pos2(800.0, y))).map(|(id, _)| id);
        assert_eq!((at(&app, 150.0), at(&app, 590.0)), (Some(second), Some(first)));

        // Commands are for the one used last.
        assert_eq!(app.current_terminal().unwrap().id, second);
        app.reveal_terminal(first, true);
        frame(&mut app, vec![]);
        assert_eq!(app.current_terminal().unwrap().id, first);

        // The last one to leave the panel hides it.
        app.move_current_terminal();
        assert!(!app.terminals.open && app.terminals.active().is_none() && app.active == 1);
        frame(&mut app, vec![]);

        // Back, with its program.
        app.reveal_terminal(second, true);
        app.move_current_terminal();
        assert!(app.terminals.open && app.tabs.len() == 1 && is_tab(&app.tabs[0], first));
        let back = &app.terminals.active().unwrap().term;
        assert!(back.running() && back.text().contains("typed"));
        frame(&mut app, vec![]);
        frame(&mut app, vec![]);
        assert!(app.terminals.panel_focused(&ctx));

        // Closing the tab ends its terminal, but asks first while something runs.
        app.terminals.get_mut(first).unwrap().task = Some("build".into());
        app.close_tab(0, false);
        assert!(matches!(app.confirm.take(), Some(Confirm::CloseTerminal(id, _)) if id == first));
        app.new_untitled();
        app.close_tabs(vec![0, 1], false);
        assert!(matches!(app.confirm, Some(Confirm::CloseTabs(_))) && app.tabs.len() == 2);
        // That question counts on the tabs' positions, also when a program ends meanwhile.
        app.end_terminal(first);
        frame(&mut app, vec![]);
        assert_eq!(app.tabs.len(), 2);
        app.confirm = None;
        frame(&mut app, vec![]);
        assert!(app.tabs.len() == 1 && matches!(app.tabs[0], Tab::File(_)));

        // Another folder's tabs take the place of these: the terminal stays.
        app.move_terminal(second);
        app.tabs.clear();
        app.active = 0;
        frame(&mut app, vec![]);
        assert!(app.terminals.open && app.terminals.active().is_some_and(|tab| tab.id == second));
        app.move_terminal(second);
        app.close_tabs(vec![0], true);
        assert!(app.tabs.is_empty() && app.terminals.tabs.is_empty());
        drop(app);
        worker.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn files_dropped_on_the_terminal_are_pasted_and_elsewhere_opened() {
        let ctx = egui::Context::default();
        let (mut app, worker) = test_app(&ctx);
        let dir = std::env::temp_dir().join(format!("edittr drop {}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        std::fs::write(&file, "text").unwrap();
        // Shows what it gets, and only that.
        let script = "stty -echo -icanon; printf '\\033[?2004hready'; exec cat";
        let term = start(&ctx, &["-c", script]);
        let id = app.terminals.add("test".into(), None, term, None);
        app.reveal_terminal(id, false);

        let frame = |app: &mut App, dropped: &[&Path], at: Option<egui::Pos2>, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1600.0, 600.0))),
                dropped_files: dropped
                    .iter()
                    .map(|path| std::sync::Arc::new(Dropped(path.to_path_buf())) as _)
                    .collect(),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                app.poll_terminals();
                app.file_drops(&ctx, || at);
                app.terminal_panel(ui);
            });
            output.textures_delta.clear();
        };
        let text = |app: &App| app.terminals.active().unwrap().term.text();
        let wait = |app: &mut App, frame: &mut dyn FnMut(&mut App), done: &dyn Fn(&App) -> bool| {
            let until = Instant::now() + Duration::from_secs(10);
            while !done(app) {
                assert!(Instant::now() < until, "{}", text(app));
                frame(app);
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        wait(&mut app, &mut |app| frame(app, &[], None, vec![]), &|app| {
            text(app).contains("ready")
        });
        let area = app.terminals.drop_areas().next().unwrap().1;
        let (inside, outside) = (Some(area.center()), Some(egui::pos2(400.0, 20.0)));

        frame(&mut app, &[&file, &dir], inside, vec![]);
        assert!(app.open_jobs.is_empty() && app.tabs.is_empty() && app.root.is_none());
        frame(&mut app, &[], None, vec![]);
        assert!(app.terminals.focused(&ctx));
        let pasted = quote_path(&dir.to_string_lossy(), false);
        let both = format!("{pasted}/a.txt ");
        wait(&mut app, &mut |app| frame(app, &[], None, vec![]), &|app| {
            text(app).contains(&both) && text(app).matches(&pasted).count() == 2
        });

        // An Explorer row let go over the terminal, then one let go elsewhere.
        for (at, count) in [(inside, 3), (outside, 3)] {
            let pos = at.unwrap();
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            frame(&mut app, &[], None, vec![egui::Event::PointerMoved(pos), button(true)]);
            egui::DragAndDrop::set_payload(&ctx, FileDrag(dir.clone()));
            frame(&mut app, &[], None, vec![button(false)]);
            assert!(!egui::DragAndDrop::has_payload_of_type::<FileDrag>(&ctx));
            wait(&mut app, &mut |app| frame(app, &[], None, vec![]), &|app| {
                text(app).matches(&pasted).count() == count
            });
        }

        frame(&mut app, &[&file], outside, vec![]);
        assert!(!app.open_jobs.is_empty());
        // Once the program ended, files dropped there open as well.
        app.stop_terminal(id);
        assert!(app.terminals.drop_areas().next().is_none());
        drop(app);
        worker.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
