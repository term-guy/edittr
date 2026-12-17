use super::{App, Tab, Vcs, background, find::apply_text, project_files, receive};
use crate::{replace, search, workspace};
use eframe::egui;
use regex::Regex;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Receiver;

#[derive(Default)]
pub(super) struct SearchReplace {
    pub(super) shown: bool,
    pub(super) text: String,
    preparing: Option<Receiver<Result<Plan, String>>>,
    confirmation: Option<Plan>,
    writing: Option<Receiver<Outcome>>,
    writing_paths: HashSet<PathBuf>,
}

struct Request {
    root: PathBuf,
    opts: search::Options,
    ignored: Vec<String>,
    replacement: String,
    file: Option<String>,
}

struct BufferEdit {
    path: PathBuf,
    id: u64,
    version: u64,
    edit: replace::Edit,
    preview: Vec<String>,
    selected: bool,
}

struct DiskEdit {
    path: PathBuf,
    digest: [u8; 32],
    count: usize,
    preview: Vec<String>,
    selected: bool,
}

struct Plan {
    request: Request,
    re: Regex,
    buffers: Vec<BufferEdit>,
    disk: Vec<DiskEdit>,
    occurrences: usize,
    preview_index: usize,
}

impl Plan {
    fn selection(&self) -> (usize, usize) {
        self.buffers
            .iter()
            .filter(|e| e.selected)
            .map(|e| e.edit.count)
            .chain(self.disk.iter().filter(|e| e.selected).map(|e| e.count))
            .fold((0, 0), |(count, files), hits| (count + hits, files + 1))
    }

    fn select_all(&mut self, value: bool) {
        for e in &mut self.buffers {
            e.selected = value;
        }
        for e in &mut self.disk {
            e.selected = value;
        }
    }

    fn keep_selected(&mut self) {
        self.buffers.retain(|edit| edit.selected);
        self.disk.retain(|edit| edit.selected);
    }

    fn preview_ui(&mut self, ui: &mut egui::Ui) -> bool {
        let area = ui.ctx().content_rect();
        ui.set_width((area.width() - 48.0).clamp(200.0, 680.0));
        ui.heading("Preview replacements");
        ui.weak("Open files change in the editor. Other selected files are written to disk.");
        ui.horizontal(|ui| {
            if ui.small_button("Select all").clicked() {
                self.select_all(true);
            }
            if ui.small_button("Select none").clicked() {
                self.select_all(false);
            }
        });
        let row_height = ui.spacing().interact_size.y;
        let total = self.buffers.len() + self.disk.len();
        egui::ScrollArea::vertical()
            .id_salt("preview-files")
            .max_height((area.height() * 0.26).min(230.0))
            .show_rows(ui, row_height, total, |ui, range| {
                for i in range {
                    let (path, count, selected, scope) = if i < self.buffers.len() {
                        let item = &mut self.buffers[i];
                        (&item.path, item.edit.count, &mut item.selected, "Open")
                    } else {
                        let item = &mut self.disk[i - self.buffers.len()];
                        (&item.path, item.count, &mut item.selected, "Disk")
                    };
                    let name = path.strip_prefix(&self.request.root).unwrap_or(path).display().to_string();
                    ui.horizontal(|ui| {
                        ui.checkbox(selected, "").on_hover_text(format!("Include {name}"));
                        let button = egui::Button::selectable(i == self.preview_index, &name)
                            .shortcut_text(format!("{scope} · {count}"))
                            .truncate();
                        if ui
                            .add_sized([ui.available_width(), row_height], button)
                            .on_hover_text(&name)
                            .clicked()
                        {
                            self.preview_index = i;
                        }
                    });
                }
            });
        ui.separator();
        let index = self.preview_index;
        let (path, preview) = if index < self.buffers.len() {
            let item = &self.buffers[index];
            (&item.path, &item.preview)
        } else {
            let item = &self.disk[index - self.buffers.len()];
            (&item.path, &item.preview)
        };
        ui.add(egui::Label::new(path.strip_prefix(&self.request.root).unwrap_or(path).display().to_string()).truncate());
        egui::ScrollArea::both()
            .id_salt(("preview-lines", path))
            .max_height((area.height() * 0.32).min(260.0))
            .show(ui, |ui| {
                for line in preview {
                    ui.monospace(line);
                }
            });
        ui.separator();
        let (count, files) = self.selection();
        ui.label(format!("{count} of {} matches selected across {files} files", self.occurrences));
        ui.horizontal(|ui| {
            if ui.button("Cancel").clicked() {
                ui.close();
            }
            ui.add_enabled(files > 0, egui::Button::new("Replace selected")).clicked()
        })
        .inner
    }
}

#[derive(Default)]
struct Outcome {
    occurrences: usize,
    files: usize,
    failed: usize,
    error: Option<String>,
}

impl SearchReplace {
    pub(super) fn busy(&self) -> bool {
        self.preparing.is_some() || self.confirmation.is_some() || self.writing.is_some()
    }

    pub(super) fn confirming(&self) -> bool {
        self.confirmation.is_some()
    }

    pub(super) fn is_writing(&self, path: &Path) -> bool {
        self.writing_paths.contains(path)
    }

    pub(super) fn status(&self, ui: &mut egui::Ui) {
        if self.preparing.is_some() {
            ui.weak("Counting replacements…");
        } else if self.writing.is_some() {
            ui.weak("Replacing in files…");
        }
    }
}

impl App {
    pub(super) fn can_replace_in_files(&self) -> bool {
        !self.search_replace.busy()
            && !self.search.opts.query.is_empty()
            && self.search.opts == self.search.searched
            && self.search.rx.is_none()
            && self.search.error.is_none()
            && self.search.total > 0
    }

    pub(super) fn start_project_replace(&mut self, file: Option<String>) {
        if !self.can_replace_in_files() {
            return;
        }
        let Some(root) = self.root.clone() else { return };
        let request = Request {
            root,
            opts: self.search.opts.clone(),
            ignored: self.ignored.clone(),
            replacement: self.search_replace.text.clone(),
            file,
        };
        let vcs = self.project_vcs();
        let open = self
            .tabs
            .iter()
            .filter_map(|tab| {
                let Tab::File(doc) = tab else { return None };
                let rel = workspace::relative_path(&request.root, &doc.path)?;
                request
                    .covers_file(&rel)
                    .then(|| (rel, (doc.path.clone(), doc.id, doc.version, doc.text.clone())))
            })
            .collect();
        self.search_replace.preparing = Some(background(&self.ctx, move || prepare(request, vcs, open)));
    }

    pub(super) fn poll_project_replace(&mut self, ctx: &egui::Context) {
        self.finish_disk_replacements(ctx);
        match receive(&mut self.search_replace.preparing) {
            Some(Ok(plan)) if self.replace_request_current(&plan.request) => {
                if plan.occurrences == 0 {
                    self.message = "No replaceable matches found".into();
                    self.start_search(ctx);
                } else {
                    self.search_replace.confirmation = Some(plan);
                }
            }
            Some(Ok(_)) => self.message = "Search changed while counting replacements".into(),
            Some(Err(err)) => self.message = err,
            None => {}
        }
    }

    pub(super) fn project_replace_modal(&mut self, ctx: &egui::Context) {
        let Some(plan) = &mut self.search_replace.confirmation else {
            return;
        };
        let modal = egui::Modal::new(egui::Id::unique("replace-in-files")).show(ctx, |ui| plan.preview_ui(ui));
        if modal.inner {
            let mut plan = self.search_replace.confirmation.take().unwrap();
            plan.keep_selected();
            self.apply_project_replace(ctx, plan);
        } else if modal.should_close() {
            self.search_replace.confirmation = None;
        }
    }

    fn replace_request_current(&self, request: &Request) -> bool {
        self.root.as_ref() == Some(&request.root)
            && self.search.opts == request.opts
            && self.ignored == request.ignored
            && self.search_replace.text == request.replacement
    }

    fn apply_project_replace(&mut self, ctx: &egui::Context, plan: Plan) {
        let request_current = self.replace_request_current(&plan.request);
        let mut open: HashMap<_, _> = self
            .tabs
            .iter_mut()
            .filter_map(|tab| match tab {
                Tab::File(doc) => Some((doc.path.clone(), doc)),
                _ => None,
            })
            .collect();
        if !request_current
            || plan.buffers.iter().any(|edit| {
                open.get(&edit.path)
                    .is_none_or(|doc| doc.id != edit.id || doc.version != edit.version)
            })
            || plan.disk.iter().any(|edit| open.contains_key(&edit.path))
        {
            self.message = "Search or open files changed. Run replace again.".into();
            self.start_search(ctx);
            return;
        }
        let mut outcome = Outcome::default();
        for edit in plan.buffers {
            apply_text(open.remove(&edit.path).unwrap(), edit.edit.text, edit.edit.char_len);
            outcome.occurrences += edit.edit.count;
            outcome.files += 1;
        }
        if plan.disk.is_empty() {
            self.report_project_replace(ctx, outcome);
        } else {
            self.search_replace.writing_paths = plan.disk.iter().map(|edit| edit.path.clone()).collect();
            self.search_replace.writing = Some(background(&self.ctx, move || {
                write_replacements(&plan.request, &plan.re, plan.disk, outcome)
            }));
        }
    }

    fn finish_disk_replacements(&mut self, ctx: &egui::Context) {
        if let Some(outcome) = receive(&mut self.search_replace.writing) {
            self.report_project_replace(ctx, outcome);
        }
        if self.search_replace.writing.is_none() {
            self.search_replace.writing_paths.clear();
        }
    }

    fn report_project_replace(&mut self, ctx: &egui::Context, outcome: Outcome) {
        self.message = format!("Replaced {} occurrences in {} files", outcome.occurrences, outcome.files);
        if let Some(err) = outcome.error {
            self.message.push_str(&format!(" ({} failed: {err})", outcome.failed));
        }
        self.start_search(ctx);
    }
}

impl Request {
    fn covers_file(&self, rel: &str) -> bool {
        self.file.as_deref().is_none_or(|file| file == rel) && !workspace::is_ignored(rel, &self.ignored)
    }
}

fn prepare(request: Request, vcs: Option<Vcs>, mut open: HashMap<String, (PathBuf, u64, u64, String)>) -> Result<Plan, String> {
    let re = search::build_regex(&request.opts)?;
    let filter = search::PathFilter::new(&request.opts)?;
    let mut files = match &request.file {
        Some(rel) => vec![rel.clone()],
        None => project_files(&request.root, vcs, &request.ignored),
    };
    files.extend(open.keys().cloned());
    files.sort_unstable();
    files.dedup();

    let mut buffers = Vec::new();
    let mut disk = Vec::new();
    let mut occurrences = 0;
    for rel in files {
        if !request.covers_file(&rel) || !filter.allows(&rel) {
            continue;
        }
        let path = request.root.join(&rel);
        let lang = search::lang_of(&rel);
        let mut preview = Vec::new();
        let mut build_edit =
            |text: &str| replace::plan_project_edit(text, &re, &request.opts, &request.replacement, &lang, Some(&mut preview));
        if let Some((path, id, version, text)) = open.remove(&rel) {
            if let Some(edit) = build_edit(&text) {
                occurrences += edit.count;
                buffers.push(BufferEdit {
                    path,
                    id,
                    version,
                    edit,
                    preview,
                    selected: true,
                });
            }
        } else if validate_disk_file(&request.root, &path).is_ok()
            && let Some(bytes) = search::read_searchable(&path)
            && let Ok(text) = std::str::from_utf8(&bytes)
            && let Some(edit) = build_edit(text)
        {
            let count = edit.count;
            occurrences += count;
            disk.push(DiskEdit {
                path,
                digest: Sha256::digest(&bytes).into(),
                count,
                preview,
                selected: true,
            });
        }
    }
    Ok(Plan {
        request,
        re,
        buffers,
        disk,
        occurrences,
        preview_index: 0,
    })
}

fn validate_disk_file(root: &Path, path: &Path) -> io::Result<()> {
    if path.starts_with(root) && workspace::canonical(path)? == path && fs::symlink_metadata(path)?.is_file() {
        Ok(())
    } else {
        Err(io::Error::other("Expected a regular file inside the project"))
    }
}

fn write_replacements(request: &Request, re: &Regex, disk: Vec<DiskEdit>, mut outcome: Outcome) -> Outcome {
    for item in disk {
        let result = (|| {
            let original = read_unchanged(&request.root, &item)?;
            let text = std::str::from_utf8(&original).map_err(io::Error::other)?;
            let lang = search::lang_of(&item.path.to_string_lossy());
            if let Some(edit) = replace::project_edit(text, re, &request.opts, &request.replacement, &lang)
                && edit.text != text
            {
                write_atomic(&request.root, &item, &edit.text)?;
            }
            Ok::<_, io::Error>(())
        })();
        match result {
            Ok(()) => {
                outcome.occurrences += item.count;
                outcome.files += 1;
            }
            Err(err) => {
                outcome.failed += 1;
                outcome.error.get_or_insert_with(|| format!("{}: {err}", item.path.display()));
            }
        }
    }
    outcome
}

fn read_unchanged(root: &Path, item: &DiskEdit) -> io::Result<Vec<u8>> {
    validate_disk_file(root, &item.path)?;
    let bytes = search::read_searchable(&item.path).ok_or_else(|| io::Error::other("File is no longer readable as text"))?;
    if <[u8; 32]>::from(Sha256::digest(&bytes)) != item.digest {
        return Err(io::Error::other("File changed after matches were counted"));
    }
    Ok(bytes)
}

fn write_atomic(root: &Path, item: &DiskEdit, text: &str) -> io::Result<()> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    let permissions = fs::metadata(&item.path)?.permissions();
    if permissions.readonly() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "File is read-only"));
    }
    let suffix = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let temp = item
        .path
        .with_file_name(format!(".edittr-replace-{}-{suffix}.tmp", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    let written = file.write_all(text.as_bytes()).and_then(|()| file.set_permissions(permissions));
    drop(file);
    let result = written.and_then(|()| {
        // The file can change while expanding the replacement or staging the write.
        read_unchanged(root, item)?;
        fs::rename(&temp, &item.path)
    });
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_bounds_unicode_and_additional_lines() {
        let opts = search::Options {
            query: "old".into(),
            ..Default::default()
        };
        let re = search::build_regex(&opts).unwrap();
        let text = format!("{}old\nold\nold", "猫".repeat(200));
        let mut lines = Vec::new();
        replace::plan_project_edit(&text, &re, &opts, "new\ninserted", "", Some(&mut lines)).unwrap();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains('…'));
        assert!(lines[1].contains("− old\n+ new\ninserted"));
        for count in [20, 30] {
            lines.clear();
            replace::plan_project_edit(&"old\n".repeat(count), &re, &opts, "new", "", Some(&mut lines)).unwrap();
            assert_eq!(lines.len(), count.min(21));
        }
    }

    #[test]
    fn plans_unlimited_replacements_with_the_search_filters_and_open_buffers() {
        let root = std::env::temp_dir().join(format!("edittr-replace-test-{}", std::process::id()));
        fs::create_dir_all(root.join("ignored")).unwrap();
        let root = root.canonicalize().unwrap();
        let open_path = root.join("open.txt");
        let closed = root.join("closed.txt");
        let changed = root.join("changed.txt");
        let many = "word\r\n".repeat(1001);
        fs::write(&closed, &many).unwrap();
        fs::write(&changed, "word").unwrap();
        fs::write(&open_path, "disk word").unwrap();
        fs::write(root.join("ignored/untouched.txt"), "word").unwrap();
        fs::write(root.join("excluded.txt"), "word").unwrap();
        fs::write(root.join("other.rs"), "word").unwrap();

        let mut plan = prepare(
            Request {
                root: root.clone(),
                opts: search::Options {
                    query: r"^(word)$".into(),
                    regex: true,
                    include: "*.txt".into(),
                    exclude: "excluded.txt".into(),
                    ..Default::default()
                },
                ignored: vec!["ignored".into()],
                replacement: "<$1>".into(),
                file: None,
            },
            None,
            HashMap::from([("open.txt".into(), (open_path.clone(), 1, 2, "unsaved\nword".into()))]),
        )
        .unwrap();
        assert_eq!(plan.occurrences, 1003);
        assert_eq!(plan.disk.len(), 2);
        assert_eq!(plan.buffers.len(), 1);
        assert_eq!(plan.buffers[0].edit.text, "unsaved\n<word>");
        // Selection totals count only checked files, including unsaved buffers.
        assert_eq!(plan.selection(), (1003, 3));
        plan.disk[0].selected = false;
        assert_eq!(plan.selection(), (plan.occurrences - plan.disk[0].count, 2));
        plan.select_all(false);
        assert_eq!(plan.selection(), (0, 0));
        plan.select_all(true);
        plan.buffers[0].selected = false;
        plan.keep_selected();
        assert_eq!(plan.selection(), (1002, 2));
        assert!(plan.buffers.is_empty());

        assert_eq!(fs::read_to_string(&closed).unwrap(), many);

        // A disk edit made after confirmation was prepared must survive.
        fs::write(&changed, "external edit").unwrap();
        let outcome = write_replacements(&plan.request, &plan.re, plan.disk, Outcome::default());
        assert_eq!((outcome.occurrences, outcome.files, outcome.failed), (1001, 1, 1));
        assert_eq!(fs::read_to_string(&closed).unwrap(), "<word>\r\n".repeat(1001));
        assert_eq!(fs::read_to_string(&changed).unwrap(), "external edit");
        assert_eq!(fs::read_to_string(&open_path).unwrap(), "disk word");
        fs::remove_dir_all(root).unwrap();
    }
}
