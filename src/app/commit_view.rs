use super::diff_edit::{Goto, PaneCx, read_only_comparison};
use super::find::Find;
use super::{DiffSource, DiffTab, background, diff_colors, receive};
use crate::editor::highlights::Highlight;
use crate::git::{self, Commit};
use crate::graph::{primary_text_color, secondary_text_color};
use crate::icons as ic;
use crate::settings::Settings;
use crate::tree::{self, Row};
use crate::vcs::Vcs;
use eframe::egui::{self, RichText};
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;

#[derive(Clone)]
struct Change {
    path: String,
    old_path: Option<String>,
    code: char,
}

struct Files {
    changes: Vec<Change>,
    svn_url: Option<url::Url>,
    untracked: Option<(usize, String)>,
    rows: Vec<Row>,
    visible: Vec<usize>,
    selected: Option<usize>,
}

impl Files {
    fn new(changes: Vec<Change>, svn_url: Option<url::Url>) -> Self {
        let paths: Vec<_> = changes.iter().map(|change| change.path.as_str()).collect();
        let rows = tree::layout(&paths, &HashSet::new());
        let selected = rows.iter().find_map(|row| match row {
            Row::File { index, .. } => Some(*index),
            Row::Folder { .. } => None,
        });
        let visible = (0..rows.len()).collect();
        Self {
            changes,
            svn_url,
            untracked: None,
            rows,
            visible,
            selected,
        }
    }

    fn toggle_folder(&mut self, index: usize) {
        let Row::Folder { collapsed, .. } = &mut self.rows[index] else {
            return;
        };
        *collapsed = !*collapsed;

        self.visible.clear();
        let mut hidden_below = None;
        for (index, row) in self.rows.iter().enumerate() {
            let depth = match row {
                Row::Folder { depth, .. } | Row::File { depth, .. } => *depth,
            };
            if hidden_below.is_some_and(|parent| depth > parent) {
                continue;
            }
            self.visible.push(index);
            hidden_below = match row {
                Row::Folder { collapsed: true, .. } => Some(depth),
                _ => None,
            };
        }
    }

    fn tree(&mut self, ui: &mut egui::Ui, hash: &str) {
        let row_height = ui.text_style_height(&egui::TextStyle::Body) + 2.0 * ui.spacing().button_padding.y;
        let (added, removed) = diff_colors(ui.visuals().dark_mode);
        let mut folder = None;
        egui::ScrollArea::vertical().id_salt(hash).auto_shrink([false, false]).show_rows(
            ui,
            row_height,
            self.visible.len(),
            |ui, visible| {
                for &row_index in &self.visible[visible] {
                    let row = &self.rows[row_index];
                    let (depth, selected, label, change) = match row {
                        Row::Folder {
                            depth, label, collapsed, ..
                        } => {
                            let (caret, icon) = if *collapsed {
                                (ic::CARET_RIGHT, ic::FOLDER)
                            } else {
                                (ic::CARET_DOWN, ic::FOLDER_OPEN)
                            };
                            (*depth, false, format!("{caret} {icon} {label}"), None)
                        }
                        Row::File { depth, index } => {
                            let change = &self.changes[*index];
                            let name = change.path.rsplit('/').next().unwrap_or(&change.path).replace(['\n', '\r'], " ");
                            let color = match change.code {
                                'A' => added,
                                'D' => removed,
                                'R' | 'C' => ui.visuals().hyperlink_color,
                                _ => ui.visuals().warn_fg_color,
                            };
                            (*depth, self.selected == Some(*index), name, Some((change, color)))
                        }
                    };
                    ui.horizontal(|ui| {
                        ui.add_space(depth as f32 * 12.0);
                        if let Some((change, color)) = change {
                            ui.label(RichText::new(change.code.to_string()).monospace().color(color));
                        }
                        let response = ui.add_sized(
                            [ui.available_width(), row_height],
                            // The empty right text takes the spare width, so the label stays on the left.
                            egui::Button::selectable(selected, label).right_text("").truncate(),
                        );
                        let response = if let Some((change, _)) = change {
                            response.on_hover_text(match &change.old_path {
                                Some(old) => format!("{old} → {}", change.path),
                                None => change.path.clone(),
                            })
                        } else {
                            response
                        };
                        if response.clicked() {
                            match row {
                                Row::Folder { .. } => folder = Some(row_index),
                                Row::File { index, .. } => self.selected = Some(*index),
                            }
                        }
                    });
                }
            },
        );
        if let Some(index) = folder {
            self.toggle_folder(index);
        }
    }
}

type LoadedFiles = Result<Files, String>;
type FileKey = (String, String);
type LoadedDiff = Result<DiffTab, String>;

#[derive(Default)]
pub(super) struct CommitView {
    /// What is shown (`Shown::key`).
    key: String,
    files: Option<LoadedFiles>,
    list_rx: Option<Receiver<(String, LoadedFiles)>>,
    diff_rx: Option<Receiver<(FileKey, LoadedDiff)>>,
    // Most recent selection first. Bound the retained parsed patches.
    diffs: VecDeque<(FileKey, LoadedDiff)>,
    inline: bool,
    /// Show the whole file instead of only the changes (patches have the whole file).
    full_file: bool,
    /// Ctrl+F in the shown comparison.
    find: Find,
}

/// What the views need from the app to show a comparison with the editor.
pub(super) struct ViewCx<'a> {
    pub(super) settings: &'a Settings,
    pub(super) highlights: &'a [Highlight],
}

#[derive(Clone, Copy)]
enum Shown<'a> {
    Commit(&'a Commit),
    Stash(&'a Commit),
    Compare { from: &'a Commit, to: &'a Commit },
}

impl<'a> Shown<'a> {
    /// Tells the cached files and diffs apart: a comparison never shares them with a commit.
    fn key(self) -> Cow<'a, str> {
        match self {
            Self::Commit(commit) | Self::Stash(commit) => commit.hash.as_str().into(),
            Self::Compare { from, to } => format!("{}..{}", from.hash, to.hash).into(),
        }
    }

    /// The revisions to compare. Without an old one: what the new one changed by itself (Git's
    /// root commits, and every Subversion revision: its parent is only the one before it in the log).
    fn revisions(self, vcs: Vcs) -> (Option<&'a str>, &'a str) {
        match self {
            Self::Commit(commit) | Self::Stash(commit) => {
                let parent = commit.parents.first().filter(|_| vcs == Vcs::Git);
                (parent.map(String::as_str), &commit.hash)
            }
            Self::Compare { from, to } => (Some(&from.hash), &to.hash),
        }
    }

    fn header(self, ui: &mut egui::Ui) {
        match self {
            Self::Commit(commit) | Self::Stash(commit) => {
                egui::ScrollArea::vertical()
                    .id_salt(("commit header", &commit.hash))
                    .max_height(76.0)
                    .show(ui, |ui| {
                        let vis = ui.visuals();
                        let header = RichText::new(format!("{}  •  {}  •  {}", commit.hash, commit.author, commit.date))
                            .color(secondary_text_color(vis));
                        let message = RichText::new(&commit.message).color(primary_text_color(vis));
                        ui.add(egui::Label::new(header).selectable(true));
                        ui.add(egui::Label::new(message).selectable(true));
                    });
            }
            Self::Compare { from, to } => {
                let (added, removed) = diff_colors(ui.visuals().dark_mode);
                for (side, color, commit) in [("Old", removed, from), ("New", added, to)] {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(side).monospace().strong().color(color));
                        let text = format!(
                            "{}  •  {}  •  {}  •  {}",
                            commit.short_hash, commit.date, commit.author, commit.subject
                        );
                        let text = RichText::new(text).color(primary_text_color(ui.visuals()));
                        ui.add(egui::Label::new(text).selectable(true).truncate());
                    });
                }
            }
        }
    }
}

/// Ctrl/Cmd+click in a comparison: (the file, the text clicked in, char index).
pub(super) type Definition = (PathBuf, String, usize);

impl CommitView {
    /// The file list or a file's diff is still loading.
    #[cfg(feature = "tour")]
    pub(super) fn loading(&self) -> bool {
        self.list_rx.is_some() || self.diff_rx.is_some()
    }

    pub(super) fn clear_selection(&mut self) {
        self.key.clear();
        self.files = None;
    }

    pub(super) fn poll(&mut self) -> Option<String> {
        let mut error = None;
        if let Some((key, files)) = receive(&mut self.list_rx)
            && key == self.key
        {
            error = files.as_ref().err().cloned();
            self.files = Some(files);
        }
        if let Some(diff) = receive(&mut self.diff_rx) {
            error = diff.1.as_ref().err().cloned().or(error);
            self.diffs.push_front(diff);
            self.diffs.truncate(24);
        }
        error
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui, commit: &Commit, root: &Path, vcs: Vcs, cx: &ViewCx) -> Option<Definition> {
        self.show_detail(ui, Shown::Commit(commit), root, vcs, cx)
    }

    pub(super) fn show_stash(&mut self, ui: &mut egui::Ui, commit: &Commit, root: &Path, cx: &ViewCx) -> Option<Definition> {
        self.show_detail(ui, Shown::Stash(commit), root, Vcs::Git, cx)
    }

    /// What changes from `from` (the old side) to `to` (the new side), whatever is between them.
    pub(super) fn show_compare(
        &mut self,
        ui: &mut egui::Ui,
        from: &Commit,
        to: &Commit,
        root: &Path,
        vcs: Vcs,
        cx: &ViewCx,
    ) -> Option<Definition> {
        self.show_detail(ui, Shown::Compare { from, to }, root, vcs, cx)
    }

    /// Ctrl+F: find in the shown comparison (its focused pane, or the inline patch).
    pub(super) fn open_find(&mut self) {
        if let Some((_, Ok(diff))) = self.diffs.front_mut()
            && let Some(doc) = diff.find_target()
        {
            self.find.open_for(doc, false);
        }
    }

    /// The shown change's focused pane (or inline patch): what Ctrl+F and Ctrl+G act on.
    pub(super) fn focused_doc(&mut self) -> Option<&mut super::Doc> {
        match self.diffs.front_mut() {
            Some((_, Ok(diff))) => diff.find_target(),
            _ => None,
        }
    }

    fn show_detail(&mut self, ui: &mut egui::Ui, shown: Shown, root: &Path, vcs: Vcs, cx: &ViewCx) -> Option<Definition> {
        let key = shown.key();
        if self.key != key {
            self.clear_selection();
            self.key = key.into_owned();
        }
        let (old, new) = shown.revisions(vcs);
        shown.header(ui);
        ui.separator();

        let Some(files) = &mut self.files else {
            ui.colored_label(secondary_text_color(ui.visuals()), "Loading changed files…");
            if self.list_rx.is_none() {
                let (root, key) = (root.to_owned(), self.key.clone());
                let (hash, parent) = (new.to_owned(), old.map(str::to_owned));
                let untracked = match shown {
                    Shown::Stash(commit) => commit.parents.get(2).cloned(),
                    _ => None,
                };
                self.list_rx = Some(background(ui.ctx(), move || {
                    let files = match untracked {
                        Some(untracked) => load_stash_files(&root, &hash, parent.as_deref(), untracked),
                        None => load_files(&root, vcs, &hash, parent.as_deref()),
                    };
                    (key, files)
                }));
            }
            return None;
        };
        let files = match files {
            Ok(files) => files,
            Err(error) => {
                ui.label(error.as_str());
                if ui.button("Retry").clicked() {
                    self.files = None;
                }
                return None;
            }
        };
        if files.changes.is_empty() {
            ui.colored_label(secondary_text_color(ui.visuals()), "No changed files.");
            return None;
        }

        egui::Panel::left("commit_files")
            .resizable(true)
            .default_size(220.0)
            .size_range(100.0..=(ui.available_width() * 0.55).max(100.0))
            .show(ui, |ui| files.tree(ui, &self.key));

        egui::CentralPanel::no_frame()
            .show(ui, |ui| self.show_diff(ui, old, new, root, cx))
            .inner
    }

    fn show_diff(&mut self, ui: &mut egui::Ui, old: Option<&str>, new: &str, root: &Path, cx: &ViewCx) -> Option<Definition> {
        let Some(Ok(files)) = &self.files else { return None };
        let index = files.selected?;
        let change = &files.changes[index];
        let (shown, hash, parent) = match &files.untracked {
            Some((start, hash)) if index >= *start => (hash.as_str(), hash.as_str(), None),
            _ => (self.key.as_str(), new, old),
        };
        let key = (shown, change.path.as_str());
        let cached = self.diffs.iter().position(|(k, _)| (k.0.as_str(), k.1.as_str()) == key);
        if let Some(cached) = cached
            && cached != 0
        {
            let entry = self.diffs.remove(cached).unwrap();
            self.diffs.push_front(entry);
        }
        if cached.is_some() {
            let (_, diff) = self.diffs.front_mut().unwrap();
            match diff {
                Ok(diff) => {
                    diff.inline = self.inline;
                    let mut changes_only = !self.full_file;
                    let mut pane_cx = PaneCx {
                        settings: cx.settings,
                        highlights: cx.highlights,
                        find: &mut self.find,
                        dialog_open: false,
                    };
                    let goto = ui
                        .push_id(key, |ui| read_only_comparison(ui, diff, &mut changes_only, &mut pane_cx))
                        .inner;
                    self.inline = diff.inline;
                    self.full_file = !changes_only;
                    return match goto {
                        Some(Goto::Text(text, idx)) => Some((diff.path.clone(), text, idx)),
                        _ => None,
                    };
                }
                Err(error) => {
                    ui.label(error.as_str());
                    if ui.button("Retry").clicked() {
                        self.diffs.pop_front();
                    }
                }
            }
        } else {
            ui.colored_label(secondary_text_color(ui.visuals()), "Loading file changes…");
            if self.diff_rx.is_none() {
                let (root, hash, parent) = (root.to_owned(), hash.to_owned(), parent.map(str::to_owned));
                let shown = shown.to_owned();
                let (change, svn_url) = (change.clone(), files.svn_url.clone());
                self.diff_rx = Some(background(ui.ctx(), move || {
                    let diff = load_diff(&root, svn_url, &hash, parent.as_deref(), &change).map(|patch| {
                        DiffTab::new(
                            change.path.clone(),
                            root.join(&change.path),
                            &patch,
                            DiffSource::Commit,
                            false,
                            false,
                        )
                    });
                    ((shown, change.path), diff)
                }));
            }
        }
        None
    }
}

fn git_patch(root: &Path, hash: &str, parent: Option<&str>, options: &[&str], paths: &[&str]) -> Result<String, String> {
    let mut args = vec![
        "--literal-pathspecs",
        "diff-tree",
        "-r",
        "--root",
        "--no-commit-id",
        "--no-color",
        "--no-ext-diff",
        "-M",
    ];
    args.extend_from_slice(options);
    args.extend(parent);
    args.push(hash);
    args.push("--");
    args.extend_from_slice(paths);
    git::run(root, &args)
}

fn git_changes(output: &str) -> Result<Vec<Change>, String> {
    let mut fields = output.split_terminator('\0');
    let mut changes = Vec::new();
    while let Some(status) = fields.next() {
        let mut field = || fields.next().filter(|s| !s.is_empty()).ok_or("Invalid Git name-status output");
        let code = status.chars().next().ok_or("Invalid Git name-status output")?;
        let first_path = field()?.to_owned();
        let (old_path, path) = if matches!(code, 'R' | 'C') {
            (Some(first_path), field()?.to_owned())
        } else {
            (None, first_path)
        };
        changes.push(Change { path, old_path, code });
    }
    Ok(changes)
}

#[derive(Deserialize)]
struct SvnLog {
    #[serde(rename = "logentry")]
    entry: SvnEntry,
}

#[derive(Deserialize)]
struct SvnEntry {
    #[serde(default)]
    paths: SvnPaths,
}

#[derive(Default, Deserialize)]
struct SvnPaths {
    #[serde(rename = "path", default)]
    changes: Vec<SvnChange>,
}

#[derive(Deserialize)]
struct SvnChange {
    #[serde(rename = "@action")]
    code: char,
    #[serde(rename = "$text")]
    path: String,
}

#[derive(Deserialize)]
struct SvnSummary {
    paths: SvnSummaryPaths,
}

#[derive(Deserialize)]
struct SvnSummaryPaths {
    #[serde(rename = "path", default)]
    changes: Vec<SvnSummaryPath>,
}

#[derive(Deserialize)]
struct SvnSummaryPath {
    #[serde(rename = "@kind")]
    kind: String,
    #[serde(rename = "@item")]
    item: String,
    #[serde(rename = "$text")]
    url: String,
}

/// The files that differ between two revisions of the repository. Like Git's they come without
/// folders, whose own properties can't be shown side by side anyway.
fn svn_changes_between(root: &Path, repo_url: &str, old: &str, new: &str) -> Result<Vec<Change>, String> {
    let (old, new) = (format!("{repo_url}@{old}"), format!("{repo_url}@{new}"));
    let summary = crate::svn::run(root, &["diff", "--summarize", "--xml", "--old", &old, "--new", &new])?;
    let summary: SvnSummary = quick_xml::de::from_str(&summary).map_err(|err| format!("Invalid Subversion summary: {err}"))?;
    let files = summary.paths.changes.into_iter().filter(|change| change.kind == "file");
    files
        .map(|change| {
            let path = change
                .url
                .strip_prefix(repo_url)
                .ok_or("Unexpected path in the Subversion summary")?;
            // Unlike those of the log, these paths are percent-encoded. Form decoding does the same
            // once the characters special to forms only are encoded as well.
            let path = path
                .trim_start_matches('/')
                .replace('+', "%2B")
                .replace('&', "%26")
                .replace('=', "%3D");
            let (path, _) = url::form_urlencoded::parse(path.as_bytes()).next().unwrap_or_default();
            Ok(Change {
                path: path.into_owned(),
                old_path: None,
                code: match change.item.as_str() {
                    "added" => 'A',
                    "deleted" => 'D',
                    _ => 'M',
                },
            })
        })
        .collect()
}

/// The files changed from `parent` to `hash`, or by `hash` itself without a `parent`.
fn load_files(root: &Path, vcs: Vcs, hash: &str, parent: Option<&str>) -> LoadedFiles {
    match vcs {
        Vcs::Git => {
            let output = git_patch(root, hash, parent, &["--name-status", "-z"], &[])?;
            Ok(Files::new(git_changes(&output)?, None))
        }
        Vcs::Svn => {
            let revision = hash.trim_start_matches('r');
            let repo_url = crate::svn::run(root, &["info", "--show-item", "repos-root-url", "--", "."])?;
            let repo_url = repo_url.trim_end();
            let changes = if let Some(parent) = parent {
                svn_changes_between(root, repo_url, parent.trim_start_matches('r'), revision)?
            } else {
                let log = crate::svn::run(root, &["log", "-v", "-r", revision, "--xml", "--", &format!("{repo_url}@")])?;
                let log: SvnLog = quick_xml::de::from_str(&log).map_err(|err| format!("Invalid Subversion log: {err}"))?;
                let changes = log.entry.paths.changes.into_iter().map(|change| Change {
                    path: change.path.trim_start_matches('/').to_owned(),
                    old_path: None,
                    code: change.code,
                });
                changes.collect()
            };
            let url = url::Url::parse(repo_url).map_err(|err| format!("Invalid Subversion repository URL: {err}"))?;
            Ok(Files::new(changes, Some(url)))
        }
    }
}

fn load_stash_files(root: &Path, hash: &str, parent: Option<&str>, untracked: String) -> LoadedFiles {
    let options = ["--name-status", "-z"];
    let mut changes = git_changes(&git_patch(root, hash, parent, &options, &[])?)?;
    let start = changes.len();
    changes.extend(git_changes(&git_patch(root, &untracked, None, &options, &[])?)?);
    let mut files = Files::new(changes, None);
    files.untracked = Some((start, untracked));
    Ok(files)
}

fn load_diff(root: &Path, svn_url: Option<url::Url>, hash: &str, parent: Option<&str>, change: &Change) -> Result<String, String> {
    if let Some(mut url) = svn_url {
        let revision = hash.trim_start_matches('r');
        url.path_segments_mut()
            .map_err(|_| "Invalid Subversion repository URL")?
            .pop_if_empty()
            .extend(change.path.split('/').filter(|part| !part.is_empty()));
        let new = format!("{url}@{revision}");
        let mut args = vec!["diff", "--internal-diff", "-x", "-U1000000"];
        let old;
        if let Some(parent) = parent {
            // Not `-r`, which follows a copied file back to its source: the summary compares the
            // same path on both sides (which may exist on one only).
            old = format!("{url}@{}", parent.trim_start_matches('r'));
            args.extend(["--old", &old, "--new", &new]);
        } else {
            args.extend(["-c", revision, "--", &new]);
        }
        crate::svn::run(root, &args)
    } else {
        let paths: Vec<_> = change.old_path.as_deref().into_iter().chain([change.path.as_str()]).collect();
        git_patch(
            root,
            hash,
            parent,
            &["-p", "--unified=1000000", "--no-textconv", "--submodule=short"],
            &paths,
        )
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub(in crate::app) struct TestDir(pub PathBuf);

    impl TestDir {
        pub(in crate::app) fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "edittr-commit-view-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn detail_layout_virtualizes_files_and_renders_both_diff_modes() {
        let changes = (0..4000)
            .rev()
            .map(|i| Change {
                path: format!("folder/file{i:04}.txt"),
                old_path: None,
                code: 'A',
            })
            .collect();
        let mut files = Files::new(changes, None);
        let selected = files.selected.unwrap();
        let path = files.changes[selected].path.clone();
        assert_eq!(path, "folder/file0000.txt");
        files.toggle_folder(0);
        assert_eq!(files.visible, [0]);
        files.toggle_folder(0);
        assert_eq!(files.visible.len(), 4001);

        let commit = Commit {
            hash: "test hash".into(),
            short_hash: "test".into(),
            parents: Vec::new(),
            author: "Test Author".into(),
            date: "2026-01-01".into(),
            refs: Vec::new(),
            subject: "Commit subject".into(),
            message: "Commit subject\n\nCommit body".into(),
        };
        let patch = "@@ -0,0 +1 @@\n+unique patched line\n";
        let key = (commit.hash.clone(), path.clone());
        let mut detail = CommitView {
            key: commit.hash.clone(),
            files: Some(Ok(files)),
            diffs: [(
                key,
                Ok(DiffTab::new(
                    path.clone(),
                    PathBuf::from(path),
                    patch,
                    DiffSource::Commit,
                    false,
                    false,
                )),
            )]
            .into(),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        for inline in [false, true] {
            detail.inline = inline;
            let mut frame = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 260.0))),
                    ..Default::default()
                },
                |ui| {
                    let settings = Settings::default();
                    let cx = ViewCx {
                        settings: &settings,
                        highlights: &[],
                    };
                    detail.show(ui, &commit, Path::new("."), Vcs::Git, &cx);
                },
            );
            frame.textures_delta.clear();
            let labels: Vec<_> = frame
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => Some((text.galley.text(), text.pos.x)),
                    _ => None,
                })
                .collect();
            let first = labels.iter().find(|(text, _)| *text == "file0000.txt").unwrap().1;
            let expected = if inline { "+unique patched line" } else { "unique patched line" };
            let diff = labels.iter().find(|(text, _)| *text == expected).unwrap().1;
            assert!(diff > first);
            assert!(!labels.iter().any(|(text, _)| *text == "file3999.txt"));
            assert!(labels.iter().any(|(text, _)| text.contains("Commit body")));
        }
    }

    #[test]
    fn stash_details_include_tracked_and_untracked_patches() {
        let dir = TestDir::new();
        let git = |args: &[&str]| git::run(&dir.0, args).unwrap();
        git(&["init", "-b", "main"]);
        git(&["config", "user.name", "Test Author"]);
        git(&["config", "user.email", "author@example.invalid"]);
        git(&["config", "core.hooksPath", ".git/test-hooks"]);
        fs::write(dir.0.join("tracked.txt"), "base\n").unwrap();
        git(&["add", "tracked.txt"]);
        git(&["-c", "commit.gpgsign=false", "commit", "-m", "Initial"]);
        fs::write(dir.0.join("tracked.txt"), "tracked change\n").unwrap();
        fs::write(dir.0.join("[literal].txt"), "untracked content\n").unwrap();
        Vcs::Git.stash_push(&dir.0, "Test diff", true).unwrap();

        let commit = Vcs::Git.stashes(&dir.0).unwrap().remove(0).commit;
        let parent = Some(commit.parents[0].as_str());
        let files = load_stash_files(&dir.0, &commit.hash, parent, commit.parents[2].clone()).unwrap();
        let (start, untracked) = files.untracked.unwrap();
        assert_eq!(start, 1);
        assert_eq!(files.changes[0].path, "tracked.txt");
        assert_eq!(files.changes[0].code, 'M');
        assert_eq!(files.changes[1].path, "[literal].txt");
        assert_eq!(files.changes[1].code, 'A');
        let tracked_patch = load_diff(&dir.0, None, &commit.hash, parent, &files.changes[0]).unwrap();
        assert!(tracked_patch.contains("-base\n+tracked change"));
        let untracked_patch = load_diff(&dir.0, None, &untracked, None, &files.changes[1]).unwrap();
        assert!(untracked_patch.contains("+untracked content"));
    }

    #[test]
    fn git_details_handle_root_literal_paths_renames_and_first_parent() {
        let dir = TestDir::new();
        let git = |args: &[&str]| git::run(&dir.0, args).unwrap();
        git(&["init", "-b", "main"]);
        git(&["config", "user.name", "Test Author"]);
        git(&["config", "user.email", "author@example.invalid"]);
        git(&["config", "commit.gpgsign", "false"]);
        git(&["config", "core.hooksPath", ".git/test-hooks"]);
        let literal = "a[1].txt";
        fs::write(dir.0.join(literal), "one\ntwo\nthree\nfour\n").unwrap();
        fs::write(dir.0.join("a1.txt"), "unrelated\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "Root"]);
        let root = git(&["rev-parse", "HEAD"]).trim().to_owned();
        let files = load_files(&dir.0, Vcs::Git, &root, None).unwrap();
        assert_eq!(files.changes.len(), 2);
        let added = files.changes.iter().find(|change| change.path == literal).unwrap();
        assert_eq!(added.code, 'A');
        let patch = load_diff(&dir.0, None, &root, None, added).unwrap();
        assert!(patch.contains("+one") && !patch.contains("+unrelated"), "{patch}");

        git(&["switch", "-c", "topic"]);
        git(&["mv", literal, "renamed file.txt"]);
        fs::write(dir.0.join("renamed file.txt"), "one\ntwo\nthree\nchanged\n").unwrap();
        git(&["commit", "-am", "Rename"]);
        git(&["switch", "main"]);
        fs::write(dir.0.join("a1.txt"), "main branch change\n").unwrap();
        git(&["commit", "-am", "Edit unrelated file"]);
        git(&["merge", "--no-ff", "--no-edit", "topic"]);
        let history = git::log(&dir.0, 1).unwrap();
        let merge = &history[0];
        assert_eq!(merge.parents.len(), 2);
        let parent = Some(merge.parents[0].as_str());
        let files = load_files(&dir.0, Vcs::Git, &merge.hash, parent).unwrap();
        let [rename] = files.changes.as_slice() else {
            panic!("Expected the side branch change only")
        };
        assert_eq!(
            (rename.code, rename.old_path.as_deref(), rename.path.as_str()),
            ('R', Some(literal), "renamed file.txt")
        );
        let patch = load_diff(&dir.0, None, &merge.hash, parent, rename).unwrap();
        assert!(
            patch.contains("rename from a[1].txt") && patch.contains("-four") && patch.contains("+changed"),
            "{patch}"
        );
    }

    #[test]
    #[ignore = "requires svn"]
    fn svn_details_use_historical_urls_for_added_and_deleted_files() {
        let dir = TestDir::new();
        let output = crate::svn::command(&dir.0, "svnadmin").args(["create", "repo"]).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let url = url::Url::from_directory_path(dir.0.join("repo").canonicalize().unwrap()).unwrap();
        let svn = |root, args: &[&str]| crate::svn::run(root, args).unwrap();
        svn(&dir.0, &["checkout", url.as_str(), "wc"]);
        let wc = dir.0.join("wc");
        let path = "file @% & test.txt";
        let target = format!("{path}@");
        fs::write(wc.join(path), "a line\n").unwrap();
        svn(wc.as_path(), &["add", "--", &target]);
        svn(wc.as_path(), &["commit", "-m", "Add file"]);
        svn(wc.as_path(), &["delete", "--", &target]);
        svn(wc.as_path(), &["commit", "-m", "Delete file"]);
        for (revision, code, line) in [("r1", 'A', "+a line"), ("r2", 'D', "-a line")] {
            let files = load_files(&wc, Vcs::Svn, revision, None).unwrap();
            let [change] = files.changes.as_slice() else {
                panic!("Expected one file")
            };
            assert_eq!((change.code, change.path.as_str()), (code, path));
            let patch = load_diff(&wc, files.svn_url, revision, None, change).unwrap();
            assert!(patch.contains(line), "{patch}");
        }
    }

    /// Draws `detail` until the file list and the selected diff are loaded; returns the texts shown.
    fn draw(detail: &mut CommitView, mut show: impl FnMut(&mut CommitView, &mut egui::Ui, &ViewCx)) -> Vec<String> {
        let ctx = egui::Context::default();
        let settings = Settings::default();
        let cx = ViewCx {
            settings: &settings,
            highlights: &[],
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            assert!(std::time::Instant::now() < deadline, "not loaded");
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 400.0))),
                ..Default::default()
            };
            let mut frame = ctx.run_ui(input, |ui| show(detail, ui, &cx));
            frame.textures_delta.clear();
            let waiting = detail.list_rx.is_some() || detail.diff_rx.is_some() || detail.files.is_none();
            assert_eq!(detail.poll(), None);
            if !waiting {
                let texts = frame.shapes.iter().filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                    _ => None,
                });
                return texts.collect();
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn git_comparison_goes_from_old_to_new_and_is_cached_apart_from_the_commit() {
        let dir = TestDir::new();
        let git = |args: &[&str]| git::run(&dir.0, args).unwrap();
        git(&["init", "-b", "main"]);
        git(&["config", "user.name", "Test Author"]);
        git(&["config", "user.email", "author@example.invalid"]);
        git(&["config", "commit.gpgsign", "false"]);
        git(&["config", "core.hooksPath", ".git/test-hooks"]);
        let commit = |text: &str, message: &str| {
            fs::write(dir.0.join("a.txt"), text).unwrap();
            git(&["add", "-A"]);
            git(&["commit", "-m", message]);
        };
        fs::write(dir.0.join("gone.txt"), "deleted later\n").unwrap();
        commit("first text\n", "First");
        fs::remove_file(dir.0.join("gone.txt")).unwrap();
        commit("second text\n", "Second");
        fs::write(dir.0.join("new.txt"), "added\n").unwrap();
        commit("third text\n", "Third");
        let history = git::log(&dir.0, 10).unwrap();
        let [third, second, first] = history.as_slice() else {
            panic!("Expected three commits")
        };

        let files = load_files(&dir.0, Vcs::Git, &third.hash, Some(&first.hash)).unwrap();
        let changes: Vec<_> = files.changes.iter().map(|change| (change.code, change.path.as_str())).collect();
        assert_eq!(changes, [('M', "a.txt"), ('D', "gone.txt"), ('A', "new.txt")]);

        let mut detail = CommitView::default();
        let has = |texts: &[String], text: &str| texts.iter().any(|t| t == text);
        let compared = draw(&mut detail, |detail, ui, cx| {
            detail.show_compare(ui, first, third, &dir.0, Vcs::Git, cx);
        });
        assert!(has(&compared, "first text") && has(&compared, "third text"), "{compared:?}");
        let line = |side: &str| &compared[compared.iter().position(|t| t == side).unwrap() + 1];
        assert!(line("Old").starts_with(&first.short_hash) && line("Old").ends_with("First"));
        assert!(line("New").starts_with(&third.short_hash) && line("New").ends_with("Third"));

        // The newer commit by itself, then another comparison that ends in it.
        let single = draw(&mut detail, |detail, ui, cx| {
            detail.show(ui, third, &dir.0, Vcs::Git, cx);
        });
        assert!(has(&single, "second text") && !has(&single, "first text"), "{single:?}");
        assert!(!has(&single, "gone.txt"));
        let compared = draw(&mut detail, |detail, ui, cx| {
            detail.show_compare(ui, third, first, &dir.0, Vcs::Git, cx);
        });
        assert!(has(&compared, "first text") && has(&compared, "gone.txt"), "{compared:?}");
        let keys: HashSet<_> = detail.diffs.iter().map(|((key, _), _)| key.as_str()).collect();
        assert_eq!(keys.len(), 3);
        assert!(!has(
            &draw(&mut detail, |detail, ui, cx| {
                detail.show_compare(ui, first, first, &dir.0, Vcs::Git, cx);
            }),
            "a.txt"
        ));
        assert_eq!(second.parents, [first.hash.as_str()]);
    }

    #[test]
    #[ignore = "requires svn"]
    fn svn_comparison_finds_files_of_either_revision() {
        let dir = TestDir::new();
        let output = crate::svn::command(&dir.0, "svnadmin").args(["create", "repo"]).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let url = url::Url::from_directory_path(dir.0.join("repo").canonicalize().unwrap()).unwrap();
        let svn = |root: &Path, args: &[&str]| crate::svn::run(root, args).unwrap();
        svn(&dir.0, &["checkout", url.as_str(), "wc"]);
        let wc = dir.0.join("wc");
        let write = |path: &str, text: &str| fs::write(wc.join(path), text).unwrap();
        let commit = |message| {
            svn(&wc, &["add", "--force", "."]);
            svn(&wc, &["commit", "-m", message]);
            svn(&wc, &["update"]);
        };
        fs::create_dir_all(wc.join("trunk/old dir")).unwrap();
        write("trunk/changed.txt", "one\n");
        write("trunk/old dir/gone @% +&=;.txt", "gone\n");
        commit("First");
        write("trunk/changed.txt", "two\n");
        svn(&wc, &["delete", "trunk/old dir"]);
        commit("Second");
        write("trunk/changed.txt", "three\n");
        write("trunk/new @% +&=;é.txt", "new\n");
        svn(&wc, &["propset", "svn:ignore", "*.o", "trunk"]);
        commit("Third");
        svn(&wc, &["copy", "trunk/changed.txt", "trunk/copy.txt"]);
        commit("Fourth");

        // A checkout of a part of the repository has the same paths, as for a single revision.
        for root in [wc.clone(), wc.join("trunk")] {
            let files = load_files(&root, Vcs::Svn, "r4", Some("r1")).unwrap();
            let patch = |path: &str, code| {
                let change = files.changes.iter().find(|change| change.path == path).expect(path);
                assert_eq!(change.code, code, "{path}");
                load_diff(&root, files.svn_url.clone(), "r4", Some("r1"), change).unwrap()
            };
            assert_eq!(files.changes.len(), 4);
            let changed = patch("trunk/changed.txt", 'M');
            assert!(changed.contains("-one\n+three"), "{changed}");
            let gone = patch("trunk/old dir/gone @% +&=;.txt", 'D');
            assert!(gone.contains("-gone"), "{gone}");
            let new = patch("trunk/new @% +&=;é.txt", 'A');
            assert!(new.contains("+new"), "{new}");
            let copy = patch("trunk/copy.txt", 'A');
            assert!(copy.contains("+three"), "{copy}");
        }
        assert!(load_files(&wc, Vcs::Svn, "r2", Some("r2")).unwrap().changes.is_empty());
    }
}
