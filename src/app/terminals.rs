//! The terminal panel below the editor: shells and running tasks in tabs.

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
    /// Where the panel was drawn in the last frame, if it was.
    area: Option<egui::Rect>,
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

    /// Where dropped files go to the active terminal: nowhere once its program has ended.
    pub(super) fn drop_area(&self) -> Option<egui::Rect> {
        self.area.filter(|_| self.active().is_some_and(|tab| tab.term.running()))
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

    /// Paste the paths in the active terminal, and type on there.
    pub(super) fn drop_in_terminal(&mut self, paths: &[PathBuf]) {
        let Some(tab) = self.terminals.active() else { return };
        let id = tab.id;
        for path in paths {
            // One paste each: opencode and Claude Code attach an image when that is all of it.
            let path = quote_path(&workspace::plain_path(path).to_string_lossy(), cfg!(windows));
            tab.term.paste(&format!("{path} "));
        }
        self.terminals.reveal(&self.ctx, id, true);
    }

    /// Explorer rows dragged to the terminal.
    pub(super) fn explorer_drops(&mut self, ctx: &egui::Context) {
        if !egui::DragAndDrop::has_payload_of_type::<FileDrag>(ctx) {
            return;
        }
        let Some(area) = self.terminals.drop_area() else { return };
        if !ctx.pointer_interact_pos().is_some_and(|at| area.contains(at)) {
            return;
        }
        if !ctx.input(|i| i.pointer.any_released()) {
            drop_hint(ctx, area, "Drop to paste the path");
        } else if let Some(dragged) = egui::DragAndDrop::take_payload::<FileDrag>(ctx) {
            self.drop_in_terminal(std::slice::from_ref(&dragged.0));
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
            self.request_close_terminal(id);
        }
    }

    /// Close a terminal, but ask first while a command or its task runs in it.
    fn request_close_terminal(&mut self, id: u64) {
        match self.terminals.get(id).and_then(TerminalTab::busy) {
            Some(program) => {
                // Keys go to the dialog, not to the program.
                self.ctx.memory_mut(|m| m.surrender_focus(widget_id(id)));
                self.confirm = Some(Confirm::CloseTerminal(id, program));
            }
            None => self.terminals.close(&self.ctx, id),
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
        self.terminals.area = None;
        if !self.terminals.open || self.terminals.tabs.is_empty() {
            return;
        }
        let dark = ui.visuals().dark_mode;
        let colors = view::Colors::new(self.settings.themes.active(dark), dark);
        let max = (ui.available_height() - 80.0).max(90.0);
        let mut action = None;
        let mut out = view::Output::default();
        let panel = egui::Panel::bottom("terminal")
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
        self.terminals.area = Some(panel.response.rect);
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
            Some(Action::Close(id)) => self.request_close_terminal(id),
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
    /// What would end with this terminal: its task, or the command that runs in its shell.
    fn busy(&self) -> Option<String> {
        match &self.task {
            Some(task) => self.term.running().then(|| format!("Task “{task}”")),
            None => self.term.command(),
        }
    }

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
        app.terminals.reveal(&ctx, id, true);
        frame(&mut app, vec![]);
        app.close_terminal();
        assert!(app.terminals.tabs.is_empty() && app.confirm.is_none());

        let id = app.terminals.add("sh".into(), None, start(&ctx, &["-i"]), None);
        app.terminals.reveal(&ctx, id, true);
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
        app.terminals.reveal(&ctx, id, false);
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
        app.terminals.reveal(&ctx, id, false);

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
        let area = app.terminals.drop_area().unwrap();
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
        assert!(app.terminals.drop_area().is_none());
        drop(app);
        worker.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
