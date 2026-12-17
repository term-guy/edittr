//! Runs VS Code tasks (`.vscode/tasks.json`, and the project's npm, cargo and make ones) in
//! terminal tabs, and shows what their problem matchers find in the Problems panel.

use super::{App, Tab, background};
use crate::diagnostics::ByPath;
use crate::tasks::{self, File, Group, InputKind, Reveal};
use crate::terminal::{Launch, Terminal};
use crate::workspace;
use eframe::egui::{self, Key, Modifiers};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError, channel};

/// What to do once tasks.json has been read (again for every run: it may have changed).
enum Wanted {
    Pick,
    Build,
    Run(String),
}

#[derive(Default)]
pub(super) struct Tasks {
    loading: Option<(Wanted, Receiver<Result<File, String>>)>,
    runs: Vec<Run>,
    /// Problem matchers of task terminals, by tab id.
    matchers: HashMap<u64, Matching>,
    /// Labels, the last one run first.
    recent: Vec<String>,
    form: Option<Form>,
    /// Finished tabs to close.
    close: Vec<u64>,
}

struct Run {
    label: String,
    file: Arc<File>,
    cx: tasks::Context,
    /// Indices into `file.tasks`; each stage waits for the one before it.
    stages: std::vec::IntoIter<Vec<usize>>,
    /// Tabs of the stage that is running.
    current: Vec<u64>,
}

struct Matching {
    label: String,
    rx: Option<Receiver<tasks::Event>>,
    found: ByPath,
    background: bool,
    /// A background task did its first round (its end pattern was printed, or it has none).
    ready: bool,
    /// "reveal": "silent" shows the terminal only when the task failed.
    reveal_failure: bool,
    /// "close": the tab goes when the task succeeded.
    close: bool,
    ended: bool,
}

/// Values the task's `${input:...}` variables ask for.
struct Form {
    label: String,
    file: Arc<File>,
    ids: Vec<String>,
    values: HashMap<String, String>,
    focus: bool,
}

#[derive(PartialEq)]
enum Progress {
    Busy,
    Done,
    Failed,
}

impl App {
    pub(super) fn run_task(&mut self) {
        self.load_tasks(Wanted::Pick);
    }

    pub(super) fn run_build_task(&mut self) {
        self.load_tasks(Wanted::Build);
    }

    pub(super) fn rerun_task(&mut self) {
        match self.tasks.recent.first().cloned() {
            Some(label) => self.run_task_by_label(label),
            None => self.run_task(),
        }
    }

    pub(super) fn run_task_by_label(&mut self, label: String) {
        self.load_tasks(Wanted::Run(label));
    }

    pub(super) fn stop_task(&mut self) {
        let running = |tab: &&super::terminals::TerminalTab| tab.task.is_some() && tab.term.running();
        let tab = self
            .current_terminal()
            .filter(running)
            .or_else(|| self.terminals.tabs.iter().rev().find(running));
        match tab.map(|tab| tab.id) {
            Some(id) => self.stop_terminal(id),
            None => self.message = "No task is running".into(),
        }
    }

    /// Open `.vscode/tasks.json`, with an example when there is none yet.
    pub(super) fn configure_tasks(&mut self) {
        let Some(root) = self.root.clone() else {
            self.message = "Open a folder to configure its tasks".into();
            return;
        };
        let path = root.join(".vscode").join("tasks.json");
        if !path.exists() {
            let created = std::fs::create_dir_all(root.join(".vscode")).and_then(|()| std::fs::write(&path, EXAMPLE));
            if let Err(err) = created {
                self.message = format!("Could not create {}: {err}", path.display());
                return;
            }
        }
        self.open_file(&path);
    }

    fn load_tasks(&mut self, wanted: Wanted) {
        let Some(root) = self.root.clone() else {
            self.message = "Open a folder to run its tasks".into();
            return;
        };
        self.tasks.loading = Some((wanted, background(&self.ctx, move || tasks::load(&root))));
    }

    pub(super) fn poll_tasks(&mut self) {
        if let Some((wanted, rx)) = self.tasks.loading.take() {
            match rx.try_recv() {
                Err(TryRecvError::Empty) => self.tasks.loading = Some((wanted, rx)),
                Err(TryRecvError::Disconnected) => {}
                Ok(Err(err)) => self.message = err,
                Ok(Ok(file)) => self.tasks_loaded(wanted, Arc::new(file)),
            }
        }
        self.poll_matchers();
        for mut run in std::mem::take(&mut self.tasks.runs) {
            if self.advance(&mut run) {
                self.tasks.runs.push(run);
            }
        }
    }

    fn tasks_loaded(&mut self, wanted: Wanted, file: Arc<File>) {
        let build: Vec<usize> = (0..file.tasks.len())
            .filter(|&i| file.tasks[i].group == Some(Group::Build) && !file.tasks[i].hide)
            .collect();
        match wanted {
            Wanted::Run(label) => self.prepare_task(file, label),
            Wanted::Build => {
                let default = build.iter().copied().find(|&i| file.tasks[i].is_default);
                match (default, build.as_slice()) {
                    (Some(i), _) | (None, &[i]) => {
                        let label = file.tasks[i].label.clone();
                        self.prepare_task(file, label);
                    }
                    (None, []) => {
                        self.message = "No build task: give one \"group\": \"build\" in tasks.json (Configure tasks)".into();
                    }
                    (None, _) => self.pick_task(file, build),
                }
            }
            Wanted::Pick => {
                let mut order: Vec<usize> = (0..file.tasks.len()).filter(|&i| !file.tasks[i].hide).collect();
                if order.is_empty() {
                    self.message = "No tasks found: add some to .vscode/tasks.json (Configure tasks)".into();
                    return;
                }
                let recent = |i: &usize| self.tasks.recent.iter().position(|label| *label == file.tasks[*i].label);
                order.sort_by_key(|i| recent(i).unwrap_or(usize::MAX));
                self.pick_task(file, order);
            }
        }
    }

    /// Ask for the task's inputs if it has any, else start it.
    pub(super) fn prepare_task(&mut self, file: Arc<File>, label: String) {
        let ids = tasks::inputs_needed(&file, &label);
        let mut values = HashMap::new();
        for id in &ids {
            let value = match file.inputs.iter().find(|input| input.id == *id).map(|input| &input.kind) {
                Some(InputKind::Prompt { default, .. }) => default.clone(),
                Some(InputKind::Pick { options, default }) => default
                    .clone()
                    .or_else(|| options.first().map(|(_, value)| value.clone()))
                    .unwrap_or_default(),
                Some(InputKind::Unsupported(kind)) => {
                    self.message = format!("Task \"{label}\": input \"{id}\" of type \"{kind}\" isn't supported");
                    return;
                }
                None => {
                    self.message = format!("Task \"{label}\" uses input \"{id}\", which tasks.json doesn't define");
                    return;
                }
            };
            values.insert(id.clone(), value);
        }
        if ids.is_empty() {
            self.start_task(file, label, values);
        } else {
            self.tasks.form = Some(Form {
                label,
                file,
                ids,
                values,
                focus: true,
            });
        }
    }

    fn start_task(&mut self, file: Arc<File>, label: String, inputs: HashMap<String, String>) {
        let Some(root) = self.root.clone() else { return };
        let stages = match tasks::plan(&file, &label) {
            Ok(stages) => stages,
            Err(err) => {
                self.message = err;
                return;
            }
        };
        self.tasks.recent.retain(|recent| *recent != label);
        self.tasks.recent.insert(0, label.clone());
        let mut cx = tasks::Context {
            root,
            inputs,
            line: 1,
            column: 1,
            ..Default::default()
        };
        if let Some(Tab::File(doc)) = self.tabs.get_mut(self.active)
            && !doc.untitled
        {
            cx.file = Some(doc.path.clone());
            let ix = doc.ed.index(&doc.text, doc.version);
            let at = |c: usize| ix.char_to_byte(&doc.text, c);
            let (line, col) = ix.line_col(at(doc.cursor));
            let start = ix.line_range(&doc.text, line).start;
            cx.line = line + 1;
            // `line_col` counts bytes; VS Code counts characters.
            cx.column = doc.text[start..start + col].chars().count() + 1;
            cx.selected_text = doc.text[at(doc.cursor.min(doc.anchor))..at(doc.cursor.max(doc.anchor))].to_owned();
        }
        // Like VS Code: what runs is what the editor shows.
        for i in 0..self.tabs.len() {
            if matches!(&self.tabs[i], Tab::File(doc) if doc.dirty() && !doc.untitled && doc.disk.is_none()) {
                self.save_doc(i);
            }
        }
        self.tasks.runs.push(Run {
            label,
            file,
            cx,
            stages: stages.into_iter(),
            current: Vec::new(),
        });
        self.ctx.request_repaint();
    }

    /// Move a run on. False when it is over.
    fn advance(&mut self, run: &mut Run) -> bool {
        if run.current.is_empty() && self.document_action_pending(|_| true) {
            return true; // Still saving.
        }
        loop {
            let progress: Vec<Progress> = run.current.iter().map(|id| self.task_progress(*id)).collect();
            if progress.contains(&Progress::Failed) {
                if run.stages.len() > 0 {
                    self.message = format!("Task \"{}\" stopped: a task it depends on failed", run.label);
                }
                return false;
            }
            if progress.contains(&Progress::Busy) {
                return true;
            }
            let Some(stage) = run.stages.next() else { return false };
            run.current.clear();
            for index in stage {
                match self.launch_task(run, index) {
                    Ok(id) => run.current.push(id),
                    Err(err) => {
                        self.message = err;
                        return false;
                    }
                }
            }
        }
    }

    fn task_progress(&self, id: u64) -> Progress {
        let Some(tab) = self.terminals.get(id) else {
            return Progress::Failed;
        };
        let matching = self.tasks.matchers.get(&id);
        match tab.term.exit_code() {
            // Wait for its last lines, too.
            Some(Some(0)) if matching.is_some_and(|m| m.rx.is_some()) => Progress::Busy,
            Some(Some(0)) => Progress::Done,
            Some(_) => Progress::Failed,
            None if matching.is_some_and(|m| m.background && m.ready) => Progress::Done,
            None => Progress::Busy,
        }
    }

    fn launch_task(&mut self, run: &Run, index: usize) -> Result<u64, String> {
        let task = &run.file.tasks[index];
        let previous = self
            .terminals
            .tabs
            .iter()
            .find(|tab| tab.task.as_deref() == Some(task.label.as_str()))
            .map(|tab| (tab.id, tab.term.running()));
        if let Some((id, true)) = previous {
            if task.background && run.label != task.label {
                return Ok(id); // A watcher another task needs: already there.
            }
            self.reveal_terminal(id, false);
            return Err(format!("Task \"{}\" is already running", task.label));
        }
        let spawn = tasks::resolve(task, &run.cx)?;
        let matcher = tasks::Matcher::new(task, &run.cx);
        let mut matching = Matching {
            label: task.label.clone(),
            rx: None,
            found: ByPath::new(),
            background: task.background,
            ready: !matcher.as_ref().is_some_and(tasks::Matcher::waits_for_end),
            reveal_failure: matches!(task.presentation.reveal, Reveal::Silent),
            close: task.presentation.close,
            ended: false,
        };
        let on_line = matcher.map(|mut matcher| {
            let (tx, rx) = channel();
            matching.rx = Some(rx);
            // On the PTY thread: a chatty build must not slow the window down.
            Box::new(move |line: &str| {
                for event in matcher.line(line) {
                    let event = match event {
                        tasks::Event::Problem(path, problem) => tasks::Event::Problem(workspace::canonical(&path).unwrap_or(path), problem),
                        event => event,
                    };
                    let _ = tx.send(event);
                }
            }) as crate::terminal::OnLine
        });
        let banner = task
            .presentation
            .echo
            .then(|| format!("\x1b[1m> {}\x1b[0m\r\n\r\n", spawn.display.replace('\n', "\r\n")));
        let term = Terminal::start(
            &self.ctx,
            Launch {
                command: Some((spawn.program, spawn.args)),
                cwd: spawn.cwd,
                env: spawn.env,
                on_line,
                banner,
            },
        )
        .map_err(|err| format!("Task \"{}\": {err}", task.label))?;
        let id = self
            .terminals
            .add(task.label.clone(), Some(task.label.clone()), term, previous.map(|(id, _)| id));
        if let Some((old, _)) = previous {
            self.tasks.matchers.remove(&old);
            for tab in &mut self.tabs {
                if matches!(tab, Tab::Terminal(t) if *t == old) {
                    *tab = Tab::Terminal(id);
                }
            }
        }
        self.tasks.matchers.insert(id, matching);
        self.problems.set_task(&task.label, ByPath::new());
        match task.presentation.reveal {
            Reveal::Always => self.reveal_terminal(id, task.presentation.focus),
            Reveal::Silent | Reveal::Never => {}
        }
        Ok(id)
    }

    fn poll_matchers(&mut self) {
        let (mut failed, mut done) = (Vec::new(), Vec::new());
        self.tasks.matchers.retain(|id, matching| {
            let Some(tab) = self.terminals.get(*id) else {
                // Its tab was closed: so are its problems.
                self.problems.remove_task(&matching.label);
                return false;
            };
            let mut changed = false;
            while let Some(rx) = &matching.rx {
                match rx.try_recv() {
                    Ok(tasks::Event::Problem(path, problem)) => {
                        let list = matching.found.entry(path).or_default();
                        if !list.contains(&problem) {
                            list.push(problem);
                            changed = true;
                        }
                    }
                    Ok(tasks::Event::Begin) => {
                        matching.found.clear();
                        changed = true;
                    }
                    Ok(tasks::Event::End) => matching.ready = true,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => matching.rx = None,
                }
            }
            if changed {
                self.problems.set_task(&matching.label, matching.found.clone());
            }
            if let Some(code) = tab.term.exit_code()
                && matching.rx.is_none()
                && !std::mem::replace(&mut matching.ended, true)
            {
                match code {
                    Some(0) if matching.close => done.push(*id),
                    Some(0) => {}
                    _ if matching.reveal_failure => failed.push(*id),
                    _ => {}
                }
            }
            true
        });
        for id in failed {
            self.reveal_terminal(id, false);
        }
        self.tasks.close.append(&mut done);
        // A run still looks at the exit code of its tabs.
        if self.tasks.runs.is_empty() {
            for id in std::mem::take(&mut self.tasks.close) {
                self.end_terminal(id);
            }
        }
    }

    pub(super) fn task_inputs_dialog(&mut self, ctx: &egui::Context) {
        let Some(form) = &mut self.tasks.form else { return };
        let mut done = None;
        let response = egui::Modal::new(egui::Id::unique("task_inputs")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading(&form.label);
            for (i, id) in form.ids.iter().enumerate() {
                let Some(input) = form.file.inputs.iter().find(|input| input.id == *id) else {
                    continue;
                };
                let value = form.values.entry(id.clone()).or_default();
                ui.add_space(6.0);
                ui.label(if input.description.is_empty() { id } else { &input.description });
                match &input.kind {
                    InputKind::Prompt { password, .. } => {
                        let field = ui.add(
                            egui::TextEdit::singleline(value)
                                .id_salt(("task-input", id))
                                .password(*password)
                                .desired_width(f32::INFINITY),
                        );
                        if i == 0 && std::mem::take(&mut form.focus) {
                            field.request_focus();
                        }
                    }
                    InputKind::Pick { options, .. } => {
                        let shown = options.iter().find(|(_, v)| v == value).map_or(value.as_str(), |(label, _)| label);
                        egui::ComboBox::from_id_salt(("task-input", id))
                            .selected_text(shown.to_owned())
                            .width(ui.available_width())
                            .show_ui(ui, |ui| {
                                for (label, option) in options {
                                    ui.selectable_value(value, option.clone(), label);
                                }
                            });
                    }
                    InputKind::Unsupported(_) => {}
                }
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Run").clicked() || ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                    done = Some(true);
                }
                if ui.button("Cancel").clicked() {
                    done = Some(false);
                }
            });
        });
        if response.should_close() {
            done = done.or(Some(false));
        }
        if let Some(run) = done
            && let Some(form) = self.tasks.form.take()
            && run
        {
            self.start_task(form.file, form.label, form.values);
        }
    }

    /// Another folder was opened: its tasks are others.
    pub(super) fn forget_tasks(&mut self) {
        self.tasks.loading = None;
        self.tasks.runs.clear();
        self.tasks.recent.clear();
        self.tasks.form = None;
        // Their terminals stay open; their problems are about the other folder's files.
        for (_, matching) in self.tasks.matchers.drain() {
            self.problems.remove_task(&matching.label);
        }
    }
}

const EXAMPLE: &str = r#"{
    // Tasks for edittr and VS Code: https://code.visualstudio.com/docs/debugtest/tasks
    "version": "2.0.0",
    "tasks": [
        {
            "label": "build",
            "type": "shell",
            "command": "echo Building ${workspaceFolderBasename}",
            "group": { "kind": "build", "isDefault": true },
            "problemMatcher": []
        }
    ]
}
"#;

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    const TASKS: &str = r#"{
        "version": "2.0.0",
        "tasks": [
            { "label": "prepare", "type": "shell", "command": "echo one > ${workspaceFolder}/order" },
            {
                "label": "build", "type": "shell",
                "command": "echo two >> order; echo 'main.c:3:7: error: no such thing'; exit 1",
                "dependsOn": "prepare", "group": { "kind": "build", "isDefault": true }, "problemMatcher": "$gcc"
            },
            { "label": "after", "type": "shell", "command": "echo three >> order", "dependsOn": ["build"] },
            { "label": "lost", "type": "shell", "command": "echo four >> ${workspaceFolder}/order", "options": { "cwd": "missing" } }
        ]
    }"#;

    fn run(app: &mut App, what: &str, mut done: impl FnMut(&App) -> bool) {
        let until = Instant::now() + Duration::from_secs(20);
        while !done(app) {
            assert!(Instant::now() < until, "{what}: {}", app.message);
            app.poll_terminals();
            app.poll_tasks();
            app.poll_problems();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn tasks_run_in_order_report_problems_and_stop_after_a_failure() {
        let dir = std::env::temp_dir().join(format!("edittr-run-tasks-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".vscode")).unwrap();
        let dir = workspace::canonical(&dir).unwrap();
        std::fs::write(dir.join(".vscode/tasks.json"), TASKS).unwrap();
        std::fs::write(dir.join("main.c"), "int main;\n").unwrap();

        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx);
        let (writer, worker) = crate::settings::SettingsWriter::start();
        let startup = crate::session::Startup {
            root: None,
            file: None,
            restore: false,
            window: Default::default(),
        };
        let mut app = App::new(&cc, startup, Default::default(), writer, None);
        app.root = Some(dir.clone());

        app.run_build_task();
        run(&mut app, "build", |app| {
            app.terminals.tabs.iter().any(|tab| tab.name == "build" && !tab.term.running()) && app.tasks.runs.is_empty()
        });
        let build = app.terminals.tabs.iter().find(|tab| tab.name == "build").unwrap();
        assert_eq!(build.term.exit_code(), Some(Some(1)));
        assert_eq!(std::fs::read_to_string(dir.join("order")).unwrap(), "one\ntwo\n");
        run(&mut app, "problems", |app| app.problems.badge_count() == 1);
        let problem = &app.diagnostics_for(&dir.join("main.c"))[0];
        assert_eq!((problem.line, problem.col_start, problem.message.as_str()), (2, 6, "no such thing"));

        // "after" needs "build", which fails: it must not run. Tabs are reused, also in the editor.
        let build = app.terminals.tabs.iter().find(|tab| tab.name == "build").unwrap().id;
        app.move_terminal(build);
        app.run_task_by_label("after".into());
        run(&mut app, "after", |app| app.tasks.loading.is_none() && app.tasks.runs.is_empty());
        assert_eq!(std::fs::read_to_string(dir.join("order")).unwrap(), "one\ntwo\n");
        assert!(app.message.contains("failed"), "{}", app.message);
        assert_eq!(app.terminals.tabs.len(), 2);
        let again = app.terminals.tabs.iter().find(|tab| tab.name == "build").unwrap().id;
        assert!(again != build && matches!(app.tabs[..], [Tab::Terminal(id)] if id == again));
        app.move_terminal(again);
        assert!(app.tabs.is_empty());

        // Without its folder a task must not run somewhere else.
        app.run_task_by_label("lost".into());
        run(&mut app, "lost", |app| app.tasks.loading.is_none() && app.tasks.runs.is_empty());
        assert_eq!(std::fs::read_to_string(dir.join("order")).unwrap(), "one\ntwo\n");
        assert!(app.message.contains("no folder"), "{}", app.message);

        // A clicked file is found by the end of its path, at its line.
        std::fs::create_dir_all(dir.join("fw/Source")).unwrap();
        std::fs::write(dir.join("fw/Source/test.c"), "a\nb\nc\n").unwrap();
        app.open_terminal_file(app.terminals.tabs[0].id, "Source/test.c".into(), 2, 0);
        run(&mut app, "link", |app| !app.tabs.is_empty() || !app.open_jobs.is_empty());
        for _ in 0..400 {
            app.poll_background(&app.ctx.clone());
            if !app.tabs.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let Some(Tab::File(doc)) = app.tabs.first() else {
            panic!("not opened: {}", app.message)
        };
        assert_eq!((doc.path.clone(), doc.goto), (dir.join("fw/Source/test.c"), Some((4, 4))));

        // Closing the tab takes its problems away.
        let id = app.terminals.tabs.iter().find(|tab| tab.name == "build").unwrap().id;
        app.reveal_terminal(id, false);
        app.close_terminal();
        run(&mut app, "cleared", |app| app.problems.badge_count() == 0);
        drop(app);
        worker.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
