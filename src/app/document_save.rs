//! Asynchronous formatting and saving, coordinated against the live buffer version.
use super::{App, Confirm, Doc, Encoding, Tab, Vcs, background, receive};
use crate::{editor::buffer::Sel, editorconfig, formatter, watch::Changes};
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::Instant;

#[derive(Default)]
pub(super) struct DocumentSave {
    config: editorconfig::Cache,
    jobs: HashMap<PathBuf, Job>,
    batch: Option<SaveBatch>,
}

struct SaveBatch {
    ids: Vec<u64>,
    next: usize,
    active: Option<u64>,
    completion: Option<Confirm>,
    tabs: Vec<(u8, u64)>,
}

#[derive(Clone, Copy)]
enum Action {
    Save(SaveOptions),
    Format,
}

#[derive(Clone, Copy)]
struct SaveOptions {
    format: bool,
    trim: bool,
    final_newline: bool,
    crlf_override: Option<bool>,
}

#[derive(Clone, Copy)]
struct Request {
    id: u64,
    version: u64,
    action: Action,
}

struct Job {
    request: Request,
    pending: Option<Request>,
    phase: Phase,
}

enum Phase {
    Prepare(Option<Receiver<Prepared>>),
    Write {
        rx: Option<Receiver<std::io::Result<()>>>,
        text: String,
        crlf: bool,
        encoding: Encoding,
        warning: Option<String>,
    },
}

struct Prepared {
    formatted: Option<String>,
    /// `formatted` as replacements of the changed line blocks (keeps bookmarks and folds in place).
    format_edits: Vec<(Range<usize>, String)>,
    edits: Vec<(Range<usize>, String)>,
    warning: Option<String>,
    crlf: bool,
}

fn tab_identity(tab: &Tab) -> (u8, u64) {
    match tab {
        Tab::File(d) => (0, d.id),
        Tab::Terminal(id) => (1, *id),
        Tab::Large(v) => (2, (&**v as *const _) as usize as u64),
        Tab::Diff(v) => (3, (&**v as *const _) as usize as u64),
        Tab::FileHistory(v) => (4, (&**v as *const _) as usize as u64),
        Tab::Hex(v) => (5, (&**v as *const _) as usize as u64),
        Tab::Image(v) => (6, (&**v as *const _) as usize as u64),
        Tab::Stash(v) => (7, (&**v as *const _) as usize as u64),
        Tab::Graph => (8, 0),
        Tab::Settings => (9, 0),
    }
}

impl App {
    pub(super) fn save_batch_pending(&self) -> bool {
        self.document_save.batch.is_some()
    }

    pub(super) fn save_all(&mut self, completion: Option<Confirm>) {
        if self.document_save.batch.is_some() {
            return;
        }
        let ids = self
            .tabs
            .iter()
            .enumerate()
            .filter_map(|(index, tab)| match tab {
                Tab::File(doc)
                    if doc.dirty()
                        && completion.as_ref().is_none_or(|c| match c {
                            Confirm::CloseTabs(indices) => indices.contains(&index),
                            _ => true,
                        }) =>
                {
                    Some(doc.id)
                }
                _ => None,
            })
            .collect();
        let tabs = self.tabs.iter().map(tab_identity).collect();
        self.document_save.batch = Some(SaveBatch {
            ids,
            next: 0,
            active: None,
            completion,
            tabs,
        });
        self.advance_save_batch();
    }

    pub(super) fn cancel_save_batch(&mut self) {
        if let Some(batch) = self.document_save.batch.take() {
            self.confirm = batch.completion;
        }
    }

    fn advance_save_batch(&mut self) {
        let Some(mut batch) = self.document_save.batch.take() else { return };
        if matches!(batch.completion, Some(Confirm::CloseTabs(_))) && self.tabs.iter().map(tab_identity).ne(batch.tabs.iter().copied()) {
            self.message = "Tabs changed while saving. Close them again to continue.".into();
            return;
        }
        if let Some(id) = batch.active {
            let Some(doc) = self.tabs.iter().find_map(|tab| match tab {
                Tab::File(doc) if doc.id == id => Some(doc),
                _ => None,
            }) else {
                self.confirm = batch.completion;
                return;
            };
            if self.save_as_request == Some(id) || self.document_save.jobs.contains_key(&doc.path) {
                self.document_save.batch = Some(batch);
                return;
            }
            if doc.dirty() {
                self.confirm = batch.completion;
                return;
            }
            batch.active = None;
        }
        if let Some(&id) = batch.ids.get(batch.next) {
            batch.next += 1;
            batch.active = Some(id);
            self.document_save.batch = Some(batch);
            if let Some(index) = self.tabs.iter().position(|tab| matches!(tab, Tab::File(doc) if doc.id == id)) {
                self.save_doc(index);
            } else {
                self.cancel_save_batch();
            }
            return;
        }
        // Even a previously clean document can change while another is being written.
        let dirty = self.tabs.iter().enumerate().any(|(i, tab)| {
            let Tab::File(doc) = tab else { return false };
            doc.dirty()
                && match &batch.completion {
                    Some(Confirm::CloseTabs(indices)) => indices.contains(&i),
                    Some(_) => true,
                    None => batch.ids.contains(&doc.id),
                }
        });
        if dirty {
            self.message = "A file changed while saving. Save again to continue.".into();
            self.confirm = batch.completion;
            return;
        }
        if let Some(completion) = batch.completion {
            match completion {
                Confirm::CloseTabs(indices) => self.close_tabs(indices, true),
                Confirm::SwitchWorkspace(root) => self.switch_workspace_confirmed(root),
                Confirm::CloseFolder => self.close_folder(true),
                Confirm::Quit => {
                    self.quit_confirmed = true;
                    self.ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Close);
                }
                _ => {}
            }
        }
    }

    pub(super) fn document_action_pending(&self, matches: impl Fn(&Path) -> bool) -> bool {
        self.document_save.jobs.keys().any(|path| matches(path))
    }

    pub(super) fn save_active(&mut self) {
        let index = self.focused_document_index();
        self.save_doc(index);
    }

    /// Save tab `index`; an Untitled tab asks for a file name first.
    pub(super) fn save_doc(&mut self, index: usize) {
        if matches!(self.tabs.get(index), Some(Tab::File(doc)) if doc.path.starts_with(self.settings.notes_folder())) {
            // A note's title may have changed.
            self.notes_panel.mark_stale();
        }
        if matches!(self.tabs.get(index), Some(Tab::File(doc)) if doc.untitled) {
            self.request_save_as(index);
            return;
        }
        self.request_document_action(
            index,
            Action::Save(SaveOptions {
                format: self.settings.format_on_save,
                trim: self.settings.trim_trailing_whitespace_on_save,
                final_newline: self.settings.insert_final_newline_on_save,
                crlf_override: match self.tabs.get(index) {
                    Some(Tab::File(doc)) if doc.line_endings_explicit => Some(doc.crlf),
                    _ => None,
                },
            }),
        );
    }

    pub(super) fn save_with_encoding(&mut self, index: usize, encoding: Encoding) {
        let Some(Tab::File(doc)) = self.tabs.get_mut(index) else { return };
        if doc.encoding != encoding {
            doc.encoding = encoding;
            doc.version += 1;
            doc.edited_at = Some(Instant::now());
        }
        self.save_doc(index);
    }

    pub(super) fn change_line_endings(&mut self, index: usize, crlf: bool) {
        let Some(Tab::File(doc)) = self.tabs.get_mut(index) else { return };
        if doc.crlf != crlf || !doc.line_endings_explicit {
            doc.crlf = crlf;
            doc.line_endings_explicit = true;
            doc.version += 1;
            doc.edited_at = Some(Instant::now());
        }
    }

    pub(super) fn format_document(&mut self, index: usize) {
        self.request_document_action(index, Action::Format);
    }

    fn request_document_action(&mut self, index: usize, action: Action) {
        let Some(Tab::File(doc)) = self.tabs.get(index) else { return };
        let request = Request {
            id: doc.id,
            version: doc.version,
            action,
        };
        let path = doc.path.clone();
        if let Some(job) = self.document_save.jobs.get_mut(&path) {
            if matches!(action, Action::Save(_)) || job.pending.is_none() {
                job.pending = Some(request);
            }
        } else {
            self.start_document_action(path, request);
        }
    }

    fn start_document_action(&mut self, path: PathBuf, request: Request) {
        let Some(doc) = self
            .document_mut(request.id)
            .filter(|doc| doc.version == request.version && doc.path == path)
        else {
            return;
        };
        let (text, original_crlf) = (doc.text.clone(), doc.crlf);
        let (config, file) = (self.document_save.config.clone(), path.clone());
        let rx = background(&self.ctx, move || prepare(&file, text, original_crlf, request.action, &config));
        self.message = match request.action {
            Action::Save(_) => format!("Saving {}…", path.display()),
            Action::Format => format!("Formatting {}…", path.display()),
        };
        self.document_save.jobs.insert(
            path,
            Job {
                request,
                pending: None,
                phase: Phase::Prepare(Some(rx)),
            },
        );
    }

    pub(super) fn poll_document_saves(&mut self) {
        if self.document_save.jobs.is_empty() {
            self.advance_save_batch();
            return;
        }
        // Each path has at most one worker writing it, even if its tab is closed and reopened.
        let mut jobs = std::mem::take(&mut self.document_save.jobs);
        let mut queued = Vec::new();
        jobs.retain(|path, job| {
            if self.poll_document_job(path, job) {
                return true;
            }
            if let Some(request) = job.pending {
                queued.push((path.clone(), request));
            }
            false
        });
        self.document_save.jobs = jobs;
        for (path, request) in queued {
            self.start_document_action(path, request);
        }
        self.advance_save_batch();
    }

    fn poll_document_job(&mut self, path: &Path, job: &mut Job) -> bool {
        match &mut job.phase {
            Phase::Prepare(rx) => {
                let Some(prepared) = receive(rx) else {
                    if rx.is_none() {
                        self.message = format!("Worker stopped while preparing {}", path.display());
                    }
                    return rx.is_some();
                };
                let Some(doc) = self.document_mut(job.request.id) else {
                    return false;
                };
                if doc.version != job.request.version || doc.path != path {
                    self.message = format!("{} changed while preparing the file. Run the command again.", path.display());
                    return false;
                }
                if let Some(text) = prepared.formatted {
                    replace_buffer(doc, text, prepared.format_edits);
                }
                apply_whitespace_edits(doc, prepared.edits);
                let saving = matches!(job.request.action, Action::Save(_));
                if saving {
                    doc.crlf = prepared.crlf;
                    // Invalidate reads of the previous disk contents started before the write.
                    doc.version += 1;
                    doc.disk_version = doc.version;
                }
                if let Some(pending) = &mut job.pending
                    && pending.id == job.request.id
                    && pending.version == job.request.version
                {
                    pending.version = doc.version;
                }
                if saving {
                    let text = doc.text.clone();
                    let file = path.to_owned();
                    let snapshot = text.clone();
                    let (crlf, encoding) = (doc.crlf, doc.encoding);
                    let rx = background(&self.ctx, move || write_text(&file, &snapshot, crlf, encoding));
                    job.phase = Phase::Write {
                        rx: Some(rx),
                        text,
                        crlf,
                        encoding,
                        warning: prepared.warning,
                    };
                    return true;
                }
                self.message = prepared.warning.unwrap_or_else(|| format!("Formatted {}", path.display()));
            }
            Phase::Write {
                rx,
                text,
                crlf,
                encoding,
                warning,
            } => {
                let Some(result) = receive(rx) else {
                    if rx.is_none() {
                        self.message = format!("Save worker stopped for {}", path.display());
                    }
                    return rx.is_some();
                };
                self.message = match result {
                    Ok(()) => {
                        let svn = self.vcs == Some(Vcs::Svn);
                        if let Some(doc) = self.document_mut(job.request.id).filter(|doc| doc.path == path) {
                            doc.mark_saved(std::mem::take(text), *crlf, *encoding);
                            if svn {
                                doc.clear_blame();
                            }
                        }
                        let mut message = format!("Saved {}", path.display());
                        if let Some(warning) = warning {
                            message.push_str(" · ");
                            message.push_str(warning);
                        }
                        message
                    }
                    Err(err) => {
                        let mut message = format!("Save failed for {}: {err}", path.display());
                        if let Some(warning) = warning {
                            message.push_str(" · ");
                            message.push_str(warning);
                        }
                        message
                    }
                };
                self.activity.observe(&self.message);
                // A watcher event can arrive before the write's worker returns.
                // Recheck this path after the job is removed, including a reopened tab.
                self.pending_changes.paths.insert(path.to_owned());
                self.refresh_pending = true;
            }
        }
        false
    }

    pub(super) fn document_mut(&mut self, id: u64) -> Option<&mut Doc> {
        self.tabs.iter_mut().find_map(|tab| match tab {
            Tab::File(doc) if doc.id == id => Some(doc),
            _ => None,
        })
    }

    pub(super) fn writing_document(&self, path: &Path) -> bool {
        self.document_save
            .jobs
            .get(path)
            .is_some_and(|job| matches!(job.phase, Phase::Write { .. }))
    }

    pub(super) fn prime_editorconfig(&self, path: PathBuf) {
        self.load_editorconfigs(vec![path]);
    }

    pub(super) fn invalidate_editorconfigs(&self, changes: &Changes, watcher_rescan: bool) {
        if self.document_save.config.invalidate(&changes.paths, watcher_rescan) || changes.rescan {
            let paths = self.tabs.iter().filter_map(|tab| match tab {
                Tab::File(doc) => Some(doc.path.clone()),
                _ => None,
            });
            self.load_editorconfigs(paths.collect());
        }
    }

    fn load_editorconfigs(&self, paths: Vec<PathBuf>) {
        if !paths.is_empty() {
            let config = self.document_save.config.clone();
            // The worker populates the shared cache. There is no result to apply to a tab.
            drop(background(&self.ctx, move || {
                for path in paths {
                    config.load(&path);
                }
            }));
        }
    }

    /// Tab insertion is owned by the editor widget. Its rewrite can call this without file I/O.
    /// The .editorconfig indent for `path`, if it sets one.
    pub(crate) fn editorconfig_indent(&self, path: &Path) -> Option<String> {
        self.document_save.config.cached(path).explicit_indent()
    }
}

fn prepare(path: &Path, text: String, original_crlf: bool, action: Action, config: &editorconfig::Cache) -> Prepared {
    let mut warning = None;
    let mut formatted = None;
    if matches!(action, Action::Format | Action::Save(SaveOptions { format: true, .. })) {
        match formatter::format(path, &text) {
            Ok(Some(output)) => {
                let output = if output.contains("\r\n") {
                    output.replace("\r\n", "\n")
                } else {
                    output
                };
                if output != text {
                    formatted = Some(output);
                }
            }
            Ok(None) if matches!(action, Action::Format) => warning = Some(format!("No formatter for {}", path.display())),
            Err(error) => warning = Some(error),
            Ok(None) => {}
        }
    }
    let (edits, crlf) = if let Action::Save(options) = action {
        if formatted.is_none() && text.contains("\r\n") {
            formatted = Some(text.replace("\r\n", "\n"));
        }
        let properties = config.load(path);
        let edits = properties.whitespace_edits(path, formatted.as_deref().unwrap_or(&text), options.trim, options.final_newline);
        (edits, options.crlf_override.unwrap_or_else(|| properties.crlf(original_crlf)))
    } else {
        (Vec::new(), original_crlf)
    };
    Prepared {
        format_edits: formatted.as_deref().map_or_else(Vec::new, |new| line_edits(&text, new)),
        formatted,
        edits,
        warning,
        crlf,
    }
}

fn write_text(path: &Path, text: &str, crlf: bool, encoding: Encoding) -> std::io::Result<()> {
    let with_endings = crlf.then(|| text.replace('\n', "\r\n"));
    let text = with_endings.as_deref().unwrap_or(text);
    // Validate the entire conversion before opening the destination for writing.
    let bytes = if encoding == Encoding::Utf8 {
        std::borrow::Cow::Borrowed(text.as_bytes())
    } else {
        std::borrow::Cow::Owned(encoding.encode(text)?)
    };
    // On Windows, antivirus, Controlled Folder Access, OneDrive or an indexer can hold the
    // file for a moment or interrupt the write (sharing violation, "bad file descriptor"):
    // try again a few times before reporting it.
    let attempts = if cfg!(windows) { 4 } else { 1 };
    let mut attempt = 1;
    loop {
        match write_synced(path, &bytes) {
            Ok(()) => return Ok(()),
            Err(err) if attempt < attempts && retry_write(&err) => {
                std::thread::sleep(std::time::Duration::from_millis(150 * attempt));
                attempt += 1;
            }
            Err(err) if cfg!(windows) && attempts > 1 => {
                return Err(std::io::Error::new(
                    err.kind(),
                    format!(
                        "{err} (tried {attempt} times; antivirus, Controlled Folder Access or a sync app such as OneDrive may be blocking this file)"
                    ),
                ));
            }
            Err(err) => return Err(err),
        }
    }
}

/// Writes `bytes` over `path` and flushes it to disk, so a failed write is reported now.
fn write_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Write errors worth retrying: not a missing folder or text the encoding can't hold.
fn retry_write(err: &std::io::Error) -> bool {
    !matches!(
        err.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidData | std::io::ErrorKind::InvalidInput
    )
}

fn apply_whitespace_edits(doc: &mut Doc, edits: Vec<(Range<usize>, String)>) {
    if edits.is_empty() {
        return;
    }
    if let Some((anchor, cursor)) = doc.goto {
        let index = doc.ed.index(&doc.text, doc.version);
        doc.ed.sels = vec![Sel {
            anchor: index.char_to_byte(&doc.text, anchor),
            head: index.char_to_byte(&doc.text, cursor),
        }];
    }
    doc.ed.apply_edits(&mut doc.text, edits);
    doc.version += 1;
    doc.edited_at = Some(Instant::now());
    let selection = doc.ed.primary();
    doc.cursor = doc.text[..selection.head].chars().count();
    doc.anchor = doc.text[..selection.anchor].chars().count();
    if doc.goto.is_some() {
        doc.goto = Some((doc.anchor, doc.cursor));
    }
}

/// Replacements turning `old` into `new`, one per changed block of lines.
fn line_edits(old: &str, new: &str) -> Vec<(Range<usize>, String)> {
    let starts = |text: &str| {
        let mut starts: Vec<usize> = std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).collect();
        if starts.last() != Some(&text.len()) {
            starts.push(text.len());
        }
        starts
    };
    let (old_starts, new_starts) = (starts(old), starts(new));
    let byte = |starts: &[usize], line: usize| starts[line.min(starts.len() - 1)];
    let edits: Vec<(Range<usize>, String)> = crate::diff::changed_blocks(old, new)
        .into_iter()
        .map(|hunk| {
            let range = byte(&old_starts, hunk.old.start)..byte(&old_starts, hunk.old.end);
            let with = new[byte(&new_starts, hunk.new.start)..byte(&new_starts, hunk.new.end)].to_string();
            (range, with)
        })
        .collect();
    // Check (off the UI thread) that they rebuild `new` exactly; otherwise replace everything.
    let mut rebuilt = String::with_capacity(new.len());
    let mut at = 0;
    for (range, with) in &edits {
        rebuilt.push_str(&old[at..range.start]);
        rebuilt.push_str(with);
        at = range.end;
    }
    rebuilt.push_str(&old[at..]);
    if rebuilt == new { edits } else { Vec::new() }
}

fn replace_buffer(doc: &mut Doc, text: String, edits: Vec<(Range<usize>, String)>) {
    if doc.text == text {
        return;
    }
    let remap = |index| {
        let (mut line, mut column) = (0, 0);
        for ch in doc.text.chars().take(index) {
            if ch == '\n' {
                line += 1;
                column = 0;
            } else {
                column += 1;
            }
        }
        let mut start = 0;
        for (number, current) in text.split('\n').enumerate() {
            if number == line {
                return start + current.chars().take(column).count();
            }
            start += current.chars().count() + 1;
        }
        start - 1
    };
    (doc.cursor, doc.anchor) = (remap(doc.cursor), remap(doc.anchor));
    doc.goto = Some((doc.anchor, doc.cursor));
    if !edits.is_empty() {
        doc.ed.apply_edits(&mut doc.text, edits);
    } else {
        // The line diff gave up (timeout) or didn't match: replace everything.
        let len = doc.text.len();
        doc.ed.replace(&mut doc.text, 0..len, &text);
    }
    doc.version += 1;
    doc.edited_at = Some(Instant::now());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting_edits_only_the_changed_lines() {
        let old = "a\nb  \nc\nd\n";
        let new = "a\nb\nc\nd\ne";
        let edits = line_edits(old, new);
        assert_eq!(edits, [(2..6, "b\n".to_string()), (10..10, "e".to_string())]);
        assert!(line_edits("x", "x").is_empty());
    }
    use crate::commands::Command;
    use eframe::egui;
    use std::fs;
    use std::time::{Duration, SystemTime};

    fn fixture() -> (App, egui::Context, PathBuf, std::thread::JoinHandle<()>) {
        // Tests run in parallel: the clock alone can give two fixtures the same name.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos();
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("edittr-save-{}-{unique}-{n}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(".editorconfig"), "root=true\n").unwrap();
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let (writer, worker) = crate::settings::SettingsWriter::start();
        let startup = crate::session::Startup {
            root: None,
            file: None,
            restore: false,
            window: Default::default(),
        };
        (App::new(&cc, startup, Default::default(), writer, None), ctx, dir, worker)
    }

    fn wait(mut poll: impl FnMut() -> bool) {
        let until = Instant::now() + Duration::from_secs(5);
        while !poll() {
            assert!(Instant::now() < until, "background file operation timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn finish_save(app: &mut App) {
        wait(|| {
            app.poll_document_saves();
            app.document_save.jobs.is_empty()
        });
    }

    fn doc(app: &mut App) -> &mut Doc {
        match &mut app.tabs[0] {
            Tab::File(doc) => doc,
            _ => panic!("expected an editable tab"),
        }
    }

    #[test]
    fn opening_a_file_and_saving_the_focused_split_preserves_the_main_tab() {
        let (mut app, _, dir, worker) = fixture();
        let path = dir.join("right.txt");
        fs::write(&path, "before").unwrap();
        app.run_command(Command::OpenFile);
        let kind = app.open_request.take().unwrap();
        assert!(matches!(kind, crate::app::OpenKind::File));
        app.new_untitled();
        app.open_picked_path(kind, path.clone());
        wait(|| {
            app.poll_open_files();
            app.open_jobs.is_empty()
        });
        assert!(app.root.is_none());
        app.active = 0;
        app.show_in_split(1);
        app.split_focused = true;
        let Tab::File(right) = &mut app.tabs[1] else { panic!() };
        right.text = "after".into();
        right.version += 1;
        let id = right.id;
        app.run_command(Command::SaveAs);
        assert_eq!(app.save_as_request.take(), Some(id));
        app.run_command(Command::Save);
        finish_save(&mut app);
        assert_eq!(fs::read_to_string(&path).unwrap(), "after");
        assert!(app.save_as_request.is_none());
        assert!(doc(&mut app).untitled);
        drop(app);
        worker.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn new_edits_in_a_clean_tab_and_cancelled_save_as_prevent_close() {
        let (mut app, _, dir, worker) = fixture();
        app.new_untitled();
        doc(&mut app).text = "first".into();
        doc(&mut app).version += 1;
        app.save_all(Some(Confirm::Quit));
        assert!(app.save_as_request.take().is_some());
        app.cancel_save_batch();
        assert!(matches!(app.confirm.take(), Some(Confirm::Quit)));
        assert!(!app.quit_confirmed);
        app.retarget(0, dir.join("one.txt"));
        app.new_untitled();
        app.save_all(Some(Confirm::CloseTabs(vec![0, 1])));
        let Tab::File(second) = &mut app.tabs[1] else { panic!() };
        second.text = "late edit".into();
        second.version += 1;
        wait(|| {
            app.poll_document_saves();
            !app.save_batch_pending()
        });
        assert_eq!(app.tabs.len(), 2);
        assert!(matches!(app.confirm, Some(Confirm::CloseTabs(_))));
        drop(app);
        worker.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_all_waits_for_each_file_before_closing() {
        let (mut app, _, dir, worker) = fixture();
        for name in ["one.txt", "two.txt"] {
            let path = dir.join(name);
            app.add_file_tab(&path, "old".into(), false, Encoding::Utf8);
            let Tab::File(doc) = app.tabs.last_mut().unwrap() else { panic!() };
            doc.text = name.into();
            doc.version += 1;
        }
        app.save_all(Some(Confirm::CloseTabs(vec![0, 1])));
        assert_eq!(app.tabs.len(), 2);
        wait(|| {
            app.poll_document_saves();
            !app.save_batch_pending()
        });
        assert!(app.tabs.is_empty());
        assert_eq!(fs::read_to_string(dir.join("one.txt")).unwrap(), "one.txt");
        assert_eq!(fs::read_to_string(dir.join("two.txt")).unwrap(), "two.txt");
        drop(app);
        worker.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_save_and_new_edits_keep_tabs_open() {
        let (mut app, _, dir, worker) = fixture();
        let path = dir.join("missing").join("one.txt");
        app.add_file_tab(&path, "old".into(), false, Encoding::Utf8);
        doc(&mut app).text = "changed".into();
        doc(&mut app).version += 1;
        app.save_all(Some(Confirm::CloseTabs(vec![0])));
        wait(|| {
            app.poll_document_saves();
            !app.save_batch_pending()
        });
        assert!(matches!(app.confirm, Some(Confirm::CloseTabs(_))));
        assert!(doc(&mut app).dirty());
        app.confirm = None;
        fs::create_dir(dir.join("missing")).unwrap();
        app.save_all(Some(Confirm::CloseTabs(vec![0])));
        doc(&mut app).text = "newer edit".into();
        doc(&mut app).version += 1;
        wait(|| {
            app.poll_document_saves();
            !app.save_batch_pending()
        });
        assert_eq!(app.tabs.len(), 1);
        assert!(doc(&mut app).dirty());
        drop(app);
        worker.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn opens_and_saves_bom_and_legacy_files_with_selected_line_endings() {
        let (mut app, _, dir, worker) = fixture();
        fs::write(dir.join(".editorconfig"), "root=true\n[*]\nend_of_line=crlf\n").unwrap();
        for (encoding, bytes, content) in [
            (Encoding::Utf16Le, &b"\xff\xfe\xe9\0\r\0\n\0"[..], "é"),
            (Encoding::Utf16Be, &b"\xfe\xff\0\xe9\0\r\0\n"[..], "é"),
            (Encoding::Utf8Bom, &b"\xef\xbb\xbf\xc3\xa9\r\n"[..], "é"),
            (Encoding::Windows1252, &b"\x93\xe9\x94\r\n"[..], "“é”"),
        ] {
            let path = dir.join("text.txt");
            fs::write(&path, bytes).unwrap();
            app.open_file(&path);
            wait(|| {
                app.poll_open_files();
                app.open_jobs.is_empty()
            });
            let initial = doc(&mut app);
            assert_eq!(initial.encoding, encoding);
            assert_eq!(initial.text, format!("{content}\n"));
            assert!(initial.crlf);
            assert!(!initial.dirty());

            let old_version = initial.version;
            app.run_command(Command::ChangeLineEndings(false));
            assert!(doc(&mut app).version > old_version);
            assert!(doc(&mut app).dirty());
            app.run_command(Command::ChangeLineEndings(true));
            assert!(!doc(&mut app).dirty());
            app.run_command(Command::ChangeLineEndings(false));
            app.save_active();
            finish_save(&mut app);
            assert_eq!(fs::read(&path).unwrap(), encoding.encode(&format!("{content}\n")).unwrap());
            assert!(!doc(&mut app).dirty());

            app.run_command(Command::SaveWithEncoding(Encoding::Utf8));
            finish_save(&mut app);
            assert_eq!(fs::read(&path).unwrap(), format!("{content}\n").as_bytes());
            assert_eq!(doc(&mut app).encoding, Encoding::Utf8);
            assert!(!doc(&mut app).dirty());
            app.close_tab(0, false);
        }
        drop(app);
        worker.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reopens_with_explicit_decoder_and_rejects_lossy_saves() {
        let (mut app, _, dir, worker) = fixture();
        let path = dir.join("legacy.txt");
        let bytes = b"\x80\xe9";
        fs::write(&path, bytes).unwrap();
        app.open_file(&path);
        wait(|| {
            app.poll_open_files();
            app.open_jobs.is_empty()
        });
        assert_eq!(doc(&mut app).text, "€é");
        app.run_command(Command::ReopenWithEncoding(Encoding::Latin1));
        wait(|| {
            app.poll_open_files();
            app.reopen_jobs.is_empty()
        });
        assert_eq!(doc(&mut app).text, "\u{80}é");
        assert_eq!(doc(&mut app).encoding, Encoding::Latin1);
        assert!(!doc(&mut app).dirty());
        app.save_active();
        finish_save(&mut app);
        assert_eq!(fs::read(&path).unwrap(), bytes);

        let doc = doc(&mut app);
        doc.text.push('😀');
        doc.version += 1;
        app.run_command(Command::ReopenWithEncoding(Encoding::Windows1252));
        assert!(matches!(app.confirm.take(), Some(super::super::Confirm::ReopenEncoding(..))));
        app.save_active();
        finish_save(&mut app);
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert!(app.message.contains("cannot represent"));
        drop(app);
        worker.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_trimming_is_a_single_editor_undo_with_the_original_caret() {
        let (mut app, ctx, dir, worker) = fixture();
        let path = dir.join("note.md");
        fs::write(
            dir.join(".editorconfig"),
            "root=true\n[*]\ntrim_trailing_whitespace=true\ninsert_final_newline=true\n",
        )
        .unwrap();
        let original = format!("café  \nsecond \t\n{}last", "line \t\n".repeat(40));
        app.add_file_tab(&path, original.clone(), false, Encoding::Utf8);
        doc(&mut app).goto = Some((14, 14));
        let render = |app: &mut App, events| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    let Tab::File(doc) = &mut app.tabs[0] else { unreachable!() };
                    super::super::editor(ui, doc, &app.settings, None, &[], &[], 0, None, &[], &[]);
                },
            );
            output.textures_delta.clear();
        };
        render(&mut app, vec![]);
        app.save_doc(0);
        finish_save(&mut app);
        let saved = format!("café  \nsecond\n{}last\n", "line\n".repeat(40));
        assert_eq!(doc(&mut app).text, saved);
        assert_eq!(doc(&mut app).cursor, 13);
        assert!(!doc(&mut app).dirty());
        assert_eq!(fs::read_to_string(&path).unwrap(), saved);

        render(
            &mut app,
            vec![egui::Event::Key {
                key: egui::Key::Z,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            }],
        );
        assert_eq!(doc(&mut app).text, original);
        assert_eq!(doc(&mut app).cursor, 14);
        assert!(doc(&mut app).dirty());
        drop(app);
        worker.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn status_menus_offer_line_endings_and_encoding_actions() {
        let (mut app, ctx, dir, worker) = fixture();
        let path = dir.join("test.txt");
        fs::write(&path, b"line\n").unwrap();
        app.add_file_tab(&path, "line\n".into(), false, Encoding::Utf8);
        let mut time = 0.0;
        let mut render = |app: &mut App, events| {
            time += 0.1;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 400.0))),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ui| {
                    ui.horizontal(|ui| {
                        if let Some(command) = super::super::file_open::format_status(ui, doc(app)) {
                            app.run_command(command);
                        }
                    });
                },
            );
            output.textures_delta.clear();
            output.shapes
        };
        let position = |shapes: &[egui::epaint::ClippedShape], label: &str| {
            shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text() == label => Some(text.pos + egui::vec2(3.0, 3.0)),
                    _ => None,
                })
                .unwrap_or_else(|| {
                    let labels: Vec<_> = shapes
                        .iter()
                        .filter_map(|shape| match &shape.shape {
                            egui::Shape::Text(text) => Some(text.galley.text()),
                            _ => None,
                        })
                        .collect();
                    panic!("missing status label {label}. Visible: {labels:?}");
                })
        };
        let press = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let shapes = render(&mut app, vec![]);
        let mut click = |app: &mut App, pos| {
            render(app, vec![egui::Event::PointerMoved(pos)]);
            render(app, vec![press(pos, true)]);
            render(app, vec![press(pos, false)]);
            render(app, vec![])
        };

        let shapes = click(&mut app, position(&shapes, "LF"));
        let shapes = click(&mut app, position(&shapes, "CRLF"));
        assert!(doc(&mut app).crlf);
        assert!(doc(&mut app).dirty());
        let shapes = click(&mut app, position(&shapes, "UTF-8"));
        position(&shapes, "Reopen with encoding");
        let shapes = click(&mut app, position(&shapes, "Save with encoding"));
        click(&mut app, position(&shapes, "UTF-8 with BOM"));
        finish_save(&mut app);
        assert_eq!(fs::read(&path).unwrap(), b"\xef\xbb\xbfline\r\n");
        drop(app);
        worker.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }
}
