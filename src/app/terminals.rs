//! The terminal panel below the editor: shells and running tasks in tabs.

use super::{App, Tab, all_project_files, background};
use crate::icons as ic;
use crate::terminal::links::Link;
use crate::terminal::{Launch, Terminal, resolve_path, view};
use eframe::egui::{self, RichText};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

/// A shell that ends sooner failed to start: keep its tab, or the reason would flash by.
const SHORT_LIVED: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(super) struct Terminals {
    pub(super) open: bool,
    pub(super) tabs: Vec<TerminalTab>,
    active: usize,
    next_id: u64,
    /// Give the active terminal the keyboard in the next frame.
    take_focus: bool,
    /// Where the keyboard goes back to when the panel closes.
    previous_focus: Option<egui::Id>,
    /// A clicked file that is being looked for in the project.
    finding: Option<Finding>,
}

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
}

fn widget_id(tab: u64) -> egui::Id {
    egui::Id::unique(("terminal", tab))
}

impl Terminals {
    pub(super) fn get(&self, id: u64) -> Option<&TerminalTab> {
        self.tabs.iter().find(|tab| tab.id == id)
    }

    pub(super) fn focused(&self, ctx: &egui::Context) -> bool {
        self.open
            && self
                .tabs
                .get(self.active)
                .is_some_and(|tab| ctx.memory(|m| m.has_focus(widget_id(tab.id))))
    }

    /// Add a tab, or put it in the place of `replace` (a task that runs again).
    pub(super) fn add(&mut self, name: String, task: Option<String>, term: Terminal, replace: Option<u64>) -> u64 {
        self.next_id += 1;
        let tab = TerminalTab {
            id: self.next_id,
            name,
            task,
            term,
            started: Instant::now(),
        };
        match replace.and_then(|id| self.tabs.iter().position(|tab| tab.id == id)) {
            Some(i) => self.tabs[i] = tab,
            None => self.tabs.push(tab),
        }
        self.next_id
    }

    /// Show tab `id`, with the keyboard if `focus`.
    pub(super) fn reveal(&mut self, ctx: &egui::Context, id: u64, focus: bool) {
        if let Some(i) = self.tabs.iter().position(|tab| tab.id == id) {
            self.active = i;
            self.open = true;
            if focus {
                self.remember_focus(ctx);
                self.take_focus = true;
            }
        }
    }

    fn remember_focus(&mut self, ctx: &egui::Context) {
        if !self.focused(ctx) {
            self.previous_focus = ctx.memory(|m| m.focused());
        }
    }

    fn hide(&mut self, ctx: &egui::Context) {
        let focused = self.focused(ctx);
        self.open = false;
        if focused && let Some(id) = self.previous_focus.take() {
            ctx.memory_mut(|m| m.request_focus(id));
        }
    }

    pub(super) fn close(&mut self, ctx: &egui::Context, id: u64) {
        let Some(i) = self.tabs.iter().position(|tab| tab.id == id) else {
            return;
        };
        let focused = self.focused(ctx);
        if self.tabs.len() == 1 {
            self.hide(ctx);
        }
        self.tabs.remove(i);
        if i < self.active || self.active == self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }
        self.take_focus |= focused && !self.tabs.is_empty();
    }

    pub(super) fn active(&self) -> Option<&TerminalTab> {
        self.tabs.get(self.active)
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
                self.terminals.reveal(&self.ctx, id, true);
                Some(id)
            }
            Err(err) => {
                self.message = format!("Terminal: {err}");
                None
            }
        }
    }

    #[cfg(feature = "tour")]
    pub(super) fn terminal_for_tour(&mut self, command: &str) {
        self.new_terminal();
        if let Some(tab) = self.terminals.tabs.last_mut() {
            tab.term.run_line(command.to_owned());
        }
    }

    /// Hidden: show it (with a first shell) and type there. Shown: go to it, then hide it.
    pub(super) fn toggle_terminal(&mut self) {
        if self.terminals.focused(&self.ctx) {
            self.terminals.hide(&self.ctx);
        } else if let Some(id) = self.terminals.active().map(|tab| tab.id) {
            self.terminals.reveal(&self.ctx, id, true);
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
        if let Some(id) = self.terminals.active().map(|tab| tab.id) {
            self.terminals.close(&self.ctx, id);
        }
    }

    pub(super) fn clear_terminal(&mut self) {
        if let Some(tab) = self.terminals.active() {
            tab.term.clear();
        }
    }

    /// Run the selected text, or the caret's line, in the active shell.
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
        let usable = |tab: &&TerminalTab| tab.task.is_none() && tab.term.running();
        let shell = self
            .terminals
            .active()
            .filter(usable)
            .or_else(|| self.terminals.tabs.iter().rev().find(usable))
            .map(|tab| tab.id);
        let Some(id) = shell.or_else(|| self.new_terminal()) else { return };
        // The editor keeps the keyboard, to send the next line.
        self.terminals.take_focus = false;
        self.terminals.reveal(&self.ctx, id, false);
        if let Some(tab) = self.terminals.tabs.iter_mut().find(|tab| tab.id == id) {
            tab.term.run_line(text);
        }
    }

    /// Open a file printed in the active terminal: from the folder its shell is in, the one it
    /// started in or the project's, else whichever project file has that name or path end.
    pub(super) fn open_terminal_file(&mut self, path: String, line: usize, col: usize) {
        let Some(tab) = self.terminals.active() else { return };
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
        if self.terminals.tabs.is_empty() {
            return;
        }
        let dark = self.ctx.global_style().visuals.dark_mode;
        let colors = view::Colors::new(self.settings.themes.active(dark), dark);
        let mut finished = Vec::new();
        for (i, tab) in self.terminals.tabs.iter_mut().enumerate() {
            tab.term.set_visible(self.terminals.open && i == self.terminals.active);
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
            self.terminals.close(&self.ctx, id);
        }
    }

    pub(super) fn terminal_panel(&mut self, ui: &mut egui::Ui) {
        if !self.terminals.open || self.terminals.tabs.is_empty() {
            return;
        }
        let dark = ui.visuals().dark_mode;
        let colors = view::Colors::new(self.settings.themes.active(dark), dark);
        let max = (ui.available_height() - 80.0).max(90.0);
        let mut action = None;
        let mut out = view::Output::default();
        egui::Panel::bottom("terminal")
            .resizable(true)
            .default_size(260.0)
            .size_range(90.0..=max)
            .show(ui, |ui| {
                action = header(ui, &self.terminals);
                let take_focus = std::mem::take(&mut self.terminals.take_focus);
                let active = self.terminals.active.min(self.terminals.tabs.len() - 1);
                let tab = &mut self.terminals.tabs[active];
                out = view::show(ui, &mut tab.term, widget_id(tab.id), &colors, take_focus);
            });
        match out.open {
            Some(Link::Url(url)) => ui.ctx().open_url(egui::OpenUrl::new_tab(url)),
            Some(Link::File { path, line, col }) => {
                self.open_terminal_file(path, line, col);
            }
            None => {}
        }
        let ctx = ui.ctx().clone();
        match action {
            Some(Action::Select(id)) => self.terminals.reveal(&ctx, id, true),
            Some(Action::Close(id)) => self.terminals.close(&ctx, id),
            Some(Action::New) => {
                self.new_terminal();
            }
            Some(Action::Hide) => self.terminals.hide(&ctx),
            Some(Action::Rerun(label)) => self.run_task_by_label(label),
            Some(Action::Stop(id)) => self.stop_terminal(id),
            None => {}
        }
    }

    pub(super) fn stop_terminal(&mut self, id: u64) {
        if let Some(tab) = self.terminals.tabs.iter_mut().find(|tab| tab.id == id) {
            tab.term.stop();
        }
    }
}

enum Action {
    Select(u64),
    Close(u64),
    New,
    Hide,
    Rerun(String),
    Stop(u64),
}

fn header(ui: &mut egui::Ui, terminals: &Terminals) -> Option<Action> {
    let mut action = None;
    let button = |ui: &mut egui::Ui, icon: &str, tip: &str| ui.add(egui::Button::new(icon).frame(false)).on_hover_text(tip).clicked();
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if button(ui, ic::X, "Hide the terminal panel") {
                action = Some(Action::Hide);
            }
            if button(ui, ic::PLUS, "New terminal") {
                action = Some(Action::New);
            }
            if let Some(tab) = terminals.active() {
                if button(ui, ic::TRASH, "Close this terminal and end its program") {
                    action = Some(Action::Close(tab.id));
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
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                egui::ScrollArea::horizontal().id_salt("terminal-tabs").show(ui, |ui| {
                    for (i, tab) in terminals.tabs.iter().enumerate() {
                        let (icon, color) = match (&tab.task, tab.term.exit_code()) {
                            (None, _) => (ic::TERMINAL, None),
                            (Some(_), None) => (ic::PLAY, None),
                            (Some(_), Some(Some(0))) => (ic::CHECK, None),
                            (Some(_), Some(_)) => (ic::X_CIRCLE, Some(ui.visuals().error_fg_color)),
                        };
                        let title = tab.title();
                        let mut text = RichText::new(format!("{icon} {}", shorten(&title)));
                        // On the active tab's fill, red would be hard to read: the icon says it.
                        if let Some(color) = color.filter(|_| i != terminals.active) {
                            text = text.color(color);
                        }
                        let response = ui.selectable_label(i == terminals.active, text).on_hover_text(&title);
                        if response.clicked() {
                            action = Some(Action::Select(tab.id));
                        }
                        if response.middle_clicked() {
                            action = Some(Action::Close(tab.id));
                        }
                    }
                });
            });
        });
    });
    action
}

impl TerminalTab {
    fn title(&self) -> String {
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
}
