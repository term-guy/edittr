mod activity;
mod affix;
mod assist;
mod c_flags;
mod call_hierarchy;
mod code_navigation;
mod commit_view;
mod delete;
mod diff_edit;
mod document_save;
mod file_history;
mod file_open;
mod find;
mod goto_line;
mod graph_filter;
mod graph_menu;
mod graph_search;
mod graph_tab;
mod gutter;
mod hex_view;
mod image_view;
mod lsp_edit;
mod markdown_preview;
mod md_toolbar;
mod navigation;
mod new_file;
mod notes;
mod notes_panel;
mod outline;
mod problems;
mod recovery;
mod remotes;
mod rename_file;
mod repositories;
mod run_tasks;
mod search_replace;
mod semantic;
mod session;
mod settings_page;
mod shortcuts_page;
mod snapshot;
mod stash;
mod tab_field;
mod terminals;
#[cfg(feature = "tour")]
mod tour;

use crate::commands::{self, Command, Setting};
use crate::encoding::Encoding;
use crate::graph::{Graph, secondary_text_color};
use crate::icons as ic;
use crate::search::{self, FileHits};
use crate::session::{Side, Startup, Writer};
use crate::settings::{Settings, SettingsWriter};
use crate::vcs::{self, FileChange, Status, Vcs};
use crate::watch::{Changes, IGNORED_DIRS, Watcher};
use crate::{blame, highlight};
use crate::{editor, fonts, git};
use crate::{goto, installer, lsp, symbols, workspace};
use eframe::egui::{self, Color32, Key, Modifiers, RichText};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

const SAFETY_POLL: Duration = Duration::from_secs(30);
const FALLBACK_POLL: Duration = Duration::from_secs(3);
const ACTIVITY_POLL: Duration = Duration::from_millis(250);
const HIGHLIGHT_LIMIT: usize = 1_000_000; // bytes; bigger files are shown as plain text
type DirEntries = Vec<(PathBuf, bool)>;

struct ExplorerRows {
    root: PathBuf,
    revision: u64,
    rows: Vec<(PathBuf, bool, usize)>,
}

fn flatten_explorer_rows(
    root: &Path,
    tree: &HashMap<PathBuf, DirEntries>,
    expanded: &session::FolderSet<PathBuf>,
    rows: &mut Vec<(PathBuf, bool, usize)>,
    requested: &mut HashSet<PathBuf>,
    loading: &HashSet<PathBuf>,
) {
    // Keep one iterator per expanded ancestor rather than copying every sibling onto the stack.
    let Some(entries) = tree.get(root) else {
        if !loading.contains(root) {
            requested.insert(root.to_owned());
        }
        return;
    };
    let mut stack = vec![entries.iter()];
    while let Some(iter) = stack.last_mut() {
        let Some((path, is_dir)) = iter.next() else {
            stack.pop();
            continue;
        };
        rows.push((path.clone(), *is_dir, stack.len() - 1));
        if *is_dir && expanded.contains(path) {
            if let Some(children) = tree.get(path) {
                stack.push(children.iter());
            } else if !loading.contains(path) {
                requested.insert(path.clone());
            }
        }
    }
}

/// Byte ranges of search-in-files matches in one document.
type SearchMarks = Arc<Vec<std::ops::Range<usize>>>;
struct LiveDiffMarks<'a> {
    line_bg: &'a [(usize, Color32)],
    gutter: &'a [(usize, Color32, bool)],
    button: Option<(&'static str, &'static str)>,
    /// Unchanged lines hidden in "Changes only".
    skip: &'a [std::ops::Range<usize>],
    /// The changed part of changed lines (byte ranges, sorted).
    char_bg: &'a [(std::ops::Range<usize>, Color32)],
}

struct Doc {
    id: u64,
    /// For an Untitled tab, a placeholder name (`Untitled-1`) that is not on disk.
    path: PathBuf,
    /// Never saved: saving asks for a name (see new_file.rs).
    untitled: bool,
    /// Recovered copies require an explicit save, even for an empty file.
    recovered: bool,
    focus_pane: Option<u8>,
    text: String,
    saved: String,
    crlf: bool,
    encoding: Encoding,
    saved_crlf: bool,
    saved_encoding: Encoding,
    /// Explicit line ending changes take precedence over the project default.
    line_endings_explicit: bool,
    /// Ignore watcher reads started before a save or reload.
    disk_version: u64,
    /// The file changed on disk (outside edittr) to this; the user decides what to do.
    disk: Option<DiskText>,
    lang: String,
    /// Pending selection (char range) to reveal on the next frame, e.g. from a search hit.
    goto: Option<(usize, usize)>,
    /// Reveal `goto` without focusing the editor (the find bar keeps it, or the editor would also type the query).
    goto_keeps_focus: bool,
    /// The split editor's view when it shows this document too (see `swap_view`).
    side: Option<SideView>,
    /// Char index of the text cursor (last frame).
    cursor: usize,
    /// Other end of the selection (== cursor when nothing is selected).
    anchor: usize,
    /// Editor widget state: selections (multi-cursor), undo history.
    ed: editor::State,
    /// Text Tab inserts (detected from the file), and the line comment token.
    indent: String,
    comment: Option<&'static str>,
    /// Bumped on every edit; `edited_at` is when the last one happened.
    version: u64,
    edited_at: Option<Instant>,
    /// Inline blame of `blame_version` of the text (None: none / not in a repo).
    blame: Option<blame::Blame>,
    blame_version: Option<u64>,
    blame_rx: Option<Receiver<(u64, Result<blame::Blame, String>)>>,
    /// Incremental syntax highlighting + cached layout.
    hl: highlight::Cache,
    /// Gutter change markers vs. the committed file.
    markers: gutter::Markers,
    /// Semantic token colors and symbol marks from the language server.
    lsp: semantic::DocLsp,
    /// Per-frame values cached by `version` (they are O(file size) to compute).
    dirty_cache: std::cell::Cell<(u64, bool)>,
    line_col_cache: std::cell::Cell<(u64, usize, (usize, usize))>,
    /// A snapshot (a side of a comparison, an old version): selectable and searchable, never edited.
    read_only: bool,
}

/// Ids of snapshot documents, apart from the tabs' ids (`App::next_doc_id`).
static NEXT_SNAPSHOT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1 << 62);

impl Doc {
    fn new(id: u64, path: &Path, text: String, crlf: bool, encoding: Encoding, tab_size: usize) -> Self {
        let lang = language_of(path);
        let indent = editor::detect_indent(&text, tab_size);
        let comment = editor::comment_token(&lang.to_lowercase());
        Doc {
            id,
            path: path.to_path_buf(),
            untitled: false,
            recovered: false,
            focus_pane: None,
            saved: text.clone(),
            disk: None,
            crlf,
            encoding,
            saved_crlf: crlf,
            saved_encoding: encoding,
            line_endings_explicit: false,
            disk_version: 0,
            text,
            lang,
            goto: None,
            goto_keeps_focus: false,
            side: None,
            cursor: 0,
            anchor: 0,
            ed: Default::default(),
            indent,
            comment,
            version: 0,
            edited_at: None,
            blame: None,
            blame_version: None,
            blame_rx: None,
            hl: Default::default(),
            markers: Default::default(),
            lsp: Default::default(),
            dirty_cache: Default::default(),
            line_col_cache: std::cell::Cell::new((u64::MAX, 0, (0, 0))),
            read_only: false,
        }
    }

    /// Read-only text shown with the editor (a side of a comparison, a patch): `path` names the
    /// file it is a version of (for its language). CRs before LFs are dropped, as in the editor.
    fn snapshot(path: &Path, text: &str) -> Self {
        let text = if text.contains("\r\n") {
            text.replace("\r\n", "\n")
        } else {
            text.to_owned()
        };
        let id = NEXT_SNAPSHOT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut doc = Doc::new(id, path, text, false, Encoding::default(), 4);
        doc.read_only = true;
        doc
    }

    /// The selected text, if any and if it fits on one line.
    fn selected_text(&self) -> Option<String> {
        let (a, b) = (self.cursor.min(self.anchor), self.cursor.max(self.anchor));
        if a == b {
            return None;
        }
        let sel: String = self.text.chars().skip(a).take(b - a).collect();
        // Whitespace counts too: a selected tab or run of spaces is a useful search.
        (!sel.contains('\n')).then_some(sel)
    }

    fn ext(&self) -> String {
        self.path
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default()
    }
}

struct InstallJob {
    command: &'static str,
    progress: Arc<installer::Progress>,
    rx: Receiver<Result<PathBuf, String>>,
}

struct VcsRefresh {
    repository: DetectedRepo,
    status: Option<Result<Status, String>>,
    branches: Vec<String>,
    stashes: Result<Vec<vcs::Stash>, String>,
    refresh_git_history: bool,
    files: Vec<(u64, u64, DiskText)>,
    /// Every repository of the project (empty without a project folder).
    repos: Vec<repositories::Summary>,
    /// `Repositories::choice` when the refresh started.
    choice: u64,
}

impl Doc {
    fn dirty(&self) -> bool {
        let (v, dirty) = self.dirty_cache.get();
        if v == self.version {
            return dirty;
        }
        let dirty = self.differs_from_saved();
        self.dirty_cache.set((self.version, dirty));
        dirty
    }

    fn differs_from_saved(&self) -> bool {
        self.recovered || self.crlf != self.saved_crlf || self.encoding != self.saved_encoding || self.text != self.saved
    }

    fn mark_saved(&mut self, text: String, crlf: bool, encoding: Encoding) {
        self.recovered = false;
        self.saved = text;
        self.saved_crlf = crlf;
        self.saved_encoding = encoding;
        self.disk = None;
        self.dirty_cache.set((self.version, self.differs_from_saved()));
    }

    /// 0-based line and UTF-16 column of the cursor (cached: it scans the text).
    fn line_col(&self) -> (usize, usize) {
        self.line_col_at(self.cursor)
    }

    fn line_col_at(&self, cursor: usize) -> (usize, usize) {
        let (v, c, lc) = self.line_col_cache.get();
        if v == self.version && c == cursor {
            return lc;
        }
        let lc = goto::line_col16(&self.text, cursor);
        self.line_col_cache.set((self.version, cursor, lc));
        lc
    }
    fn name(&self) -> String {
        self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }

    /// Replace the buffer with the latest text from disk.
    fn reload(&mut self, disk: DiskText) {
        let DiskText { text, crlf, encoding, .. } = disk;
        let len = text.chars().count();
        self.cursor = self.cursor.min(len);
        self.anchor = self.anchor.min(len);
        self.goto = Some((self.anchor, self.cursor));
        self.ed.history = Default::default();
        self.crlf = crlf;
        self.encoding = encoding;
        self.line_endings_explicit = false;
        self.version += 1;
        self.disk_version = self.version;
        let saved = text.clone();
        self.text = text;
        self.mark_saved(saved, crlf, encoding);
        self.clear_blame();
    }

    /// Switches between the main editor's and the split editor's view of this document: caret,
    /// selections, pending go-to and scroll requests. The split swaps in to draw itself and back after.
    fn swap_view(&mut self) {
        self.ed.swap_view(&self.text, self.version);
        let side = self.side.get_or_insert(SideView {
            char_count: None,
            cursor: self.cursor,
            anchor: self.anchor,
            goto: None,
            goto_keeps_focus: false,
        });
        // Both views swap on every frame. Only rescan after a document change.
        let chars = match side.char_count {
            Some((version, count)) if version == self.version => count,
            _ => {
                let count = self.text.chars().count();
                side.char_count = Some((self.version, count));
                count
            }
        };
        std::mem::swap(&mut self.cursor, &mut side.cursor);
        std::mem::swap(&mut self.anchor, &mut side.anchor);
        std::mem::swap(&mut self.goto, &mut side.goto);
        std::mem::swap(&mut self.goto_keeps_focus, &mut side.goto_keeps_focus);
        self.cursor = self.cursor.min(chars);
        self.anchor = self.anchor.min(chars);
    }

    /// The split no longer shows this document: forget its view.
    fn drop_view(&mut self) {
        self.side = None;
        self.ed.drop_view();
    }

    fn clear_blame(&mut self) {
        self.blame = None;
        self.blame_version = None;
        self.blame_rx = None;
    }
}

// File tabs are the common case; boxing them would only add an indirection.
#[allow(clippy::large_enum_variant)]
/// Argument a new window is started with: open the start page, never the last folder.
pub(crate) const NEW_WINDOW_ARG: &str = "--new-window";

// Files are by far the most common tab; boxing them would add an indirection to every editor access.
#[allow(clippy::large_enum_variant)]
enum Tab {
    File(Doc),
    /// A very large file, read-only (see src/large.rs).
    Large(Box<crate::large::Viewer>),
    Diff(Box<DiffTab>),
    FileHistory(Box<file_history::History>),
    Hex(Box<hex_view::Viewer>),
    /// A PNG, JPEG, GIF, WebP or BMP file, shown as a picture.
    Image(Box<image_view::Viewer>),
    Graph,
    Stash(Box<stash::StashView>),
    Settings,
    /// A terminal (its id in `App::terminals`) moved here from the bottom panel.
    Terminal(u64),
}

type PendingDiff = Receiver<Result<(Tab, bool), String>>;

struct DiffTab {
    title: String,
    path: PathBuf,
    /// The patch, as the inline view shows it (only the changes, or the whole file).
    lines: Vec<String>,
    full_lines: Vec<String>,
    /// `lines` hold only the changes and the lines around them.
    changes_only: bool,
    inline: bool,
    /// The inline view's editor: the patch as read-only text, and its line tints.
    inline_doc: Option<Box<Doc>>,
    inline_bg: Vec<(usize, Color32)>,
    inline_dark: bool,
    /// Shown instead of the comparison: a binary file, a mode change or rename only, ...
    note: Option<String>,
    source: DiffSource,
    hunk_snapshot: Option<Arc<str>>,
    hunks_stale: bool,
    ignore_eol: bool,
    only_line_endings: bool,
    /// The side-by-side panes (None without text to compare): read-only, or with the
    /// working copy editable on the right (see diff_edit.rs).
    live: Option<Box<diff_edit::LiveDiff>>,
}

#[derive(Clone)]
enum DiffSource {
    Vcs {
        repo: PathBuf,
        vcs: Vcs,
        change: FileChange,
        staged: bool,
    },
    Disk {
        disk: Arc<str>,
        editor: Arc<str>,
        editor_crlf: bool,
    },
    /// An immutable snapshot, such as a file's change in a commit.
    Commit,
}

impl DiffSource {
    fn git_hunks(&self) -> Option<(&FileChange, bool)> {
        match self {
            Self::Vcs {
                vcs: Vcs::Git,
                change,
                staged,
                ..
            } if matches!(change.code, 'M' | 'A' | 'D' | '?') => Some((change, *staged)),
            _ => None,
        }
    }
}

impl DiffTab {
    /// Show only the changes (with `diff::CONTEXT` lines around them) or the whole patch inline.
    /// (The side-by-side panes hide lines themselves.)
    fn set_changes_only(&mut self, on: bool) {
        if self.changes_only == on {
            return;
        }
        self.changes_only = on;
        self.lines = if on {
            crate::diff::collapse_unified(&self.full_lines, crate::diff::CONTEXT)
        } else {
            self.full_lines.clone()
        };
        self.inline_doc = None;
    }

    /// The read-only text Ctrl+F searches: the inline patch, or the focused pane. None: the
    /// working copy (the file's own document) has the focus, or nothing is shown yet.
    fn find_target(&mut self) -> Option<&mut Doc> {
        if self.inline {
            return self.inline_doc.as_deref_mut();
        }
        self.live.as_mut()?.find_target()
    }

    fn has_find_target(&self) -> bool {
        if self.inline {
            return self.inline_doc.is_some();
        }
        self.live.as_ref().is_some_and(|live| live.has_find_target())
    }

    /// There are changes to stage / unstage hunk by hunk.
    fn has_changes(&self) -> bool {
        self.live.as_ref().is_some_and(|live| live.has_changes())
    }

    fn new(title: String, path: PathBuf, text: &str, source: DiffSource, ignore_eol: bool, only_line_endings: bool) -> Self {
        let sbs = crate::diff::side_by_side(text);
        let live = (sbs.note.is_none() && !sbs.rows.is_empty()).then(|| {
            let (left, right, ops) = crate::diff::sides(&sbs.rows);
            Box::new(diff_edit::LiveDiff::fixed(&path, &left, &right, ops))
        });
        let lines: Vec<String> = text.lines().map(str::to_string).collect();
        DiffTab {
            title,
            path,
            full_lines: lines.clone(),
            lines,
            changes_only: false,
            inline: false,
            inline_doc: None,
            inline_bg: Vec::new(),
            inline_dark: false,
            note: sbs.note,
            source,
            hunk_snapshot: None,
            hunks_stale: false,
            ignore_eol,
            only_line_endings,
            live,
        }
    }
}

/// The part of a document's state that belongs to one editor view (see `Doc::swap_view`).
struct SideView {
    char_count: Option<(u64, usize)>,
    cursor: usize,
    anchor: usize,
    goto: Option<(usize, usize)>,
    goto_keeps_focus: bool,
}

#[derive(Default)]
struct SearchState {
    opts: search::Options,
    /// Options of the search currently shown / running.
    searched: search::Options,
    results: Vec<FileHits>,
    total: usize,
    collapsed: HashSet<usize>,
    rows: Vec<SearchRow>,
    rows_dirty: bool,
    rx: Option<Receiver<search::Msg>>,
    cancel: Arc<AtomicBool>,
    summary: String,
    error: Option<String>,
    focus: bool,
    /// The "files to include / exclude" fields are shown.
    show_filters: bool,
    /// Bumped by each search run, so editor highlights follow the latest one.
    generation: u64,
}

#[derive(Debug, PartialEq, Eq)]
enum SearchRow {
    File(usize),
    Hit(usize, usize),
}

impl SearchState {
    fn append_result(&mut self, f: FileHits) {
        self.total += f.hits.len();
        if !self.rows_dirty {
            let fi = self.results.len();
            self.rows.push(SearchRow::File(fi));
            self.rows.extend((0..f.hits.len()).map(|hi| SearchRow::Hit(fi, hi)));
        }
        self.results.push(f);
    }

    fn refresh_rows(&mut self) {
        if self.rows_dirty {
            self.rows.clear();
            for (fi, f) in self.results.iter().enumerate() {
                self.rows.push(SearchRow::File(fi));
                if !self.collapsed.contains(&fi) {
                    self.rows.extend((0..f.hits.len()).map(|hi| SearchRow::Hit(fi, hi)));
                }
            }
            self.rows_dirty = false;
        }
    }
}

struct QuickOpen {
    query: String,
    files: QuickOpenFiles,
    recent_count: usize,
    recent_rx: Option<Receiver<QuickOpenFiles>>,
    files_rx: Option<Receiver<QuickOpenFiles>>,
    selected: usize,
    /// Indices into `files.paths` of the best matches, for `matched_query`.
    matches: Vec<usize>,
    matched_query: Option<String>,
}

#[derive(Default)]
struct QuickOpenFiles {
    /// Root-relative, with `/` on every system.
    paths: Vec<String>,
    lower: Vec<String>,
}

impl QuickOpenFiles {
    fn new(paths: Vec<String>) -> Self {
        // Recent files come with Windows' `\`, version control lists with `/`.
        let paths: Vec<_> = paths.into_iter().map(workspace::with_slashes).collect();
        let lower = paths.iter().map(|path| path.to_lowercase()).collect();
        Self { paths, lower }
    }
}

enum Confirm {
    CloseTabs(Vec<usize>),
    ReopenEncoding(u64, Encoding, String),
    SwitchWorkspace(PathBuf),
    /// Close the folder and go back to the start page.
    CloseFolder,
    Discard(FileChange),
    /// Discard every change under a folder (path, the changes).
    DiscardFolder(String, Vec<FileChange>),
    /// Stage (true) or unstage a folder (path, number of files).
    StageFolder(String, usize, bool),
    DropStash(Box<vcs::Stash>),
    /// Close a terminal (its id) in which a program (its name) still runs.
    CloseTerminal(u64, String),
    /// The window is closing with unsaved changes.
    Quit,
}

type DetectedRepo = Option<(PathBuf, Vcs)>;

enum VcsOperation {
    Change(&'static str),
    ReviewStage {
        repo: PathBuf,
        reviewed: FileChange,
        next: Option<FileChange>,
    },
    Hunk(&'static str, PathBuf),
    History(&'static str),
    Graph(vcs::HistoryAction),
    Commit(String, bool),
    Discard(PathBuf),
    Stash(&'static str),
    /// Add, edit or remove a remote (Source control > Remotes).
    Remote(&'static str),
}

impl VcsOperation {
    fn label(&self) -> &'static str {
        match self {
            Self::Change(label) | Self::History(label) | Self::Stash(label) | Self::Remote(label) | Self::Hunk(label, _) => label,
            Self::ReviewStage { .. } => "Stage",
            Self::Graph(action) => action.label(),
            Self::Commit(..) => "Commit",
            Self::Discard(_) => "Discard",
        }
    }
}

struct VcsJob {
    operation: VcsOperation,
    rx: Receiver<Result<String, String>>,
}

#[derive(Clone, Copy)]
enum OpenKind {
    File,
    Folder,
}

impl OpenKind {
    fn title(self) -> &'static str {
        match self {
            Self::File => "Open file",
            Self::Folder => "Open folder",
        }
    }

    fn pick(self, dialog: rfd::FileDialog) -> Option<PathBuf> {
        match self {
            Self::File => dialog.pick_file(),
            Self::Folder => dialog.pick_folder(),
        }
    }
}

pub struct App {
    ctx: egui::Context,
    /// Window title last sent (sending it every frame costs a platform call).
    title: String,
    /// Open project folder; None = empty project.
    root: Option<PathBuf>,
    watcher: Option<Watcher>,
    ignored: Vec<String>,
    /// Ignored folders switched off in the list (not applied, kept for later).
    ignored_off: Vec<String>,
    code_navigation: code_navigation::CodeNavigation,
    /// Recently opened folders, most recent first.
    recent: Vec<PathBuf>,
    recent_commands: crate::recent_commands::RecentCommands,
    terminals: terminals::Terminals,
    tasks: run_tasks::Tasks,
    repo: Option<PathBuf>,
    vcs: Option<Vcs>,
    repo_rx: Option<Receiver<Result<DetectedRepo, String>>>,
    repos: repositories::Repositories,
    side: Side,
    side_open: bool,
    tabs: Vec<Tab>,
    active: usize,
    next_doc_id: u64,
    snapshot: snapshot::Snapshot,

    tree: HashMap<PathBuf, DirEntries>,
    explorer_rows: Option<ExplorerRows>,
    explorer_decorations: Option<(u64, HashMap<PathBuf, char>)>,
    tree_loading: HashSet<PathBuf>,
    tree_requested: HashSet<PathBuf>,
    tree_rx: Option<Receiver<HashMap<PathBuf, DirEntries>>>,
    expanded: session::FolderSet<PathBuf>,
    /// The file last revealed in the Explorer, and one to scroll into view.
    explorer_revealed: Option<PathBuf>,
    explorer_scroll_to: Option<PathBuf>,
    /// The active tab (index, tab count) the tab strip last scrolled into view.
    tab_strip_shown: Option<(usize, usize)>,
    /// Explorer and definition previews share one replaceable tab until kept, edited or pinned.
    soft_tab: Option<PathBuf>,
    pinned_tabs: HashSet<usize>,
    /// A folder shown from the path bar, highlighted until the next click in the tree.
    explorer_marked: Option<PathBuf>,
    explorer_selection: Option<delete::ExplorerSelection>,
    deletion: Option<delete::Deletion>,
    renaming: Option<rename_file::Renaming>,
    outline: outline::Outline,

    status: Status,
    status_rx: Option<Receiver<VcsRefresh>>,
    refresh_pending: bool,
    pending_changes: Changes,
    last_poll: Instant,
    was_focused: Option<bool>,
    branches: Vec<String>,
    stash: stash::State,
    remotes: remotes::State,
    commit_msg: String,
    amend: bool,

    /// Shared with background searches.
    graph: Option<Arc<Graph>>,
    graph_sel: Option<usize>,
    /// The commit compared with the selected one: its row when last seen, and its hash.
    graph_compare: Option<(usize, String)>,
    /// Scroll the graph to the selected commit.
    graph_reveal: bool,
    /// The details below the graph were used last: Ctrl+F finds in their diff.
    graph_detail_active: bool,
    graph_detail: commit_view::CommitView,
    graph_rx: Option<Receiver<graph_filter::HistoryUpdate>>,
    /// How many commits to load.
    graph_limit: usize,
    /// The limit to go back to if loading more fails.
    graph_previous_limit: Option<usize>,
    /// The last load failed: don't repeat it just because the end of the list is on the screen.
    graph_more_blocked: bool,
    graph_filter: graph_filter::State,
    graph_search: graph_search::GraphSearch,
    settings_page: settings_page::Page,
    fps: FrameStats,
    affix: Option<affix::Affix>,
    shortcut_page: shortcuts_page::Shortcuts,
    affix_last: Option<affix::Affix>,
    graph_dialog: Option<graph_menu::GraphDialog>,
    diff_rx: Option<PendingDiff>,
    open_jobs: Vec<file_open::OpenJob>,
    reopen_jobs: Vec<file_open::ReopenJob>,
    compare_path: Option<PathBuf>,

    bg_task: Option<VcsJob>,
    message: String,
    activity: activity::Activity,
    quick_open: Option<QuickOpen>,
    picker: Option<navigation::Picker>,
    /// Tab shown in the side editor (Open to the Side).
    split: Option<usize>,
    /// The split editor had the keyboard focus last (rather than the main one): Find and
    /// Go to file act on it.
    split_focused: bool,
    /// The split editor's own find bar.
    split_find: find::Find,
    preview: Option<markdown_preview::Preview>,
    /// The preview is on: it follows the active Markdown file, hides for other tabs and
    /// comes back for the next Markdown file (until closed).
    preview_wanted: bool,
    /// The file manager showing a file (`reveal.rs`): an error message if it failed.
    reveal_rx: Option<Receiver<Result<(), String>>>,
    /// Pasted images waiting for their names (notes.rs).
    image_paste: Option<notes::ImagePaste>,
    note_title: Option<notes::NoteTitle>,
    alt_code: crate::alt_code::AltCode,
    /// Copy for Jira in steps: the images still to copy one by one, and the one being decoded.
    jira_steps: Option<notes::JiraSteps>,
    notes_panel: notes_panel::NotesPanel,
    jira_image: Option<notes::JiraImage>,
    /// Toolbar "Insert image…" for this document: the file dialog runs where the window is known.
    insert_image_request: Option<u64>,
    md_table: md_toolbar::TableSize,
    /// Hover info, completion, references.
    assist: assist::Assist,
    call_hierarchy: Option<call_hierarchy::CallHierarchy>,
    /// Screen rect of the active editor's caret (last frame).
    last_caret: Option<egui::Rect>,
    /// Terms highlighted with Ctrl/Cmd+Shift+H, in every editor of this window.
    highlights: Vec<editor::highlights::Highlight>,
    confirm: Option<Confirm>,
    open_request: Option<OpenKind>,
    /// The requested folder opens in a new window instead of this one.
    open_folder_in_new_window: bool,
    new_entry: Option<new_file::NewEntry>,
    /// Tab (doc id) to ask a file name for: an Untitled tab being saved, or Save As (needs the window).
    save_as_request: Option<u64>,
    /// The user chose to quit without saving: let the next close request through.
    quit_confirmed: bool,
    open_folder: Option<(OpenKind, String)>,
    /// A folder chosen with Open Folder while another is open: ask where to open it.
    open_folder_choice: Option<PathBuf>,
    search: SearchState,
    find: find::Find,
    search_replace: search_replace::SearchReplace,
    c_flags: c_flags::CFlags,
    goto_line: Option<goto_line::GotoLine>,
    lsp_edit: lsp_edit::LspEdit,

    lsp: problems::LanguageServers,
    problems: problems::Problems,
    goto_rx: Option<Receiver<goto::Outcome>>,
    /// The pending go to definition put an entry on `nav_back` (dropped if it finds nothing).
    goto_pushed: bool,
    /// Where we jumped from, for "go back".
    nav_back: Vec<(PathBuf, usize)>,
    /// Positions left with Go back, for Go forward (cleared by a new jump).
    nav_forward: Vec<(PathBuf, usize)>,
    install: Option<InstallJob>,
    install_prompt: Option<&'static str>,
    install_declined: HashSet<&'static str>,
    settings: Settings,
    fonts: fonts::Fonts,
    document_save: document_save::DocumentSave,
    settings_writer: SettingsWriter,
    sessions: session::Sessions,
    recovery: Option<recovery::Recovery>,
    /// Collapsed folders in the Changes tree, keyed "S:<path>" (staged) or "U:<path>".
    changes_collapsed: session::FolderSet<String>,
    /// Search-in-files matches in a document: ((doc id, version, search gen), byte ranges).
    search_marks: Option<((u64, u64, u64), SearchMarks)>,
    /// A firmware image (Intel HEX / S-record) being decoded for the memory view.
    firmware_rx: Option<Receiver<hex_view::DecodedFirmware>>,
    /// Bumped whenever `status` is replaced; keys the cached Changes rows.
    status_gen: u64,
    /// Visible Changes rows for (status_gen, tree view, collapsed folders), built once.
    changes_rows: Option<((u64, bool, usize), Vec<ChangeRow>)>,
    #[cfg(feature = "tour")]
    tour: Option<tour::Tour>,
}

impl App {
    pub fn new(
        cc: &eframe::CreationContext,
        startup: Startup,
        settings: Settings,
        settings_writer: SettingsWriter,
        session_writer: Option<Writer>,
    ) -> Self {
        let mut fonts = fonts::Fonts::default();
        fonts.start(&settings, &cc.egui_ctx);
        highlight::warm_up(cc.egui_ctx.clone());
        if cfg!(windows) {
            // A newer copy (e.g. a just-extracted portable) takes over the Explorer menu the user turned on.
            std::thread::spawn(crate::shell_menu::follow_newest);
        }
        if cfg!(target_os = "linux") {
            // Same for the desktop entry (app launcher and taskbar icon).
            std::thread::spawn(crate::desktop_entry::follow_newest);
        }
        settings.themes.apply(&cc.egui_ctx, settings.color_window);
        commands::set_overrides(&settings.shortcuts);
        cc.egui_ctx.global_style_mut(|s| {
            s.spacing.item_spacing.y = 3.0;
        });
        let mut app = App {
            ctx: cc.egui_ctx.clone(),
            title: String::new(),
            repo: None,
            vcs: None,
            repo_rx: None,
            repos: Default::default(),
            root: None,
            watcher: None,
            ignored: Vec::new(),
            ignored_off: Vec::new(),
            code_navigation: code_navigation::CodeNavigation::default(),
            recent: load_recent(),
            recent_commands: crate::recent_commands::RecentCommands::load(),
            terminals: Default::default(),
            tasks: Default::default(),
            side: Side::Explorer,
            side_open: true,
            tabs: Vec::new(),
            active: 0,
            next_doc_id: 0,
            snapshot: Default::default(),
            document_save: Default::default(),
            tree: HashMap::new(),
            explorer_rows: None,
            explorer_decorations: None,
            tree_loading: HashSet::new(),
            tree_requested: HashSet::new(),
            tree_rx: None,
            expanded: session::FolderSet::default(),
            explorer_revealed: None,
            explorer_scroll_to: None,
            tab_strip_shown: None,
            soft_tab: None,
            pinned_tabs: Default::default(),
            explorer_marked: None,
            explorer_selection: None,
            deletion: None,
            renaming: None,
            outline: Default::default(),
            status: Status::default(),
            status_rx: None,
            refresh_pending: false,
            pending_changes: Changes::default(),
            last_poll: Instant::now(),
            was_focused: None,
            branches: Vec::new(),
            stash: stash::State::default(),
            remotes: remotes::State::default(),
            commit_msg: String::new(),
            amend: false,
            graph: None,
            graph_sel: None,
            graph_compare: None,
            graph_reveal: false,
            graph_detail_active: false,
            graph_detail: commit_view::CommitView::default(),
            graph_rx: None,
            graph_limit: Self::INITIAL_GRAPH_LIMIT,
            graph_previous_limit: None,
            graph_more_blocked: false,
            graph_filter: Default::default(),
            graph_search: Default::default(),
            settings_page: Default::default(),
            fps: Default::default(),
            affix: None,
            shortcut_page: Default::default(),
            affix_last: None,
            graph_dialog: None,
            diff_rx: None,
            open_jobs: Vec::new(),
            reopen_jobs: Vec::new(),
            compare_path: None,
            bg_task: None,
            message: String::new(),
            activity: Default::default(),
            quick_open: None,
            picker: None,
            split: None,
            split_focused: false,
            split_find: Default::default(),
            preview: None,
            preview_wanted: false,
            reveal_rx: None,
            image_paste: None,
            note_title: None,
            alt_code: Default::default(),
            jira_steps: None,
            notes_panel: Default::default(),
            jira_image: None,
            insert_image_request: None,
            md_table: Default::default(),
            assist: Default::default(),
            call_hierarchy: None,
            last_caret: None,
            highlights: Vec::new(),
            confirm: None,
            open_request: None,
            open_folder_in_new_window: false,
            new_entry: None,
            save_as_request: None,
            quit_confirmed: false,
            open_folder: None,
            open_folder_choice: None,
            search: SearchState::default(),
            lsp: problems::LanguageServers::default(),
            problems: problems::Problems::default(),
            find: find::Find::default(),
            search_replace: search_replace::SearchReplace::default(),
            c_flags: c_flags::CFlags::default(),
            goto_line: None,
            lsp_edit: Default::default(),
            goto_rx: None,
            goto_pushed: false,
            nav_back: Vec::new(),
            nav_forward: Vec::new(),
            install: None,
            install_prompt: None,
            install_declined: HashSet::new(),
            settings,
            fonts,
            settings_writer,
            sessions: session::Sessions::new(session_writer, startup.window.clone()),
            recovery: recovery::Recovery::start(),
            changes_collapsed: session::FolderSet::default(),
            status_gen: 0,
            search_marks: None,
            firmware_rx: None,
            changes_rows: None,
            #[cfg(feature = "tour")]
            tour: tour::Tour::from_env(),
        };
        app.start_session(startup);
        app
    }

    fn activate_root(&mut self, root: PathBuf, ignored: Vec<String>) {
        self.clear_project();
        self.watcher = Some(Watcher::start(root.clone(), self.ctx.clone()));
        self.ignored_off = workspace::load_ignored_off(&root);
        self.ignored = ignored;
        self.root = Some(root);
        self.refresh_symbol_cache();
        self.search.cancel.store(true, Ordering::Relaxed);
        let opts = std::mem::take(&mut self.search.opts);
        // The query is kept; it runs in the new folder when submitted (Enter).
        self.search = SearchState {
            opts,
            ..SearchState::default()
        };
        self.reset_lsp();
        self.goto_rx = None;
        self.nav_back.clear();
        self.nav_forward.clear();
        self.last_poll = Instant::now();
        self.pending_changes.rediscover = true;
        self.refresh_vcs();
    }

    fn clear_project(&mut self) {
        self.call_hierarchy = None;
        self.open_jobs.clear();
        self.reopen_jobs.clear();
        self.diff_rx = None;
        self.preview = None;
        self.preview_wanted = false;
        self.close_split();
        self.compare_path = None;
        self.ignored_off.clear();
        self.explorer_revealed = None;
        self.explorer_scroll_to = None;
        self.explorer_marked = None;
        self.explorer_selection = None;
        self.deletion = None;
        self.renaming = None;
        self.code_navigation = code_navigation::CodeNavigation::default();
        self.root = None;
        self.search.opts.include.clear();
        self.search.opts.exclude.clear();
        self.search.show_filters = false;
        self.watcher = None;
        self.update_repository(None);
        self.repo_rx = None;
        self.repos = Default::default();
        self.ignored.clear();
        self.reset_sidebar_ui();
        self.tree.clear();
        self.explorer_rows = None;
        self.tree_loading.clear();
        self.tree_requested.clear();
        self.tree_rx = None;
        self.status_rx = None;
        self.refresh_pending = false;
        self.pending_changes = Changes::default();
        self.bg_task = None;
        self.amend = false;
        self.forget_tasks();
        self.quick_open = None;
        self.sessions.recent_files.clear();
        self.picker = None;
        self.confirm = None;
    }

    /// Folder to run tools in: the project, else the active file's folder.
    fn work_dir(&self) -> PathBuf {
        if let Some(r) = self.repo.clone().or_else(|| self.root.clone()) {
            return r;
        }
        match self.tabs.get(self.active) {
            Some(Tab::File(d)) => d.path.parent().map(PathBuf::from),
            _ => None,
        }
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
    }

    fn request_open_folder(&mut self, new_window: bool) {
        self.open_request = Some(OpenKind::Folder);
        self.open_folder_in_new_window = new_window;
    }

    /// Show `path` selected in Finder / File Explorer / the Linux file manager.
    pub(super) fn reveal_in_file_manager(&mut self, path: &Path) {
        let path = path.to_owned();
        self.reveal_rx = Some(background(&self.ctx, move || crate::reveal::reveal(&path)));
    }

    /// Starts another edittr process: an empty window, or one showing `folder`.
    fn new_window(&mut self, folder: Option<&Path>) {
        let spawned = std::env::current_exe().and_then(|exe| {
            let mut command = std::process::Command::new(exe);
            match folder {
                Some(folder) => command.arg(folder),
                None => command.arg(NEW_WINDOW_ARG),
            };
            command
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                command.creation_flags(CREATE_NO_WINDOW);
            }
            command.spawn()
        });
        // Reap the child when it exits so it doesn't linger as a zombie.
        match spawned {
            Ok(mut child) => drop(std::thread::spawn(move || child.wait())),
            Err(err) => self.message = format!("Could not open a new window: {err}"),
        }
    }

    fn open_requested_path(&mut self, frame: &eframe::Frame) {
        let Some(kind) = self.open_request.take() else { return };
        if self.quick_open.is_some()
            || self.picker.is_some()
            || self.confirm.is_some()
            || self.deletion.is_some()
            || self.install_prompt.is_some()
            || self.open_folder.is_some()
            || self.open_folder_choice.is_some()
            || self.search_replace.confirming()
            || self.c_flags.is_open()
        {
            return;
        }

        let mut picker = rfd::FileDialog::new().set_title(kind.title()).set_parent(frame);
        if let Some(root) = &self.root {
            picker = picker.set_directory(root);
        }
        #[cfg(target_os = "linux")]
        let (path, failed) = folder_picker::pick(kind, picker);
        #[cfg(not(target_os = "linux"))]
        let path = kind.pick(picker);

        if let Some(path) = path {
            match workspace::canonical(&path) {
                Ok(path) => self.open_picked_path(kind, path),
                Err(err) => self.message = format!("Could not open {}: {err}", path.display()),
            }
        }

        #[cfg(target_os = "linux")]
        if failed {
            self.open_folder = Some((kind, self.root.as_ref().map(|r| r.display().to_string()).unwrap_or_default()));
        }
    }

    fn open_picked_path(&mut self, kind: OpenKind, path: PathBuf) {
        match kind {
            OpenKind::File => self.open_file(&path),
            OpenKind::Folder => self.open_picked_folder(path),
        }
    }

    /// Open the folder chosen with Open Folder: in a new window if asked for, here if this
    /// window has no folder (or this one), else ask which.
    fn open_picked_folder(&mut self, path: PathBuf) {
        match self.folder_target(&path) {
            FolderTarget::NewWindow => self.new_window(Some(&path)),
            FolderTarget::Ask => self.open_folder_choice = Some(path),
            FolderTarget::Here => self.set_root(path),
        }
    }

    fn folder_target(&self, path: &Path) -> FolderTarget {
        if self.open_folder_in_new_window {
            FolderTarget::NewWindow
        } else if self.root.as_deref().is_some_and(|root| root != path) {
            FolderTarget::Ask
        } else {
            FolderTarget::Here
        }
    }

    fn open_folder_choice_dialog(&mut self, ctx: &egui::Context) {
        if let Some((path, new_window)) = self.open_folder_choice_ui(ctx) {
            if new_window {
                self.new_window(Some(&path));
            } else {
                self.set_root(path);
            }
        }
    }

    /// The folder and whether it goes in a new window, once chosen (Cancel: closes, None).
    fn open_folder_choice_ui(&mut self, ctx: &egui::Context) -> Option<(PathBuf, bool)> {
        let path = self.open_folder_choice.as_ref()?;
        let mut choice = None;
        egui::Modal::new(egui::Id::unique("open_folder_choice")).show(ctx, |ui| {
            ui.set_width(440.0);
            ui.heading(format!("Open {}", dir_name(path)));
            let full = path.display().to_string();
            ui.add(egui::Label::new(RichText::new(&full).weak()).truncate())
                .on_hover_text(&full);
            if let Some(root) = &self.root {
                ui.label(format!("This window has {} open.", dir_name(root)));
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui
                    .button(format!("{} This window", ic::APP_WINDOW))
                    .on_hover_text("Enter")
                    .clicked()
                    || ui.input(|i| i.key_pressed(Key::Enter))
                {
                    choice = Some(Some(false));
                }
                if ui.button(format!("{} New window", ic::ARROW_SQUARE_OUT)).clicked() {
                    choice = Some(Some(true));
                }
                if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                    choice = Some(None);
                }
            });
        });
        let new_window = choice?;
        let path = self.open_folder_choice.take()?;
        new_window.map(|new_window| (path, new_window))
    }

    /// Path shown relative to the project when possible.
    fn display_path(&self, p: &Path) -> String {
        self.root
            .as_ref()
            .and_then(|r| p.strip_prefix(r).ok())
            .unwrap_or(p)
            .display()
            .to_string()
    }

    // --------------------------------------------------------- source control

    fn repository(&self) -> Option<(PathBuf, Vcs)> {
        Some((self.repo.clone()?, self.vcs?))
    }

    fn refresh_vcs(&mut self) {
        self.refresh_pending = true;
        self.start_refresh();
    }

    fn start_refresh(&mut self) {
        if self.status_rx.is_some() || self.repo_rx.is_some() || self.bg_task.is_some() || !self.refresh_pending {
            return;
        }
        self.refresh_pending = false;
        let changes = std::mem::take(&mut self.pending_changes);
        let files: Vec<_> = self
            .tabs
            .iter()
            .filter_map(|tab| match tab {
                // Unsaved documents too: an outside change is reported, never applied silently.
                Tab::File(doc) if (changes.rescan || changes.affects(&doc.path)) && !self.writing_document(&doc.path) => {
                    Some((doc.path.clone(), doc.id, doc.version, doc.saved_encoding))
                }
                _ => None,
            })
            .collect();
        let root = self
            .root
            .clone()
            .filter(|_| changes.rediscover || (self.repo.is_none() && changes.vcs));
        let repository = self.repository();
        if root.is_none() && repository.is_none() && files.is_empty() {
            return;
        }
        let (ignored, previous, choice) = (self.ignored.clone(), self.repos.list.clone(), self.repos.choice);
        let known = self.repos.known();
        self.status_rx = Some(background(&self.ctx, move || {
            // Rediscovery keeps the active repository while it still exists, else takes the
            // one containing the project, else the first nested one.
            let (repos, repository) = match root {
                Some(root) => {
                    let repos = vcs::discover(&root, &ignored);
                    let active = repository.filter(|r| repos.contains(r)).or_else(|| repos.first().cloned());
                    (repos, active)
                }
                None => (known, repository),
            };
            let (status, branches) = repository
                .as_ref()
                .map_or_else(|| (None, Vec::new()), |(repo, vcs)| (Some(vcs.status(repo)), vcs.branches(repo)));
            let stashes = repository.as_ref().map_or_else(|| Ok(Vec::new()), |(repo, vcs)| vcs.stashes(repo));
            let active = repository
                .as_ref()
                .zip(status.as_ref())
                .map(|((repo, _), status)| (repo.as_path(), status));
            let repos = repositories::summarize(&repos, active, &previous, &changes);
            let files = files
                .into_iter()
                .filter_map(|(path, id, version, encoding)| {
                    file_open::read_disk_text(&path, Some(encoding))
                        .ok()
                        .flatten()
                        .map(|text| (id, version, text))
                })
                .collect();
            VcsRefresh {
                repository,
                status,
                branches,
                stashes,
                refresh_git_history: changes.vcs || changes.rediscover,
                files,
                repos,
                choice,
            }
        }));
    }

    fn update_repository(&mut self, repository: DetectedRepo) -> bool {
        if self.repository() == repository {
            return false;
        }
        (self.repo, self.vcs) = match repository {
            Some((root, vcs)) => (Some(root), Some(vcs)),
            None => (None, None),
        };
        self.status = Status::default();
        self.status_gen += 1;
        self.branches.clear();
        self.stash = stash::State::default();
        self.close_remotes();
        self.clear_stash_picker();
        if matches!(self.confirm, Some(Confirm::DropStash(_))) {
            self.confirm = None;
        }
        self.graph = None;
        self.graph_sel = None;
        self.graph_compare = None;
        self.graph_detail = commit_view::CommitView::default();
        self.graph_rx = None;
        self.graph_limit = Self::INITIAL_GRAPH_LIMIT;
        self.graph_previous_limit = None;
        self.graph_more_blocked = false;
        self.graph_filter = Default::default();
        self.graph_search = Default::default();
        self.graph_dialog = None;
        self.diff_rx = None;
        for tab in &mut self.tabs {
            if let Tab::File(doc) = tab {
                doc.clear_blame();
            }
        }
        true
    }

    fn refresh_history(&mut self) {
        if self.tabs.iter().any(|t| matches!(t, Tab::Graph)) {
            self.load_graph(true);
        }
    }

    const INITIAL_GRAPH_LIMIT: usize = 2000;

    /// Doubles the number of loaded commits, if there are older ones and nothing is being loaded.
    pub(super) fn load_more_history(&mut self) {
        if self.graph_rx.is_some() || self.graph_more_blocked || !self.graph.as_ref().is_some_and(|graph| graph.more) {
            return;
        }
        let Some(limit) = self.graph_limit.checked_mul(2) else { return };
        self.graph_previous_limit = Some(self.graph_limit);
        self.graph_limit = limit;
        self.load_graph(false);
    }

    fn load_graph(&mut self, refresh: bool) {
        let Some((repo, vcs)) = self.repository() else { return };
        let (tx, rx) = channel();
        let ctx = self.ctx.clone();
        let limit = self.graph_limit;
        let show_cached = self.graph_previous_limit.is_none();
        let mut filter = self.graph_filter.selected.clone();
        std::thread::spawn(move || {
            let build = |page: vcs::HistoryPage| {
                let mut graph = Graph::build(page.commits);
                graph.more = page.more;
                graph
            };
            let publish_cached = |cached| {
                if show_cached {
                    let _ = tx.send(graph_filter::HistoryUpdate::Cached(build(cached)));
                    ctx.request_repaint();
                }
            };
            let result = vcs.history(&repo, limit, &mut filter, refresh, publish_cached);
            let _ = tx.send(graph_filter::HistoryUpdate::Finished(result.map(|page| (build(page), filter))));
            ctx.request_repaint();
        });
        // Replacing the receiver discards results from the previous repository, filter or limit.
        self.graph_rx = Some(rx);
    }

    fn spawn_vcs(&mut self, operation: VcsOperation, work: impl FnOnce(Vcs, &Path) -> Result<String, String> + Send + 'static) {
        let Some(repository) = self.repository() else { return };
        self.spawn_vcs_in(repository, operation, work);
    }

    /// Like `spawn_vcs`, in a given repository (a file's own, which may not be the active one).
    fn spawn_vcs_in(
        &mut self,
        (repo, vcs): (PathBuf, Vcs),
        operation: VcsOperation,
        work: impl FnOnce(Vcs, &Path) -> Result<String, String> + Send + 'static,
    ) {
        if self.bg_task.is_some() {
            return;
        }
        let rx = background(&self.ctx, move || work(vcs, &repo));
        self.message = format!("{}…", operation.label());
        self.bg_task = Some(VcsJob { operation, rx });
    }

    fn stage_change(&mut self, path: Option<String>, stage: bool) {
        let label = if stage { "Stage" } else { "Unstage" };
        self.spawn_vcs(VcsOperation::Change(label), move |vcs, repo| {
            vcs.stage(repo, path.as_deref(), stage)
        });
    }

    fn stage_buffer_hunk(
        &mut self,
        repository: (PathBuf, Vcs),
        path: String,
        base: git::BufferBase,
        text: String,
        crlf: bool,
        hunk: crate::diff::Hunk,
    ) {
        let file = repository.0.join(&path);
        self.spawn_vcs_in(repository, VcsOperation::Hunk("Stage hunk", file), move |vcs, repo| {
            vcs.stage_buffer_hunk(repo, &path, base, &text, crlf, hunk)
        });
    }

    fn apply_diff_hunk(&mut self, tab: usize, hunk: crate::diff::Hunk) {
        if self.bg_task.is_some() {
            return;
        }
        let Some(Tab::Diff(d)) = self.tabs.get(tab) else { return };
        let Some((change, staged)) = d.source.git_hunks() else { return };
        let Some(snapshot) = &d.hunk_snapshot else { return };
        if d.hunks_stale {
            return;
        }
        let (snapshot, change, ignore_eol) = (snapshot.clone(), change.clone(), d.ignore_eol);
        let label = if staged { "Unstage hunk" } else { "Stage hunk" };
        self.spawn_vcs(VcsOperation::Hunk(label, d.path.clone()), move |vcs, repo| {
            vcs.apply_diff_hunk(repo, &change, staged, ignore_eol, &snapshot, hunk)
        });
    }

    /// Keep the active file's inline blame current: rerun after edits pause.
    fn poll_blame(&mut self, ctx: &egui::Context) {
        const SETTLE: Duration = Duration::from_millis(700);
        if !self.settings.inline_blame {
            return;
        }
        let Some(Tab::File(doc)) = self.tabs.get(self.active) else {
            return;
        };
        let Some((repo, vcs)) = self.repo_of(&doc.path) else {
            return;
        };
        let Some(Tab::File(doc)) = self.tabs.get_mut(self.active) else {
            return;
        };
        if let Some(rx) = &doc.blame_rx
            && let Ok((version, res)) = rx.try_recv()
        {
            doc.blame_rx = None;
            doc.blame = res.ok();
            doc.blame_version = Some(version);
        }
        // Git blames the live buffer, so it follows edits. Svn blames the saved file
        // (it may need the server): once per open and after each save.
        let fresh = match vcs {
            Vcs::Git => doc.blame_version == Some(doc.version),
            Vcs::Svn => doc.blame_version.is_some(),
        };
        if doc.blame_rx.is_some() || fresh || doc.text.len() > 2_000_000 {
            return;
        }
        if let Some(t) = doc.edited_at
            && t.elapsed() < SETTLE
        {
            ctx.request_repaint_after(SETTLE - t.elapsed());
            return;
        }
        let Ok(rel) = doc.path.strip_prefix(&repo) else { return };
        let rel = rel.to_string_lossy().replace('\\', "/");
        let (text, version, ctx, crlf) = (
            self.snapshot.get(doc.id, doc.version, &doc.text),
            doc.version,
            ctx.clone(),
            doc.crlf,
        );
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let res = match vcs {
                Vcs::Git => blame::git_with_endings(&repo, &rel, &text, crlf),
                Vcs::Svn => vcs::blame(vcs, &repo, &rel).map(|lines| blame::from_svn(&lines)),
            };
            let _ = tx.send((version, res));
            ctx.request_repaint();
        });
        doc.blame_rx = Some(rx);
    }

    fn poll_background(&mut self, ctx: &egui::Context) {
        if self.fonts.poll(&mut self.settings, ctx) {
            self.save_settings(ctx);
        }
        self.poll_open_files();
        self.poll_jira_image();
        if let Some(Err(err)) = receive(&mut self.reveal_rx) {
            self.message = err;
        }
        self.poll_file_history();
        self.poll_hex_tabs(ctx);
        self.poll_goto();
        self.poll_terminals();
        self.poll_tasks();
        self.poll_problems();
        self.poll_c_flags();
        self.poll_picker();
        self.poll_outline();
        self.poll_call_hierarchy();
        self.poll_search(ctx);
        self.poll_project_replace(ctx);
        self.poll_find_edit();
        if let Some(err) = self.settings_writer.errors.try_iter().last() {
            self.message = format!("Could not save settings: {err}");
        }
        self.poll_project_changes(ctx);
        self.poll_code_navigation();
        self.poll_document_saves();
        self.poll_deletion();
        self.poll_vcs(ctx);
        self.poll_blame(ctx);
        self.poll_markers();
        self.start_refresh();
        if let Some(entries) = receive(&mut self.tree_rx) {
            self.explorer_rows = None;
            self.tree
                .extend(entries.into_iter().filter(|(dir, _)| self.tree_loading.contains(dir)));
        }
        if self.tree_rx.is_none() {
            self.tree_loading.clear();
        }
        if let Some(q) = &mut self.quick_open {
            if let Some(recent) = receive(&mut q.recent_rx) {
                q.recent_count = recent.paths.len();
                q.files = recent;
                q.matched_query = None;
            }
            if q.recent_rx.is_none()
                && let Some(mut files) = receive(&mut q.files_rx)
            {
                q.files.paths.append(&mut files.paths);
                q.files.lower.append(&mut files.lower);
                q.matched_query = None;
            }
        }
    }

    fn poll_vcs(&mut self, _ctx: &egui::Context) {
        if let Some(detected) = receive(&mut self.repo_rx) {
            self.pending_changes.rediscover = true;
            match detected {
                Ok(repository) => {
                    if self.update_repository(repository) {
                        self.refresh_symbol_cache();
                        self.refresh_history();
                    }
                    self.refresh_vcs();
                }
                Err(e) => self.message = e,
            }
        }
        if let Some(refresh) = receive(&mut self.status_rx) {
            self.repos.list = refresh.repos;
            if refresh.choice != self.repos.choice {
                // The user picked another repository meanwhile: this status is not its.
                self.refresh_pending = true;
            } else if self.bg_task.is_none() && self.repo_rx.is_none() {
                let repo_changed = self.update_repository(refresh.repository);
                if repo_changed {
                    self.refresh_symbol_cache();
                }
                if let Some(status) = refresh.status {
                    match status {
                        Ok(status) => {
                            self.status = status;
                            self.status_gen += 1;
                        }
                        Err(e) => self.message = e,
                    }
                }
                self.branches = refresh.branches;
                match refresh.stashes {
                    Ok(stashes) => self.stash.entries = stashes,
                    Err(error) => self.message = format!("Could not list stashes: {error}"),
                }
                if repo_changed || (refresh.refresh_git_history && self.vcs == Some(Vcs::Git)) {
                    self.refresh_history();
                }
            }
            for (id, version, disk) in refresh.files {
                if let Some(doc) = self.tabs.iter_mut().find_map(|tab| match tab {
                    Tab::File(doc) if doc.id == id && version >= doc.disk_version => Some(doc),
                    _ => None,
                }) {
                    // `saved` is what edittr last read or wrote: anything else came from elsewhere.
                    // Nothing is reloaded until the user chooses (see `disk_changed_bar`).
                    let endings_changed = disk.crlf != doc.saved_crlf && disk.text.contains('\n');
                    doc.disk = (endings_changed || disk.encoding != doc.saved_encoding || disk.text != doc.saved).then_some(disk);
                }
            }
        }
        if let Some(job) = &self.bg_task {
            let result = match job.rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Disconnected) => Some(Err("Source control worker stopped".into())),
                Err(TryRecvError::Empty) => None,
            };
            if let Some(result) = result {
                let operation = self.bg_task.take().unwrap().operation;
                let hunk_path = match &operation {
                    VcsOperation::Hunk(_, path) => Some(path.clone()),
                    _ => None,
                };
                let label = operation.label();
                let refresh_graph = matches!(operation, VcsOperation::Graph(_) | VcsOperation::Stash(_));
                let remote_changed = matches!(operation, VcsOperation::Remote(_));
                match result {
                    Ok(out) => {
                        self.message = out
                            .lines()
                            .last()
                            .filter(|s| !s.is_empty())
                            .map_or_else(|| format!("{label} done"), str::to_string);
                        match operation {
                            VcsOperation::Commit(draft, amend) => {
                                if self.commit_msg == draft && self.amend == amend {
                                    self.commit_msg.clear();
                                    self.amend = false;
                                }
                                self.refresh_history();
                            }
                            VcsOperation::Discard(path) => {
                                if let Some(parent) = path.parent() {
                                    self.invalidate_tree(|dir| dir == parent);
                                }
                                self.pending_changes.paths.insert(path);
                            }
                            VcsOperation::History(_) | VcsOperation::Remote(_) => self.refresh_history(),
                            VcsOperation::ReviewStage { repo, mut reviewed, next } => {
                                let still_reviewing = matches!(self.tabs.get(self.active), Some(Tab::Diff(d)) if matches!(&d.source, DiffSource::Vcs { repo: current_repo, vcs: Vcs::Git, change, staged: false } if *current_repo == repo && change.path == reviewed.path));
                                if still_reviewing
                                    && self.diff_rx.is_none()
                                    && self.repository().is_some_and(|(current, vcs)| current == repo && vcs == Vcs::Git)
                                {
                                    if let Some(next) = next {
                                        self.open_diff(&next, false);
                                    } else {
                                        if reviewed.code == '?' {
                                            reviewed.code = 'A';
                                        }
                                        self.open_diff(&reviewed, true);
                                    }
                                }
                            }
                            VcsOperation::Graph(_) | VcsOperation::Change(_) | VcsOperation::Stash(_) | VcsOperation::Hunk(..) => {}
                        }
                    }
                    Err(e) => {
                        self.message = format!("{label} failed: {e}");
                        if let VcsOperation::Graph(vcs::HistoryAction::Git(crate::git::HistoryAction::DeleteBranch {
                            name,
                            force: false,
                        })) = &operation
                        {
                            self.offer_force_delete(name.clone());
                        }
                    }
                }
                self.activity.observe(&self.message);
                if remote_changed {
                    self.remotes_changed();
                }
                if let Some(path) = hunk_path {
                    for tab in &mut self.tabs {
                        if let Tab::Diff(d) = tab
                            && d.path == path
                            && matches!(d.source, DiffSource::Vcs { vcs: Vcs::Git, .. })
                        {
                            d.hunks_stale = true;
                        }
                    }
                    self.refresh_diff();
                }
                if refresh_graph {
                    self.refresh_history();
                }
                self.refresh_vcs();
            }
        }
        while let Some(rx) = &self.graph_rx {
            use graph_filter::HistoryUpdate;
            let update = match rx.try_recv() {
                Ok(update) => update,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => HistoryUpdate::Finished(Err("History load stopped".into())),
            };
            let graph = match update {
                HistoryUpdate::Cached(graph) => graph,
                HistoryUpdate::Finished(result) => {
                    self.graph_rx = None;
                    let previous_limit = self.graph_previous_limit.take();
                    match result {
                        Ok((graph, filter)) => {
                            self.graph_filter.selected = filter;
                            self.graph_more_blocked = false;
                            graph
                        }
                        Err(error) => {
                            if let Some(limit) = previous_limit {
                                self.graph_limit = limit;
                            }
                            // A successful refresh or reopen allows another attempt near the end.
                            self.graph_more_blocked = true;
                            self.message = error;
                            break;
                        }
                    }
                }
            };
            self.graph_sel = self.graph_sel.and_then(|row| {
                let selected = &self.graph.as_ref()?.commits.get(row)?.hash;
                graph.commits.iter().position(|c| &c.hash == selected)
            });
            if self.graph_sel.is_none() {
                self.graph_detail.clear_selection();
            }
            if let Some(old) = self.graph.replace(Arc::new(graph)) {
                // Freeing a long history takes a while.
                std::thread::spawn(move || drop(old));
            }
        }
        let _ = self.graph_detail.poll();
        for tab in &mut self.tabs {
            if let Tab::Stash(view) = tab
                && let Some(error) = view.detail.poll()
            {
                self.message = format!("Could not view stash diff: {error}");
            }
        }
        self.poll_loaded_diff();
    }

    fn poll_project_changes(&mut self, ctx: &egui::Context) {
        let mut changes = self.watcher.as_ref().map_or_else(Changes::default, Watcher::take);
        let watcher_rescan = changes.rescan;
        if let Some(error) = self.watcher.as_ref().and_then(Watcher::error) {
            self.watcher = None;
            self.message = format!("File watcher unavailable. Checking for changes while focused: {error}");
        }
        let focused = window_focused(ctx);
        let gained_focus = self.was_focused.replace(focused) == Some(false) && focused;
        if gained_focus {
            // Notes may have changed in other apps.
            self.notes_panel.mark_stale();
        }
        if self.root.is_some() && focused {
            let interval = if self.watcher.is_some() { SAFETY_POLL } else { FALLBACK_POLL };
            if gained_focus || self.last_poll.elapsed() >= interval {
                self.last_poll = Instant::now();
                changes.rescan = true;
                changes.rediscover = true;
            }
            ctx.request_repaint_after(interval.saturating_sub(self.last_poll.elapsed()));
        } else if gained_focus {
            changes.rescan = true;
        }
        self.compilation_database_changed(&changes, watcher_rescan);
        self.symbol_cache_changed(&changes, watcher_rescan);
        self.invalidate_editorconfigs(&changes, watcher_rescan);
        if changes.rescan || !changes.dirs.is_empty() {
            self.invalidate_tree(|dir| changes.rescan || changes.dirs.contains(dir) || changes.affects(dir));
        }
        if changes.vcs || changes.rescan || changes.rediscover {
            // A commit, checkout or revert changes the committed text the markers diff against.
            self.reset_markers();
        }
        for tab in &mut self.tabs {
            // Only a stat on a worker; decoded again if the size or modification time changed.
            if let Tab::Image(viewer) = tab
                && (changes.rescan || changes.affects(&viewer.path))
            {
                viewer.reload(ctx);
            }
        }
        if changes.rescan || changes.rediscover || changes.vcs || !changes.paths.is_empty() {
            self.pending_changes.merge(changes);
            self.refresh_pending = true;
        }
    }

    // --------------------------------------------------------------- tabs

    /// Document commands follow the focused pane, including the working copy of a live diff.
    fn focused_document_index(&self) -> usize {
        if let Some(index) = self.split.filter(|_| self.split_focused) {
            return index;
        }
        self.live_diff_doc(self.active).unwrap_or(self.active)
    }

    fn activate_tab(&mut self, index: usize) {
        self.active = index;
        self.record_tab_recent(index);
    }

    fn record_tab_recent(&mut self, index: usize) {
        let Some(root) = &self.root else { return };
        let path = match self.tabs.get(index) {
            Some(Tab::File(doc)) if !doc.untitled => &doc.path,
            Some(Tab::Large(viewer)) => &viewer.path,
            Some(Tab::Hex(viewer)) if !viewer.comparing() => &viewer.path,
            Some(Tab::Image(viewer)) if !viewer.comparing() => &viewer.path,
            _ => return,
        };
        self.sessions.record_recent_file(root, path);
    }

    /// Diagnostics of tab `i` as (line, col, end line, end col, color).
    fn squiggles_for(&self, i: usize, v: &egui::Visuals) -> Vec<(usize, usize, usize, usize, Color32, String)> {
        let Some(Tab::File(doc)) = self.tabs.get(i) else {
            return Vec::new();
        };
        self.diagnostics_for(&doc.path)
            .iter()
            .map(|d| {
                let color = match d.severity {
                    crate::diagnostics::Severity::Error => v.error_fg_color,
                    crate::diagnostics::Severity::Warning => v.warn_fg_color,
                    _ => v.hyperlink_color.gamma_multiply(0.7),
                };
                (d.line, d.col_start, d.end_line, d.col_end, color, d.message.clone())
            })
            .collect()
    }

    fn switch_pane(&mut self) {
        let Some(side) = self.split else {
            self.message = "Split the editor first".into();
            return;
        };
        let right = !self.split_focused;
        let index = if right { side } else { self.active };
        let Some(Tab::File(doc)) = self.tabs.get_mut(index) else {
            self.message = "Select a text file in the main pane first".into();
            return;
        };
        // Focus the existing widget without moving its caret or replacing its selections.
        doc.focus_pane = Some(u8::from(right));
        self.split_focused = right;
        self.ctx.request_repaint();
    }

    fn pane_accent(ui: &egui::Ui) {
        let rect = ui.available_rect_before_wrap();
        ui.painter().line_segment(
            [rect.left_top(), rect.right_top()],
            egui::Stroke::new(2.0, ui.visuals().selection.stroke.color),
        );
    }

    /// The second editor (Open to the Side), on the right of the main one. It can show another
    /// file, or the same one with its own caret, selections, scroll and find bar.
    fn split_pane(&mut self, ui: &mut egui::Ui) {
        let Some(si) = self.split else { return };
        if !matches!(self.tabs.get(si), Some(Tab::File(_))) {
            self.close_split();
            return;
        }
        // The same document as the main editor: draw with the split's own view of it.
        let same = si == self.active;
        let diags = self.squiggles_for(si, ui.visuals());
        let settings = &self.settings;
        let highlights = &self.highlights;
        let files: Vec<(usize, String)> = self
            .tabs
            .iter()
            .enumerate()
            .filter_map(|(i, t)| match t {
                Tab::File(d) => Some((i, d.name())),
                _ => None,
            })
            .collect();
        let dialog_open = !self.split_focused;
        let switch_hint = commands::entry(Command::SwitchPane).shortcut_text(ui.ctx());
        let (mut close, mut goto, mut context_command, mut gutter_click, mut pick, mut focused) = (false, None, None, None, None, false);
        let split_find = &mut self.split_find;
        egui::Panel::right("split-pane")
            .resizable(true)
            .default_size(ui.available_width() / 2.0)
            .min_size(200.0)
            .show(ui, |ui| {
                let Some(Tab::File(doc)) = self.tabs.get_mut(si) else { return };
                if same {
                    doc.swap_view();
                }
                if !dialog_open {
                    Self::pane_accent(ui);
                }
                ui.horizontal(|ui| {
                    egui::ComboBox::from_id_salt("split-file")
                        .selected_text(RichText::new(if doc.dirty() { format!("● {}", doc.name()) } else { doc.name() }).strong())
                        .show_ui(ui, |ui| {
                            for (i, name) in &files {
                                if ui.selectable_label(*i == si, name).clicked() {
                                    pick = Some(*i);
                                }
                            }
                        })
                        .response
                        .on_hover_text(format!("Choose the file on the right. Switch panes with {switch_hint}."));
                    if same {
                        ui.weak("same file, own view");
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if icon_button(ui, ic::X).on_hover_text("Close the split").clicked() {
                            close = true;
                        }
                    });
                });
                ui.separator();
                split_find.bar(ui, doc, dialog_open);
                if settings.sticky_scroll
                    && let Some(scopes) = self.outline.sticky_scopes((doc.id, doc.version))
                {
                    doc.ed.set_sticky_outline(doc.version, scopes);
                }
                let marks = split_find.byte_matches(doc);
                let out = editor(
                    ui,
                    doc,
                    settings,
                    None,
                    &diags,
                    marks.as_deref().map_or(&[], Vec::as_slice),
                    1,
                    None,
                    &[],
                    highlights,
                );
                split_find.after_editor(ui, doc);
                goto = out.goto;
                context_command = out.context_command;
                gutter_click = out.gutter_click;
                focused = out.focused;
                if same {
                    doc.swap_view();
                }
            });
        if focused {
            self.split_focused = true;
        }
        if close {
            self.close_split();
            return;
        }
        if let Some(i) = pick {
            self.show_in_split(i);
            self.split_focused = false;
            self.switch_pane();
            return;
        }
        self.gutter_popup(ui, si, 1, gutter_click);
        if let Some(idx) = goto {
            // Go to definition from the side editor: make it the active one first.
            self.activate_tab(si);
            self.go_to_definition(idx, &self.ctx.clone());
        }
        if let Some(command) = context_command {
            self.activate_tab(si);
            self.run_command(command);
        }
    }

    /// Shows tab `i` in the split (opening the split if needed).
    fn show_in_split(&mut self, i: usize) {
        if let Some(old) = self.split.filter(|&old| old != i)
            && let Some(Tab::File(doc)) = self.tabs.get_mut(old)
        {
            doc.drop_view();
        }
        self.preview = None;
        self.preview_wanted = false;
        self.split = Some(i);
    }

    fn close_split(&mut self) {
        if let Some(si) = self.split.take()
            && let Some(Tab::File(doc)) = self.tabs.get_mut(si)
        {
            doc.drop_view();
        }
        self.split_focused = false;
        self.split_find = Default::default();
    }

    fn add_file_tab(&mut self, path: &Path, text: String, crlf: bool, encoding: Encoding) {
        let doc = Doc::new(self.next_doc_id, path, text, crlf, encoding, self.settings.tab_size);
        self.tabs.push(Tab::File(doc));
        self.next_doc_id += 1;
        self.prime_editorconfig(path.to_owned());
    }

    fn disk_changed(&mut self, i: usize, action: DiskAction) {
        let Some(Tab::File(doc)) = self.tabs.get_mut(i) else { return };
        let Some(disk) = doc.disk.clone() else { return };
        match action {
            DiskAction::Reload => doc.reload(disk),
            DiskAction::KeepMine => {
                // The editor text now differs from the file: it shows as unsaved, and saving wins.
                doc.version += 1;
                doc.disk_version = doc.version;
                doc.mark_saved(disk.text, disk.crlf, disk.encoding);
            }
            DiskAction::Compare => {
                let title = format!("{} (on disk ↔ editor)", doc.name());
                let path = doc.path.clone();
                let source = DiffSource::Disk {
                    disk: disk.raw_crlf.unwrap_or_else(|| Arc::from(disk.text)),
                    editor: Arc::from(doc.text.as_str()),
                    editor_crlf: doc.crlf,
                };
                self.load_diff(title, path, source, false);
            }
        }
    }

    fn show_tab(&mut self, tab: Tab) {
        // Hex and picture comparisons share one tab.
        fn binary_comparison(tab: &Tab) -> bool {
            matches!(tab, Tab::Hex(v) if v.comparing()) || matches!(tab, Tab::Image(v) if v.comparing())
        }
        self.unfocus_pending_opens();
        // Reuse the existing diff / graph tab rather than piling up new ones.
        let same_kind = |t: &Tab| {
            matches!(
                (t, &tab),
                (Tab::Diff(_), Tab::Diff(_))
                    | (Tab::Graph, Tab::Graph)
                    | (Tab::Stash(_), Tab::Stash(_))
                    | (Tab::Settings, Tab::Settings)
                    | (Tab::FileHistory(_), Tab::FileHistory(_))
            ) || (binary_comparison(t) && binary_comparison(&tab))
        };
        if let Some(i) = self.tabs.iter().position(same_kind) {
            self.tabs[i] = tab;
            self.active = i;
        } else {
            self.tabs.push(tab);
            self.active = self.tabs.len() - 1;
        }
    }

    fn open_diff(&mut self, change: &FileChange, staged: bool) {
        let Some((repo, vcs)) = self.repository() else { return };
        let kind = if staged {
            "staged"
        } else if vcs.has_index() {
            "working tree"
        } else {
            "working copy"
        };
        let title = format!("{} ({kind})", file_name(&change.path));
        let path = workspace::plain_path(&repo.join(&change.path));
        let source = DiffSource::Vcs {
            repo,
            vcs,
            change: change.clone(),
            staged,
        };
        self.load_diff(title, path, source, false);
    }

    fn refresh_diff(&mut self) {
        if self.diff_rx.is_some() {
            return;
        }
        if let Some(d) = self.tabs.iter().find_map(|tab| match tab {
            Tab::Diff(d)
                if d.hunks_stale
                    || ((d.inline || !d.live.as_ref().is_some_and(|live| live.editable()))
                        && d.ignore_eol != self.settings.diff_ignore_eol
                        && !matches!(d.source, DiffSource::Commit)) =>
            {
                Some(d)
            }
            _ => None,
        }) {
            self.load_diff(d.title.clone(), d.path.clone(), d.source.clone(), true);
        }
    }

    fn load_diff(&mut self, title: String, path: PathBuf, mut source: DiffSource, refresh: bool) {
        let ignore_eol = self.settings.diff_ignore_eol;
        let first_change = self.settings.diff_first_change && !refresh;
        let ctx = self.ctx.clone();
        self.diff_rx = Some(background(&self.ctx, move || {
            let mut live = None;
            let (text, only_line_endings) = match &mut source {
                DiffSource::Vcs { repo, vcs, change, staged } => {
                    if refresh
                        && *vcs == Vcs::Git
                        && let Ok(status) = vcs.status(repo)
                    {
                        let changes = if *staged { status.staged } else { status.unstaged };
                        if let Some(current) = changes.into_iter().find(|c| c.path == change.path) {
                            *change = current;
                        } else {
                            // An open buffer can still differ when the disk and index match.
                            change.code = 'M';
                        }
                    }
                    let binary = !refresh && !*staged && crate::hex::Source::open(&path).and_then(|file| file.is_binary()).unwrap_or(false);
                    if binary {
                        return hex_view::vcs_comparison(path, title, *vcs, repo, change, *staged, &ctx);
                    }
                    let diff = vcs.diff(repo, change, *staged, ignore_eol);
                    if !refresh && hex_view::binary_patch(&diff.text) {
                        return hex_view::vcs_comparison(path, title, *vcs, repo, change, *staged, &ctx);
                    }
                    // Unstaged changes can be edited in place. Load both sides off the UI thread.
                    if !*staged
                        && change.code != 'D'
                        && path.is_file()
                        && let Ok(Some(disk)) = read_doc_text(&path)
                    {
                        let base = match change.code {
                            '?' | 'A' => Some(String::new()),
                            _ => vcs.diff_base(repo, &change.path),
                        };
                        live = base.map(|base| Box::new(diff_edit::LiveDiff::new(&path, base, Some(disk))));
                    }
                    (diff.text, diff.only_line_endings)
                }
                DiffSource::Disk { disk, editor, editor_crlf } => {
                    let editor = crate::diff::with_editor_eol(editor, *editor_crlf);
                    disk_vs_editor(&path, disk, &editor, ignore_eol)
                }
                DiffSource::Commit => (String::new(), false),
            };
            let mut tab = DiffTab::new(title, path, &text, source, ignore_eol, only_line_endings);
            if live.is_none() && tab.source.git_hunks().is_some() && tab.has_changes() {
                tab.hunk_snapshot = Some(Arc::from(text));
            }
            if live.is_some() {
                tab.live = live;
            }
            if let Some(live) = &mut tab.live {
                live.first_change = first_change;
            }
            Ok((Tab::Diff(Box::new(tab)), refresh))
        }));
    }

    fn open_graph(&mut self) {
        if self.graph_rx.is_none() {
            self.load_graph(false);
        }
        self.show_tab(Tab::Graph);
    }

    fn close_tab(&mut self, i: usize, force: bool) {
        self.close_tabs(vec![i], force);
    }

    /// Close several tabs at once, asking first if any has unsaved changes.
    fn close_tabs(&mut self, mut idx: Vec<usize>, force: bool) {
        idx.retain(|&i| i < self.tabs.len());
        idx.sort_unstable();
        idx.dedup();
        if idx.is_empty() {
            return;
        }
        // A terminal by itself has its own question.
        if !force
            && let [i] = idx[..]
            && let Tab::Terminal(id) = self.tabs[i]
        {
            self.request_close_terminal(id);
            return;
        }
        let asks = |tab: &Tab| match tab {
            Tab::File(doc) => doc.dirty(),
            Tab::Terminal(id) => self.terminals.get(*id).is_some_and(|tab| tab.busy().is_some()),
            _ => false,
        };
        if !force && idx.iter().any(|&i| asks(&self.tabs[i])) {
            self.confirm = Some(Confirm::CloseTabs(idx));
            return;
        }
        let terminals: Vec<u64> = idx
            .iter()
            .filter_map(|&i| match self.tabs[i] {
                Tab::Terminal(id) => Some(id),
                _ => None,
            })
            .collect();
        self.remove_tabs(&idx);
        for id in terminals {
            self.end_terminal(id);
        }
    }

    fn close_unpinned_tabs(&mut self, idx: Vec<usize>) {
        self.close_tabs(idx.into_iter().filter(|i| !self.pinned_tabs.contains(i)).collect(), false);
    }

    /// Remove the tabs at `idx` (ascending) and show a neighbor of the active one if it was
    /// among them.
    fn remove_tabs(&mut self, idx: &[usize]) {
        if let Some(si) = self.split {
            match idx.binary_search(&si) {
                Ok(_) => self.close_split(),
                Err(before) => self.split = Some(si - before),
            }
        }
        let active_closed = idx.contains(&self.active);
        let removed_before_active = idx.iter().filter(|&&i| i < self.active).count();
        self.pinned_tabs = self
            .pinned_tabs
            .drain()
            .filter_map(|i| idx.binary_search(&i).err().map(|before| i - before))
            .collect();
        for &i in idx.iter().rev() {
            self.tabs.remove(i);
        }
        self.active = if active_closed {
            // Activate the tab that slid into the first closed position (or the last tab).
            idx[0]
                .saturating_sub(removed_before_active.min(idx[0]))
                .min(self.tabs.len().saturating_sub(1))
        } else {
            self.active - removed_before_active
        };
        if active_closed {
            self.record_tab_recent(self.active);
            self.focus_shown_terminal();
        }
    }

    /// Tab width (drawn) and the default indent for files without one of their own.
    fn set_tab_size(&mut self, n: usize) {
        let n = n.clamp(1, 16);
        if self.settings.tab_size == n {
            return;
        }
        self.settings.tab_size = n;
        self.fonts.install(&self.settings, &self.ctx);
        self.save_settings(&self.ctx.clone());
        self.message = format!("Tab size: {n}");
    }

    fn show_search(&mut self) {
        self.side = Side::Search;
        self.side_open = true;
        self.search.focus = true;
    }

    fn start_quick_open(&mut self) {
        let Some(root) = self.root.clone() else {
            self.message = "Open a folder to use Go to file".into();
            return;
        };
        let vcs = self.project_vcs();
        let ignored = self.ignored.clone();
        let mut recent = self.sessions.recent_files.clone();
        let (recent_tx, recent_rx) = channel();
        let ctx = self.ctx.clone();
        let files_rx = background(&self.ctx, move || {
            crate::session::validate_recent_files(&root, &mut recent);
            let paths = recent.iter().map(|path| path.to_string_lossy().into_owned()).collect();
            if recent_tx.send(QuickOpenFiles::new(paths)).is_err() {
                return QuickOpenFiles::default();
            }
            ctx.request_repaint();
            let recent: HashSet<&Path> = recent.iter().map(Path::new).collect();
            let paths = all_project_files(&root, vcs, &ignored)
                .into_iter()
                .filter(|path| !recent.contains(Path::new(path)))
                .collect();
            QuickOpenFiles::new(paths)
        });
        self.picker = None;
        self.quick_open = Some(QuickOpen {
            query: String::new(),
            files: QuickOpenFiles::default(),
            recent_count: 0,
            recent_rx: Some(recent_rx),
            files_rx: Some(files_rx),
            selected: 0,
            matches: Vec::new(),
            matched_query: None,
        });
    }

    // ------------------------------------------------------------------ UI

    // ------------------------------------------------- code intelligence

    fn go_to_definition(&mut self, char_idx: usize, ctx: &egui::Context) {
        let Some(Tab::File(doc)) = self.tabs.get(self.active) else { return };
        let (path, text, from) = (doc.path.clone(), doc.text.clone(), doc.cursor);
        let revision = (doc.id, doc.version);
        self.request_definition(path, text, revision, char_idx, Some(from), false, ctx);
    }

    /// Ctrl/Cmd+click in read-only text: `text` is a version of `path` (a side of a
    /// comparison, a patch). The file's language server answers when `text` is what an open
    /// tab of the file holds; otherwise a text search over the project (the file included,
    /// as it is now) does, so the server never sees another version of the file.
    fn go_to_definition_in(&mut self, path: &Path, text: &str, char_idx: usize, ctx: &egui::Context) {
        let open = self.tabs.iter().find_map(|tab| match tab {
            Tab::File(doc) if doc.path == path && doc.text == text => Some((doc.id, doc.version)),
            _ => None,
        });
        let (revision, snapshot) = match open {
            Some(revision) => (revision, false),
            None => ((u64::MAX, 0), true),
        };
        self.request_definition(path.to_path_buf(), text.to_owned(), revision, char_idx, None, snapshot, ctx);
    }

    /// Looks up the definition at `char_idx` of `text` (the contents of `path`, or another
    /// version of it with `snapshot`) in the background; `from` (a char index in `path`) is
    /// where Go back returns to.
    #[allow(clippy::too_many_arguments)]
    fn request_definition(
        &mut self,
        path: PathBuf,
        text: String,
        revision: lsp::Revision,
        char_idx: usize,
        from: Option<usize>,
        snapshot: bool,
        ctx: &egui::Context,
    ) {
        let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        let Some((_, word)) = goto::word_at(&text, char_idx) else { return };
        // Ignored folders get no language server and are never a source of definitions.
        let client = (!snapshot && !self.path_is_ignored(&path))
            .then(|| self.launch_server(&ext, true))
            .flatten();
        self.lsp.install_check = client.as_ref().map(|client| (ext, client.clone()));
        // Without a project, the text-search fallback only looks at the current file.
        let project = self.root.clone();
        let ignored = self.ignored.clone();
        let ignored_for_goto = ignored.clone();
        let vcs = self.project_vcs();
        let root = project.clone().unwrap_or_else(|| self.work_dir());
        let req = goto::Request {
            root,
            files: Box::new(move || project.map(|r| project_files(&r, vcs, &ignored)).unwrap_or_default()),
            path: path.clone(),
            text,
            ignored: if self.root.is_some() { ignored_for_goto } else { Vec::new() },
            char_idx,
            client,
            revision,
            snapshot,
        };
        let (tx, rx) = channel();
        ctx.request_repaint();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(goto::run(req));
            ctx.request_repaint();
        });
        self.goto_rx = Some(rx);
        self.goto_pushed = from.is_some();
        if let Some(from) = from {
            self.push_nav((path, from));
        }
        self.message = format!("Finding definition of `{word}`…");
    }

    fn poll_goto(&mut self) {
        if let Some(job) = &self.install
            && let Ok(res) = job.rx.try_recv()
        {
            let command = job.command;
            self.install = None;
            match res {
                Ok(path) => {
                    self.message = format!("Installed {command} at {}", path.display());
                    self.lsp.retry_missing();
                }
                Err(e) => self.message = format!("Could not install {command}: {e}"),
            }
        }
        let Some(rx) = &self.goto_rx else { return };
        let Ok(outcome) = rx.try_recv() else { return };
        self.goto_rx = None;
        match outcome {
            goto::Outcome::Found { target, via } => {
                let rel = self.display_path(&target.path);
                self.message = format!("{rel}:{} (via {via})", target.line + 1);
                self.open_soft(&target.path, file_open::Target::Position(target.line, target.cols.into()));
            }
            goto::Outcome::NotFound(msg) => {
                if self.goto_pushed {
                    self.nav_back.pop();
                }
                self.message = msg;
            }
        }
    }

    /// Record where a jump starts, for Go back; a new jump ends the forward history.
    pub(super) fn push_nav(&mut self, from: (PathBuf, usize)) {
        self.nav_back.push(from);
        self.nav_forward.clear();
    }

    fn here(&self) -> Option<(PathBuf, usize)> {
        match self.tabs.get(self.active) {
            Some(Tab::File(d)) => Some((d.path.clone(), d.cursor)),
            _ => None,
        }
    }

    fn go_back(&mut self) {
        let Some(to) = self.nav_back.pop() else { return };
        if let Some(here) = self.here() {
            self.nav_forward.push(here);
        }
        self.go_to(to);
    }

    fn go_forward(&mut self) {
        let Some(to) = self.nav_forward.pop() else { return };
        if let Some(here) = self.here() {
            self.nav_back.push(here);
        }
        self.go_to(to);
    }

    fn go_to(&mut self, (path, idx): (PathBuf, usize)) {
        self.open_with_target(&path, file_open::Target::Caret(idx));
    }

    fn offer_install(&mut self, ext: &str) {
        if self.install.is_some() || self.install_prompt.is_some() {
            return;
        }
        let candidate = lsp::servers_for(ext)
            .into_iter()
            .find(|s| installer::installable(s.command).is_some() && !self.install_declined.contains(s.command));
        if let Some(spec) = candidate {
            self.install_prompt = Some(spec.command);
        }
    }

    fn start_install(&mut self, command: &'static str, ctx: &egui::Context) {
        let Some(inst) = installer::installable(command) else { return };
        let progress = Arc::new(installer::Progress::default());
        let (tx, rx) = channel();
        let p = progress.clone();
        ctx.request_repaint();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(installer::install(&inst, &p));
            ctx.request_repaint();
        });
        self.install = Some(InstallJob { command, progress, rx });
    }

    // -------------------------------------------------------------- search

    fn path_is_ignored(&self, path: &Path) -> bool {
        !self.ignored.is_empty()
            && self
                .root
                .as_deref()
                .and_then(|root| workspace::relative_path(root, path))
                .is_some_and(|rel| workspace::is_ignored(&rel, &self.ignored))
    }

    fn ignore_folder(&mut self, rel: String, ctx: &egui::Context) {
        if workspace::valid_folder(&rel) && !workspace::is_ignored(&rel, &self.ignored) {
            if let Some(i) = self.ignored_off.iter().position(|r| *r == rel) {
                self.ignored_off.remove(i);
                self.save_ignored_off();
            }
            self.ignored.push(rel);
            self.ignored_changed(ctx);
        }
    }

    fn save_ignored_off(&self) {
        if let Some(root) = &self.root {
            workspace::save_ignored_off(root, &self.ignored_off);
        }
    }

    fn ignored_changed(&mut self, ctx: &egui::Context) {
        if let Some(root) = &self.root {
            workspace::save_ignored(root, &self.ignored);
        }
        self.reconfigure_ignored_servers();
        self.code_navigation_ignored_changed();
        if self.goto_rx.take().is_some() && self.goto_pushed {
            self.nav_back.pop();
        }
        self.start_search(ctx);
    }

    /// Byte ranges of the current search-in-files query in the document of tab `i`,
    /// when that file is among the results (so filters and ignored folders apply).
    /// Recomputed from the live text, cached per document version and search.
    fn search_marks(&mut self, i: usize) -> Option<SearchMarks> {
        let st = &self.search;
        let (Some(Tab::File(doc)), Some(root)) = (self.tabs.get(i), &self.root) else {
            return None;
        };
        if st.searched.query.is_empty() || st.results.is_empty() {
            return None;
        }
        let key = (doc.id, doc.version, st.generation);
        if let Some((k, marks)) = &self.search_marks
            && *k == key
        {
            return Some(marks.clone());
        }
        let rel = workspace::relative_path(root, &doc.path);
        let found = rel.is_some_and(|rel| st.results.iter().any(|f| f.rel == rel));
        let marks: Vec<std::ops::Range<usize>> = match found.then(|| search::build_regex(&st.searched)) {
            Some(Ok(re)) => {
                let skip = search::skipped(&st.searched, &doc.lang, &doc.text);
                re.find_iter(&doc.text)
                    .filter(|m| !m.is_empty() && !crate::comments::contains(&skip, m.start()))
                    .take(10_000)
                    .map(|m| m.range())
                    .collect()
            }
            _ => Vec::new(),
        };
        // A later batch may still add this file to the same search generation.
        if !found && st.rx.is_some() {
            return None;
        }
        let marks = Arc::new(marks);
        self.search_marks = Some((key, marks.clone()));
        Some(marks)
    }

    fn start_search(&mut self, ctx: &egui::Context) {
        let project_vcs = self.project_vcs();
        let st = &mut self.search;
        st.cancel.store(true, Ordering::Relaxed);
        st.results.clear();
        st.rows.clear();
        st.rows_dirty = false;
        st.collapsed.clear();
        st.total = 0;
        st.error = None;
        st.summary.clear();
        st.searched = st.opts.clone();
        st.generation += 1;
        if st.opts.query.is_empty() {
            st.rx = None;
            return;
        }
        let Some(root) = self.root.clone() else {
            st.rx = None;
            st.error = Some("Open a folder to search in files".into());
            return;
        };
        st.cancel = Arc::new(AtomicBool::new(false));
        let vcs = project_vcs;
        let ignored = self.ignored.clone();
        let list_root = root.clone();
        // Open files are searched first, from their (possibly unsaved) text; active tab first.
        let order = std::iter::once(self.active).chain((0..self.tabs.len()).filter(|&i| i != self.active));
        let open = order
            .filter_map(|i| match self.tabs.get(i) {
                Some(Tab::File(d)) => {
                    let rel = d.path.strip_prefix(&root).ok()?.to_string_lossy().replace('\\', "/");
                    (!workspace::is_ignored(&rel, &self.ignored) && !crate::clangd::is_index_path(Path::new(&rel)))
                        .then(|| (rel, d.text.clone()))
                }
                _ => None,
            })
            .collect();
        st.rx = Some(search::spawn(
            root,
            move || project_files_for_search(&list_root, vcs, &ignored),
            open,
            st.opts.clone(),
            st.cancel.clone(),
            ctx.clone(),
        ));
        ctx.request_repaint();
    }

    fn poll_search(&mut self, _ctx: &egui::Context) {
        let st = &mut self.search;
        while let Some(Ok(msg)) = st.rx.as_ref().map(|rx| rx.try_recv()) {
            match msg {
                search::Msg::File(f) => {
                    st.append_result(f);
                }
                search::Msg::Done {
                    files,
                    truncated,
                    skipped,
                    walk_limited,
                } => {
                    let mut warnings = Vec::new();
                    if truncated {
                        warnings.push("result limit reached".to_string());
                    }
                    let limited = st.results.iter().filter(|f| f.truncated).count();
                    if limited > 0 {
                        warnings.push(format!("matches omitted in {limited} file(s)"));
                    }
                    if skipped > 0 {
                        warnings.push(format!("{skipped} skipped (too large, unreadable or binary)"));
                    }
                    if walk_limited {
                        warnings.push("file listing stopped at 50,000 files".to_string());
                    }
                    let more = if warnings.is_empty() {
                        String::new()
                    } else {
                        format!(" — incomplete: {}", warnings.join(", "))
                    };
                    st.summary = match st.total {
                        0 => format!("No results in {files} files{more}"),
                        n => format!("{n} results in {} of {files} files{more}", st.results.len()),
                    };
                    st.rx = None;
                    break;
                }
                search::Msg::Error(e) => {
                    st.error = Some(e);
                    st.rx = None;
                    break;
                }
            }
        }
    }

    fn open_at(&mut self, path: &Path, line: usize, cols: impl Into<symbols::Columns>) {
        self.open_with_target(path, file_open::Target::Position(line, cols.into()));
    }

    fn search_panel(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("SEARCH").small().strong());
        ui.separator();
        let st = &mut self.search;
        let query_id = ui.make_persistent_id("search-in-files-query");
        let r = tab_field::show(ui, query_id, &mut st.opts.query, |field| {
            field.hint_text("Search in files").desired_width(f32::INFINITY)
        })
        .response
        .response;
        if std::mem::take(&mut st.focus) {
            tab_field::focus_all(ui.ctx(), query_id, &st.opts.query);
        }
        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        if self.search_replace.shown {
            let replace_id = ui.make_persistent_id("search-in-files-replacement");
            tab_field::show(ui, replace_id, &mut self.search_replace.text, |field| {
                field.hint_text("Replace in files").desired_width(f32::INFINITY)
            });
        }
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            let caret = if self.search_replace.shown {
                ic::CARET_DOWN
            } else {
                ic::CARET_RIGHT
            };
            toggle(ui, &mut self.search_replace.shown, caret, "Toggle replace");
            toggle(ui, &mut st.opts.match_case, "Aa", "Match case");
            toggle(ui, &mut st.opts.whole_word, "ab", "Match whole word");
            toggle(ui, &mut st.opts.regex, ".*", "Use regular expression");
            toggle(ui, &mut st.opts.skip_comments, "//", SKIP_COMMENTS_TIP);
            let filtered = !st.opts.include.trim().is_empty() || !st.opts.exclude.trim().is_empty();
            let label = if filtered && !st.show_filters { "...*" } else { "..." };
            toggle(ui, &mut st.show_filters, label, "Files to include / exclude");
            if st.rx.is_some() {
                ui.add_space(6.0);
                ui.spinner();
            }
        });
        let mut filter_enter = false;
        if st.show_filters {
            for (text, hint) in [
                (&mut st.opts.include, "files to include, e.g. *.c, *.h, src/**"),
                (&mut st.opts.exclude, "files to exclude, e.g. *.min.js, vendor"),
            ] {
                let r = ui.add(egui::TextEdit::singleline(text).hint_text(hint).desired_width(f32::INFINITY));
                filter_enter |= r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            }
        }
        if filter_enter {
            self.start_search(ui.ctx());
        }
        // Searching runs only when submitted (Enter); until then say so.
        let st = &self.search;
        if !st.opts.query.is_empty() && st.opts != st.searched && st.rx.is_none() {
            ui.weak("Press Enter to search");
        }
        if enter {
            self.start_search(ui.ctx());
            self.search.focus = true;
        }
        if !self.ignored.is_empty() || !self.ignored_off.is_empty() {
            // (folder, active): active ones first, then the switched-off ones.
            let rows: Vec<(String, bool)> = self
                .ignored
                .iter()
                .map(|r| (r.clone(), true))
                .chain(self.ignored_off.iter().map(|r| (r.clone(), false)))
                .collect();
            let (mut remove, mut toggle) = (None, None);
            let title = if self.ignored_off.is_empty() {
                format!("Ignored ({})", self.ignored.len())
            } else {
                format!("Ignored ({} of {})", self.ignored.len(), rows.len())
            };
            egui::CollapsingHeader::new(title).id_salt("ignored-folders").show(ui, |ui| {
                for (rel, active) in &rows {
                    ui.horizontal(|ui| {
                        if icon_button(ui, ic::X).on_hover_text("Remove from ignored folders").clicked() {
                            remove = Some((rel.clone(), *active));
                        }
                        let mut on = *active;
                        let tip = if on {
                            "Ignored: not searched, not analyzed. Uncheck to include it again (kept in the list)"
                        } else {
                            "Not ignored right now. Check to ignore it again"
                        };
                        if ui.checkbox(&mut on, "").on_hover_text(tip).changed() {
                            toggle = Some((rel.clone(), on));
                        }
                        let text = if *active {
                            RichText::new(rel)
                        } else {
                            RichText::new(rel).weak().strikethrough()
                        };
                        ui.add(egui::Label::new(text).truncate()).on_hover_text(rel);
                    });
                }
            });
            if let Some((rel, active)) = remove {
                if active {
                    self.ignored.retain(|r| *r != rel);
                    self.ignored_changed(ui.ctx());
                } else {
                    self.ignored_off.retain(|r| *r != rel);
                    self.save_ignored_off();
                }
            }
            if let Some((rel, on)) = toggle {
                if on {
                    self.ignored_off.retain(|r| *r != rel);
                    self.ignored.push(rel);
                } else {
                    self.ignored.retain(|r| *r != rel);
                    self.ignored_off.push(rel);
                }
                self.save_ignored_off();
                self.ignored_changed(ui.ctx());
            }
        }
        let show_replace = self.search_replace.shown;
        let can_replace = self.can_replace_in_files();
        let replace_all = show_replace && ui.add_enabled(can_replace, egui::Button::new("Replace all")).clicked();
        self.search_replace.status(ui);
        let st = &mut self.search;
        if let Some(e) = &st.error {
            ui.colored_label(ui.visuals().error_fg_color, e);
        } else if !st.summary.is_empty() {
            ui.weak(&st.summary);
        } else if st.rx.is_some() {
            ui.weak(format!("{} results so far…", st.total));
        }
        if !st.results.is_empty() {
            ui.horizontal(|ui| {
                if ui.small_button("Collapse all").clicked() {
                    st.collapsed = (0..st.results.len()).collect();
                    st.rows_dirty = true;
                }
                if ui.small_button("Expand all").clicked() {
                    st.collapsed.clear();
                    st.rows_dirty = true;
                }
            });
        }
        ui.add_space(2.0);

        st.refresh_rows();
        let rows = &st.rows;
        let mut toggle_file = None;
        let mut replace_file = None;
        let mut open = None;
        let mut ignore = None;
        let font = egui::TextStyle::Body.resolve(ui.style());
        let mut mono = egui::TextStyle::Monospace.resolve(ui.style());
        mono.size *= 12.0 / 13.0;
        let row_h = ui
            .fonts_mut(|f| f.row_height(&font).max(f.row_height(&mono)))
            .max(ui.spacing().interact_size.y);
        let count_font = egui::FontId::proportional(font.size * (11.0 / 13.0));
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show_rows(ui, row_h, rows.len(), |ui, range| {
                for row in &rows[range] {
                    let (mut rect, row_response) = ui.allocate_exact_size(egui::vec2(ui.available_width(), row_h), egui::Sense::hover());
                    if show_replace && let SearchRow::File(fi) = *row {
                        let mut button_rect = rect;
                        button_rect.set_left(rect.right() - 58.0);
                        rect.set_right(button_rect.left() - 2.0);
                        let mut buttons = ui.new_child(egui::UiBuilder::new().id_salt(row_response.id).max_rect(button_rect));
                        if buttons
                            .add_enabled(can_replace, egui::Button::new("Replace").small())
                            .on_hover_text("Replace all eligible matches in this file, including matches omitted from the results")
                            .clicked()
                        {
                            replace_file = Some(st.results[fi].rel.clone());
                        }
                    }
                    let resp = ui.interact(rect, row_response.id.with("content"), egui::Sense::click());
                    let painter = ui.painter_at(rect);
                    let vis = ui.visuals();
                    if resp.hovered() {
                        painter.rect_filled(rect, 2.0, vis.widgets.hovered.weak_bg_fill);
                    }
                    let y = rect.center().y;
                    match *row {
                        SearchRow::File(fi) => {
                            let f = &st.results[fi];
                            let caret = if st.collapsed.contains(&fi) {
                                ic::CARET_RIGHT
                            } else {
                                ic::CARET_DOWN
                            };
                            let dir = Path::new(&f.rel).parent().map(|p| p.display().to_string()).unwrap_or_default();
                            let mut job = egui::text::LayoutJob::default();
                            let fmt = |c: Color32| egui::TextFormat {
                                font_id: font.clone(),
                                color: c,
                                ..Default::default()
                            };
                            job.append(&format!("{caret} {} ", ic::FILE), 0.0, fmt(vis.weak_text_color()));
                            job.append(&file_name(&f.rel), 0.0, fmt(vis.strong_text_color()));
                            job.append(&format!("  {dir}"), 0.0, fmt(vis.weak_text_color()));
                            let g = painter.layout_job(job);
                            painter.galley(egui::pos2(rect.left() + 2.0, y - g.size().y / 2.0), g, vis.text_color());
                            let count = format!("{}{}", f.hits.len(), if f.truncated { "+" } else { "" });
                            let cg = painter.layout_no_wrap(count, count_font.clone(), vis.text_color());
                            let pill = egui::Rect::from_center_size(
                                egui::pos2(rect.right() - 6.0 - cg.size().x / 2.0 - 4.0, y),
                                cg.size() + egui::vec2(10.0, 2.0),
                            );
                            painter.rect_filled(pill, 8.0, vis.widgets.inactive.bg_fill);
                            painter.galley(pill.center() - cg.size() / 2.0, cg, vis.text_color());
                            if resp.clicked() {
                                toggle_file = Some(fi);
                            }
                            if f.rel.contains('/') {
                                resp.context_menu(|ui| {
                                    let mut path = f.rel.as_str();
                                    while let Some((parent, _)) = path.rsplit_once('/') {
                                        if workspace::valid_folder(parent) && ui.button(format!("Ignore folder: {parent}")).clicked() {
                                            ignore = Some(parent.to_owned());
                                            ui.close();
                                        }
                                        path = parent;
                                    }
                                });
                            }
                            resp.on_hover_text(if f.truncated {
                                format!("{} — more matches omitted", f.rel)
                            } else {
                                f.rel.clone()
                            });
                        }
                        SearchRow::Hit(fi, hi) => {
                            let h = &st.results[fi].hits[hi];
                            let mut job = egui::text::LayoutJob::default();
                            let fmt = |c: Color32, bg: Color32| egui::TextFormat {
                                font_id: mono.clone(),
                                color: c,
                                background: bg,
                                ..Default::default()
                            };
                            let (text, weak) = (vis.text_color(), vis.weak_text_color());
                            let hl_bg = Color32::from_rgba_unmultiplied(0xe2, 0xb3, 0x40, if vis.dark_mode { 90 } else { 140 });
                            job.append(&format!("{:>5}  ", h.line + 1), 0.0, fmt(weak, Color32::TRANSPARENT));
                            job.append(&h.snippet[..h.highlight.start], 0.0, fmt(text, Color32::TRANSPARENT));
                            job.append(&h.snippet[h.highlight.clone()], 0.0, fmt(vis.strong_text_color(), hl_bg));
                            job.append(&h.snippet[h.highlight.end..], 0.0, fmt(text, Color32::TRANSPARENT));
                            let g = painter.layout_job(job);
                            painter.galley(egui::pos2(rect.left() + 14.0, y - g.size().y / 2.0), g, text);
                            if resp.clicked() {
                                open = Some((fi, hi));
                            }
                        }
                    }
                }
            });
        if let Some(fi) = toggle_file {
            if !self.search.collapsed.remove(&fi) {
                self.search.collapsed.insert(fi);
            }
            self.search.rows_dirty = true;
        }
        if let (Some((fi, hi)), Some(root)) = (open, &self.root) {
            let f = &self.search.results[fi];
            let (path, line, cols) = (root.join(&f.rel), f.hits[hi].line, f.hits[hi].cols.clone());
            self.open_at(&path, line, cols);
        }
        if let Some(rel) = ignore {
            self.ignore_folder(rel, ui.ctx());
        }
        if replace_all {
            self.start_project_replace(None);
        } else if let Some(rel) = replace_file {
            self.start_project_replace(Some(rel));
        }
    }

    fn activity_bar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(6.0);
        ui.vertical_centered(|ui| {
            ui.spacing_mut().item_spacing.y = 6.0;
            let n = self.status.staged.len() + self.status.unstaged.len();
            let title = if self.vcs == Some(Vcs::Svn) {
                "Subversion"
            } else {
                "Source control"
            };
            let changes_tip = if n > 0 { format!("{title} ({n} changes)") } else { title.into() };
            for (side, icon, tip) in [
                (Side::Explorer, ic::FILES, "Explorer".to_string()),
                (Side::Search, ic::MAGNIFYING_GLASS, "Search in files (Ctrl/Cmd+Shift+F)".to_string()),
                (Side::Changes, ic::GIT_BRANCH, changes_tip),
                (Side::Problems, ic::WARNING, "Problems".to_string()),
                (Side::Notes, ic::PENCIL_SIMPLE, "Notes".to_string()),
            ] {
                let on = self.side_open && self.side == side;
                if side == Side::Search && !on {
                    self.search.focus = true;
                }
                let r = activity_button(ui, icon, on).on_hover_text(tip);
                let count = match side {
                    Side::Changes => n,
                    Side::Problems => self.problems.badge_count(),
                    _ => 0,
                };
                if count > 0 {
                    badge(ui, r.rect, count, self.colors_window(ui));
                }
                if r.clicked() {
                    // Clicking the active view collapses the sidebar.
                    self.side_open = !on;
                    self.side = side;
                }
            }
            let quick_open = commands::entry(Command::QuickOpen);
            if activity_button(ui, ic::FILE_SEARCH, false)
                .on_hover_text(format!("{} ({})", quick_open.title, quick_open.shortcut_text(ui.ctx())))
                .clicked()
            {
                self.run_command(Command::QuickOpen);
            }
            let terminal = commands::entry(Command::ToggleTerminal);
            if activity_button(ui, ic::TERMINAL_WINDOW, self.terminals.open)
                .on_hover_text(format!("Terminal ({})", terminal.shortcut_text(ui.ctx())))
                .clicked()
            {
                self.toggle_terminal_panel();
            }
            ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
                ui.add_space(4.0);
                let dark = ui.visuals().dark_mode;
                if activity_button(ui, if dark { ic::SUN } else { ic::MOON }, false)
                    .on_hover_text("Toggle theme")
                    .clicked()
                {
                    self.run_command(Command::ToggleTheme);
                }
                let folder = activity_button(ui, ic::FOLDER_OPEN, false).on_hover_text("Open folder (right-click for a new window)");
                if folder.clicked() {
                    self.run_command(Command::OpenFolder);
                }
                folder.context_menu(|ui| {
                    for command in [
                        Command::OpenFile,
                        Command::OpenFolder,
                        Command::OpenFolderInNewWindow,
                        Command::NewWindow,
                    ] {
                        let entry = commands::entry(command);
                        if ui
                            .add(egui::Button::new(entry.title).shortcut_text(entry.shortcut_text(ui.ctx())))
                            .clicked()
                        {
                            self.run_command(command);
                        }
                    }
                });
                let new_window = commands::entry(Command::NewWindow);
                if activity_button(ui, ic::APP_WINDOW, false)
                    .on_hover_text(format!("New window ({})", new_window.shortcut_text(ui.ctx())))
                    .clicked()
                {
                    self.run_command(Command::NewWindow);
                }
                self.settings_button(ui);
            });
        });
    }

    fn settings_button(&mut self, ui: &mut egui::Ui) {
        let on = matches!(self.tabs.get(self.active), Some(Tab::Settings));
        let open = commands::entry(Command::OpenSettings);
        if activity_button(ui, ic::GEAR, on)
            .on_hover_text(format!("{} ({})", open.title, open.shortcut_text(ui.ctx())))
            .clicked()
        {
            self.run_command(Command::OpenSettings);
        }
    }

    fn save_settings(&mut self, ctx: &egui::Context) {
        if let Err(err) = self.settings_writer.save(self.settings.clone(), ctx) {
            self.message = format!("Could not save settings: {err}");
        }
    }

    fn explorer(&mut self, ui: &mut egui::Ui) {
        self.show_outline(ui);
        let Some(root) = self.root.clone() else {
            egui::ScrollArea::vertical().show(ui, |ui| self.welcome(ui));
            return;
        };
        // Switching to another file reveals it in the tree: open its folders, scroll to it.
        if let Some(Tab::File(doc)) = self.tabs.get(self.active)
            && self.explorer_revealed.as_ref() != Some(&doc.path)
        {
            let path = doc.path.clone();
            if path.starts_with(&root) {
                for dir in path.ancestors().skip(1).take_while(|dir| *dir != root) {
                    self.expanded.insert(dir.to_path_buf());
                }
                self.explorer_scroll_to = Some(path.clone());
            }
            self.explorer_revealed = Some(path);
        }
        ui.horizontal(|ui| {
            ui.label(RichText::new(dir_name(&root).to_uppercase()).small().strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if icon_button(ui, ic::X)
                    .on_hover_text("Close folder (back to the start page)")
                    .clicked()
                {
                    self.close_folder(false);
                }
                if icon_button(ui, ic::ARROWS_CLOCKWISE).on_hover_text("Refresh").clicked() {
                    self.invalidate_tree(|_| true);
                    self.refresh_vcs();
                }
                if icon_button(ui, ic::FOLDER_PLUS).on_hover_text("New folder").clicked() {
                    self.run_command(Command::NewFolder);
                }
                let new_note = commands::entry(Command::NewNote);
                if icon_button(ui, ic::PENCIL_SIMPLE)
                    .on_hover_text(format!("{} ({})", new_note.title, new_note.shortcut_text(ui.ctx())))
                    .clicked()
                {
                    self.run_command(Command::NewNote);
                }
                let new_file = commands::entry(Command::NewFile);
                if icon_button(ui, ic::FILE_PLUS)
                    .on_hover_text(format!("{} ({})", new_file.title, new_file.shortcut_text(ui.ctx())))
                    .clicked()
                {
                    self.run_command(Command::NewFile);
                }
            });
        });
        ui.separator();
        if self
            .explorer_decorations
            .as_ref()
            .is_none_or(|(generation, _)| *generation != self.status_gen)
        {
            let decorations = self
                .repo
                .as_ref()
                .map(|r| {
                    self.status
                        .unstaged
                        .iter()
                        .chain(&self.status.staged)
                        .map(|c| (r.join(&c.path), c.code))
                        .collect()
                })
                .unwrap_or_default();
            self.explorer_decorations = Some((self.status_gen, decorations));
        }
        let mut open = None;
        self.explorer_list(ui, &root, &mut open);
        self.read_tree_entries();
        if let Some((p, keep)) = open {
            if keep {
                self.open_file(&p);
            } else {
                self.open_soft(&p, file_open::Target::None);
            }
        }
    }

    fn explorer_list(&mut self, ui: &mut egui::Ui, root: &Path, open: &mut Option<(PathBuf, bool)>) {
        let revision = self.expanded.revision;
        let cache = self
            .explorer_rows
            .take()
            .filter(|c| c.root == root && c.revision == revision)
            .unwrap_or_else(|| {
                let mut rows = Vec::new();
                flatten_explorer_rows(
                    root,
                    &self.tree,
                    &self.expanded,
                    &mut rows,
                    &mut self.tree_requested,
                    &self.tree_loading,
                );
                ExplorerRows {
                    root: root.to_owned(),
                    revision,
                    rows,
                }
            });
        let rows = &cache.rows;
        let row_height = ui.spacing().interact_size.y;
        let mut scroll = egui::ScrollArea::both().auto_shrink([false, false]);
        if let Some(index) = self
            .explorer_scroll_to
            .as_ref()
            .and_then(|path| rows.iter().position(|(row, _, _)| row == path))
        {
            scroll = scroll
                .vertical_scroll_offset((index as f32 * (row_height + ui.spacing().item_spacing.y) - ui.available_height() / 2.0).max(0.0));
        }
        scroll.show_rows(ui, row_height, rows.len(), |ui, range| {
            for (path, is_dir, depth) in &rows[range] {
                self.tree_row(ui, path, *is_dir, *depth, open);
            }
        });
        self.explorer_rows = Some(cache);
    }

    /// The editor area when no folder is open: open a folder or pick a recent one.
    fn start_page(&mut self, ui: &mut egui::Ui) {
        let width = ui.available_width().min(520.0);
        let mut open = None;
        let mut open_new = None;
        let mut forget = None;
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() / 6.0).min(120.0));
            ui.heading("edittr");
            ui.weak("A fast, lightweight code editor");
            ui.add_space(16.0);
            if ui
                .add(egui::Button::new(format!("{} Open Folder…", ic::FOLDER_OPEN)).min_size(egui::vec2(220.0, 30.0)))
                .clicked()
            {
                self.request_open_folder(false);
            }
            if ui
                .add(egui::Button::new(format!("{} Open File…", ic::FILE)).min_size(egui::vec2(220.0, 30.0)))
                .clicked()
            {
                self.run_command(Command::OpenFile);
            }
            if ui
                .add(egui::Button::new(format!("{} New File", ic::FILE_PLUS)).min_size(egui::vec2(220.0, 30.0)))
                .clicked()
            {
                self.run_command(Command::NewFile);
            }
            if ui
                .add(egui::Button::new(format!("{} New Note", ic::PENCIL_SIMPLE)).min_size(egui::vec2(220.0, 30.0)))
                .on_hover_text("A Markdown note in your notes folder, with its preview")
                .clicked()
            {
                self.run_command(Command::NewNote);
            }
            if ui
                .add(egui::Button::new(format!("{} New Window", ic::APP_WINDOW)).min_size(egui::vec2(220.0, 30.0)))
                .clicked()
            {
                self.run_command(Command::NewWindow);
            }
            ui.add_space(24.0);
            if self.recent.is_empty() {
                ui.weak("Folders you open will be listed here.");
                return;
            }
            ui.allocate_ui(egui::vec2(width, ui.available_height()), |ui| {
                ui.set_width(width);
                ui.label(RichText::new("RECENT FOLDERS").small().strong());
                ui.add_space(4.0);
                egui::ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| {
                    for (i, dir) in self.recent.iter().enumerate() {
                        ui.horizontal(|ui| {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if icon_button(ui, ic::X).on_hover_text("Remove from list").clicked() {
                                    forget = Some(i);
                                }
                                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                    let parent = dir.parent().map(short_path).unwrap_or_default();
                                    let label = egui::Button::selectable(false, format!("{} {}", ic::FOLDER, dir_name(dir)))
                                        .shortcut_text(RichText::new(parent).small().weak())
                                        .truncate();
                                    let row = ui
                                        .add_sized([ui.available_width(), 26.0], label)
                                        .on_hover_text(dir.display().to_string());
                                    if row.clicked() {
                                        open = Some(dir.clone());
                                    }
                                    row.context_menu(|ui| {
                                        if ui.button("Open").clicked() {
                                            open = Some(dir.clone());
                                        }
                                        if ui.button("Open in New Window").clicked() {
                                            open_new = Some(dir.clone());
                                        }
                                    });
                                });
                            });
                        });
                    }
                });
            });
        });
        if let Some(dir) = open_new {
            self.new_window(Some(&dir));
        }
        self.open_recent(open, forget);
    }

    fn open_recent(&mut self, open: Option<PathBuf>, forget: Option<usize>) {
        if let Some(i) = forget {
            self.recent.remove(i);
            save_recent(&self.recent);
        }
        if let Some(dir) = open {
            if dir.is_dir() {
                self.set_root(dir);
            } else {
                self.message = format!("{} no longer exists", dir.display());
                self.recent.retain(|r| r != &dir);
                save_recent(&self.recent);
            }
        }
    }

    /// Explorer content when no folder is open.
    fn welcome(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("NO FOLDER OPENED").small().strong());
        ui.separator();
        ui.add_space(6.0);
        ui.weak("Open a folder to browse its files, search it and use source control.");
        ui.add_space(8.0);
        if ui
            .add(egui::Button::new(format!("{} Open Folder…", ic::FOLDER_OPEN)).min_size(egui::vec2(ui.available_width(), 28.0)))
            .clicked()
        {
            self.request_open_folder(false);
        }
        if self.recent.is_empty() {
            return;
        }
        ui.add_space(14.0);
        ui.label(RichText::new("RECENT").small().strong());
        let mut open = None;
        let mut forget = None;
        for (i, dir) in self.recent.iter().enumerate() {
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icon_button(ui, ic::X).on_hover_text("Remove from list").clicked() {
                        forget = Some(i);
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        let r = ui
                            .add(egui::Button::selectable(false, format!("{} {}", ic::FOLDER, dir_name(dir))).truncate())
                            .on_hover_text(dir.display().to_string());
                        if r.clicked() {
                            open = Some(dir.clone());
                        }
                    });
                });
            });
        }
        self.open_recent(open, forget);
    }

    fn tree_row(&mut self, ui: &mut egui::Ui, path: &Path, is_dir: bool, depth: usize, open: &mut Option<(PathBuf, bool)>) {
        let active = self.active_path() == Some(path);
        let name = path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
        let selected = self.explorer_selection.as_ref().is_some_and(|s| s.path == path);
        let id = ui.make_persistent_id(("explorer_row", path));
        let mut rect = ui.available_rect_before_wrap();
        rect.max.y = rect.min.y + ui.spacing().interact_size.y;
        let row_scope = egui::UiBuilder::new()
            .scope_id(id)
            .max_rect(rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center));
        ui.scope_builder(row_scope, |ui| {
            ui.add_space(depth as f32 * 12.0);
            if is_dir {
                let expanded = self.expanded.contains(path);
                let (caret, folder) = if expanded {
                    (ic::CARET_DOWN, ic::FOLDER_OPEN)
                } else {
                    (ic::CARET_RIGHT, ic::FOLDER)
                };
                let row = ui.selectable_label(
                    selected || self.explorer_marked.as_deref() == Some(path),
                    format!("{caret} {folder} {name}"),
                );
                // A click opens, a press that moves drags (into the terminal).
                let row = row.interact(egui::Sense::click_and_drag());
                self.explorer_row(&row, path, is_dir);
                if row.clicked() {
                    if expanded {
                        self.expanded.remove(path);
                    } else {
                        self.expanded.insert(path.to_owned());
                    }
                }
                row.context_menu(|ui| {
                    if ui.button(format!("{} New File…", ic::FILE_PLUS)).clicked() {
                        self.request_new_entry(Some(path.to_owned()), false);
                        ui.close();
                    }
                    if ui.button(format!("{} New Folder…", ic::FOLDER_PLUS)).clicked() {
                        self.request_new_entry(Some(path.to_owned()), true);
                        ui.close();
                    }
                    ui.separator();
                    if ui.button(crate::reveal::LABEL).clicked() {
                        self.reveal_in_file_manager(path);
                        ui.close();
                    }
                    self.file_history_menu(ui, path, false);
                    if let Some(rel) = self.root.as_deref().and_then(|root| workspace::relative_path(root, path)) {
                        let enabled = workspace::valid_folder(&rel) && !workspace::is_ignored(&rel, &self.ignored);
                        if ui.add_enabled(enabled, egui::Button::new("Ignore folder in search")).clicked() {
                            self.ignore_folder(rel, ui.ctx());
                            ui.close();
                        }
                    }
                    self.explorer_delete_menu(ui, path, is_dir);
                });
            } else {
                let mut text = RichText::new(format!("     {} {name}", ic::FILE));
                if let Some(&code) = self.explorer_decorations.as_ref().and_then(|(_, deco)| deco.get(path)) {
                    text = text.color(status_color(code));
                }

                if active && self.explorer_selection.is_some() && !selected {
                    text = text.strong();
                }
                let row = ui.selectable_label(selected || (active && self.explorer_selection.is_none()), text);
                let row = row.interact(egui::Sense::click_and_drag());
                self.explorer_row(&row, path, is_dir);
                if row.clicked() {
                    *open = Some((path.to_owned(), row.double_clicked()));
                }
                row.context_menu(|ui| {
                    if ui.button(crate::reveal::LABEL).clicked() {
                        self.reveal_in_file_manager(path);
                        ui.close();
                    }
                    self.file_history_menu(ui, path, true);
                    self.explorer_delete_menu(ui, path, is_dir);
                });
            }
        });
    }

    fn invalidate_tree(&mut self, invalid: impl Fn(&Path) -> bool) {
        self.tree_requested.extend(self.tree.keys().filter(|dir| invalid(dir)).cloned());
        self.tree_loading.retain(|dir| {
            if invalid(dir) {
                self.tree_requested.insert(dir.clone());
                false
            } else {
                true
            }
        });
    }

    fn read_tree_entries(&mut self) {
        if self.tree_rx.is_some() || self.tree_requested.is_empty() {
            return;
        }
        let dirs = std::mem::take(&mut self.tree_requested);
        self.tree_loading.clone_from(&dirs);
        self.tree_rx = Some(background(&self.ctx, move || {
            dirs.into_iter()
                .map(|dir| {
                    let entries = read_dir_sorted(&dir);
                    (dir, entries)
                })
                .collect()
        }));
    }

    fn changes(&mut self, ui: &mut egui::Ui) {
        let heading = match self.vcs {
            Some(Vcs::Svn) => "SOURCE CONTROL · SUBVERSION",
            _ => "SOURCE CONTROL",
        };
        ui.label(RichText::new(heading).small().strong());
        ui.separator();
        let Some(root) = self.root.clone() else {
            ui.weak("Open a folder to see its changes.");
            ui.add_space(6.0);
            if ui.button(format!("{} Open Folder…", ic::FOLDER_OPEN)).clicked() {
                self.request_open_folder(false);
            }
            return;
        };
        if self.repo_rx.is_some() || (self.status_rx.is_some() && self.repo.is_none()) {
            ui.weak("Detecting source control…");
            return;
        }
        let Some((repo, vcs)) = self.repository() else {
            ui.label("No Git or Subversion repository found.");
            if ui.button("Initialize Git repository").clicked() {
                self.repo_rx = Some(background(&self.ctx, move || {
                    vcs::init_git(&root)?;
                    Ok(vcs::detect(&root))
                }));
            }
            return;
        };
        self.repositories_panel(ui);
        let busy = self.bg_task.is_some();
        let has_index = vcs.has_index();

        ui.horizontal(|ui| {
            if has_index {
                let current = self.status.branch.clone();
                ui.add_enabled_ui(!busy, |ui| {
                    egui::ComboBox::from_id_salt("branch")
                        .selected_text(format!("{} {current}", ic::GIT_BRANCH))
                        .width(140.0)
                        .truncate()
                        .show_ui(ui, |ui| {
                            for b in self.branches.clone() {
                                if ui.selectable_label(b == current, &b).clicked() && b != current {
                                    self.spawn_vcs(VcsOperation::History("Switch branch"), move |vcs, repo| vcs.switch(repo, &b));
                                }
                            }
                        });
                });
                ui.weak(&self.status.ahead_behind);
            } else {
                // Long Subversion branch paths are shortened: the panel stays resizable.
                let branch = format!("{} {}", ic::GIT_BRANCH, self.status.branch);
                ui.add(egui::Label::new(&branch).truncate()).on_hover_text(&self.status.branch);
            }
        });
        ui.horizontal(|ui| {
            if has_index {
                ui.add_enabled_ui(!busy, |ui| {
                    for (icon, tip, label, args) in [
                        (ic::CLOUD_ARROW_DOWN, "Fetch all", "Fetch", &["fetch", "--all", "--prune"][..]),
                        (ic::ARROW_DOWN, "Pull (fast-forward only)", "Pull", &["pull", "--ff-only"][..]),
                        (ic::ARROW_UP, "Push", "Push", &["push"][..]),
                    ] {
                        if icon_button(ui, icon).on_hover_text(tip).clicked() {
                            self.spawn_vcs(VcsOperation::History(label), move |vcs, repo| vcs.remote(repo, args));
                        }
                    }
                });
            }
            if busy {
                ui.spinner();
            }
            if icon_button(ui, ic::ARROWS_CLOCKWISE)
                .on_hover_text(format!("Refresh {}", vcs.name()))
                .clicked()
            {
                self.refresh_vcs();
                self.refresh_history();
            }
            let (icon, tip) = if self.settings.changes_tree {
                (ic::LIST, "View as list")
            } else {
                (ic::TREE_VIEW, "View as tree (grouped by folder)")
            };
            if icon_button(ui, icon).on_hover_text(tip).clicked() {
                self.run_command(Command::ToggleSetting(Setting::ChangesTree));
            }
            if icon_button(ui, ic::TREE_STRUCTURE).on_hover_text(vcs.history_title()).clicked() {
                self.run_command(Command::History);
            }
            if has_index
                && icon_button(ui, ic::GEAR)
                    .on_hover_text("Remotes (see and edit origin, upstream, …)")
                    .clicked()
            {
                self.run_command(Command::ManageRemotes);
            }
        });
        ui.add_space(4.0);
        ui.add(
            egui::TextEdit::multiline(&mut self.commit_msg)
                .hint_text("Commit message (Ctrl/Cmd+Enter)")
                .desired_rows(3)
                .desired_width(f32::INFINITY),
        );
        if vcs == Vcs::Git
            && self
                .tabs
                .iter()
                .any(|tab| matches!(tab, Tab::File(doc) if doc.path.starts_with(&repo) && doc.dirty()))
        {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                "This repository has unsaved edits. Only staged content will be committed.",
            );
        }
        let commit_key =
            !self.stash_dialog_open() && !self.remotes_dialog_open() && ui.input_mut(|i| commands::entry(Command::Commit).consume(i));
        ui.horizontal(|ui| {
            let can = self.can_commit();
            let commit = ui.add_enabled(can, egui::Button::new(format!("{} Commit", ic::CHECK)));
            if has_index {
                ui.checkbox(&mut self.amend, "Amend");
            }
            if can && (commit.clicked() || commit_key) {
                self.run_command(Command::Commit);
            }
        });
        ui.separator();

        if vcs == Vcs::Git {
            self.stashes_panel(ui);
            ui.separator();
        }

        // Only the visible rows are laid out, and the row list is rebuilt only when the
        // status, the view or a folder changes: tens of thousands of changes stay smooth.
        let key = (self.status_gen, self.settings.changes_tree, self.changes_collapsed.len());
        if self.changes_rows.as_ref().is_none_or(|(k, _)| *k != key) {
            let rows = change_rows(&self.status, has_index, self.settings.changes_tree, &self.changes_collapsed);
            self.changes_rows = Some((key, rows));
        }
        let rows = &self.changes_rows.as_ref().unwrap().1;
        let row_height = ui
            .spacing()
            .interact_size
            .y
            .max(ui.text_style_height(&egui::TextStyle::Button) + 4.0);
        let mut actions = Vec::new();
        let (mut stage_all, mut unstage_all) = (false, false);
        let status = &self.status;
        // A solid scroll bar takes its own space instead of floating over the row icons.
        ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show_rows(ui, row_height, rows.len(), |ui, range| {
                for row in &rows[range] {
                    let width = ui.available_width();
                    ui.allocate_ui_with_layout(
                        egui::vec2(width, row_height),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.set_height(row_height);
                            match row {
                                ChangeRow::Header { staged } => {
                                    let items = if *staged { &status.staged } else { &status.unstaged };
                                    let title = if *staged { "Staged" } else { "Changes" };
                                    ui.strong(format!("{title} ({})", items.len()));
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        if *staged {
                                            if !busy
                                                && !items.is_empty()
                                                && icon_button(ui, ic::MINUS).on_hover_text("Unstage all").clicked()
                                            {
                                                unstage_all = true;
                                            }
                                        } else if has_index
                                            && !busy
                                            && !items.is_empty()
                                            && icon_button(ui, ic::PLUS).on_hover_text("Stage all").clicked()
                                        {
                                            stage_all = true;
                                        }
                                    });
                                }
                                ChangeRow::Gap => {}
                                row => {
                                    let show_stage = if row.staged() { !busy } else { has_index && !busy };
                                    if let Some(a) = draw_change_row(ui, row, status, show_stage, !busy) {
                                        actions.push(a);
                                    }
                                }
                            }
                        },
                    );
                }
            });
        if unstage_all {
            self.stage_change(None, false);
        }
        if stage_all {
            self.stage_change(None, true);
        }
        for action in actions {
            match action {
                ChangeAction::OpenDiff(c, staged) => self.open_diff(&c, staged),
                ChangeAction::OpenFile(path) => self.open_file(&repo.join(path)),
                ChangeAction::Stage(path) => self.stage_change(Some(path), true),
                ChangeAction::Unstage(path) => self.stage_change(Some(path), false),
                ChangeAction::Discard(c) if !busy => self.confirm = Some(Confirm::Discard(c)),
                ChangeAction::DiscardFolder(path) if !busy => {
                    let changes: Vec<FileChange> = self.status.unstaged.iter().filter(|c| in_folder(&c.path, &path)).cloned().collect();
                    if !changes.is_empty() {
                        self.confirm = Some(Confirm::DiscardFolder(path, changes));
                    }
                }
                ChangeAction::StageFolder(path, stage) if !busy => {
                    let list = if stage { &self.status.unstaged } else { &self.status.staged };
                    let count = list.iter().filter(|c| in_folder(&c.path, &path)).count();
                    self.confirm = Some(Confirm::StageFolder(path, count, stage));
                }
                ChangeAction::DiscardFolder(_) | ChangeAction::StageFolder(..) => {}
                ChangeAction::Discard(_) => {}
                ChangeAction::ToggleFolder(key) => {
                    if !self.changes_collapsed.remove(&key) {
                        self.changes_collapsed.insert(key);
                    }
                    self.changes_rows = None;
                }
            }
        }
    }

    fn tab_strip(&mut self, ui: &mut egui::Ui) {
        let mut close = None;
        let mut selected = None;
        let mut menu: Option<TabMenu> = None;
        let mut keep = false;
        #[cfg(feature = "tour")]
        let mut tab_rects = Vec::new();
        // The mouse wheel scrolls the tabs sideways (no Shift needed): the strip only scrolls that way.
        let wheel_sideways = std::mem::replace(&mut ui.style_mut().always_scroll_the_only_direction, true);
        // A thin bar below the tabs, not one floating over them that grows on hover and hides the names.
        let scroll_style = std::mem::replace(
            &mut ui.spacing_mut().scroll,
            egui::style::ScrollStyle {
                bar_width: 4.0,
                bar_inner_margin: 1.0,
                ..egui::style::ScrollStyle::solid()
            },
        );
        // When another tab becomes active (a file opened, Go to Definition, ...), bring it into view.
        let reveal = (self.active, self.tabs.len());
        let reveal_active = self.tab_strip_shown != Some(reveal);
        self.tab_strip_shown = Some(reveal);
        egui::ScrollArea::horizontal().id_salt("tabs").show(ui, |ui| {
            ui.horizontal(|ui| {
                for (i, tab) in self.tabs.iter().enumerate() {
                    let title = match tab {
                        Tab::File(d) => format!("{}{}", d.name(), if d.dirty() { " ●" } else { "" }),
                        Tab::Diff(d) => format!("{} {}", ic::GIT_DIFF, d.title),
                        Tab::Large(v) => format!("{} (read-only)", file_name(&v.path.to_string_lossy())),
                        Tab::FileHistory(history) => format!("{} {}", ic::TREE_STRUCTURE, history.title),
                        Tab::Hex(v) => v.title.clone(),
                        Tab::Image(v) => v.title.clone(),
                        Tab::Graph => format!("{} {}", ic::TREE_STRUCTURE, self.vcs.unwrap_or(Vcs::Git).history_title()),
                        Tab::Stash(view) => format!("{} {} diff", ic::GIT_DIFF, view.entry.selector),
                        Tab::Settings => format!("{} Settings", ic::GEAR),
                        Tab::Terminal(id) => self.terminals.get(*id).map(|tab| tab.label()).unwrap_or_default(),
                    };
                    let pinned = self.pinned_tabs.contains(&i);
                    let title = if pinned { format!("{} {title}", ic::PUSH_PIN) } else { title };
                    let soft = self.soft_tab.as_deref().is_some_and(|p| file_open::tab_is_file(tab, p));
                    let title = if soft {
                        RichText::new(title).italics()
                    } else {
                        RichText::new(title)
                    };
                    let r = ui.selectable_label(i == self.active, title);
                    let r = if soft {
                        r.on_hover_text("Preview: replaced by the next preview. Double-click to keep it open.")
                    } else {
                        r
                    };
                    if soft && r.double_clicked() {
                        keep = true;
                    }
                    if reveal_active && i == self.active {
                        r.scroll_to_me(None);
                    }
                    #[cfg(feature = "tour")]
                    tab_rects.push(r.rect);
                    if r.clicked() {
                        selected = Some(i);
                    }
                    if r.middle_clicked() {
                        close = Some(i);
                    }
                    let file_path = match tab {
                        Tab::File(d) => Some(d.path.clone()),
                        Tab::Diff(d) => Some(d.path.clone()),
                        Tab::Large(v) => Some(v.path.clone()),
                        Tab::FileHistory(history) => Some(history.path.clone()),
                        Tab::Hex(v) => Some(v.path.clone()),
                        Tab::Image(v) => Some(v.path.clone()),
                        Tab::Graph | Tab::Stash(_) | Tab::Settings | Tab::Terminal(_) => None,
                    };
                    let r = match &file_path {
                        Some(p) => r.on_hover_text(p.display().to_string()),
                        None => r,
                    };
                    let r = match tab {
                        Tab::Terminal(id) => r.on_hover_text(self.terminals.get(*id).map(|tab| tab.title()).unwrap_or_default()),
                        _ => r,
                    };
                    let n = self.tabs.len();
                    r.context_menu(|ui| {
                        let mut item = |ui: &mut egui::Ui, label: &str, enabled: bool, action: TabMenu| {
                            if ui.add_enabled(enabled, egui::Button::new(label)).clicked() {
                                menu = Some(action);
                                ui.close();
                            }
                        };
                        item(ui, if pinned { "Unpin Tab" } else { "Pin Tab" }, true, TabMenu::Pin(i));
                        item(ui, "Close", true, TabMenu::Close(i));
                        item(ui, "Close Others", n > 1, TabMenu::CloseOthers(i));
                        item(ui, "Close to the Right", i + 1 < n, TabMenu::CloseRight(i));
                        item(ui, "Close All", true, TabMenu::CloseAll);
                        if let Tab::Terminal(id) = tab {
                            ui.separator();
                            item(ui, "Move to the Bottom Panel", true, TabMenu::MoveTerminal(*id));
                        }
                        if let Some(p) = &file_path {
                            ui.separator();
                            if matches!(tab, Tab::File(_)) {
                                item(ui, "Open to the Side", true, TabMenu::Split(i));
                                item(ui, "Format document (Shift+Alt+F)", true, TabMenu::Format(i));
                            }
                            item(ui, "File History", true, TabMenu::History(p.clone()));
                            if matches!(tab, Tab::File(_) | Tab::Large(_) | Tab::Hex(_) | Tab::Image(_)) {
                                item(ui, "Select for Comparison", true, TabMenu::SelectForCompare(p.clone()));
                                item(
                                    ui,
                                    "Compare with Selected",
                                    self.compare_path.is_some(),
                                    TabMenu::Compare(p.clone()),
                                );
                            }
                            item(ui, "Copy Path", true, TabMenu::Copy(p.display().to_string()));
                            let rel = self.display_path(p);
                            item(ui, "Copy Relative Path", true, TabMenu::Copy(rel));
                            let saved = !matches!(tab, Tab::File(doc) if doc.untitled);
                            item(ui, crate::reveal::LABEL, saved, TabMenu::Reveal(p.clone()));
                        }
                    });
                    if icon_button(ui, ic::X).on_hover_text("Close (Ctrl/Cmd+W)").clicked() {
                        close = Some(i);
                    }
                    ui.add_space(6.0);
                }
            });
        });
        ui.style_mut().always_scroll_the_only_direction = wheel_sideways;
        ui.spacing_mut().scroll = scroll_style;
        if keep {
            self.soft_tab = None;
        }
        #[cfg(feature = "tour")]
        if let Some(t) = &mut self.tour {
            t.tab_rects = tab_rects;
        }
        if let Some(i) = selected {
            self.unfocus_pending_opens();
            self.activate_tab(i);
            // A tab picked in the strip is the main editor's: files opened next go there too.
            self.split_focused = false;
            self.focus_shown_terminal();
        }
        if let Some(i) = close {
            self.close_tab(i, false);
        }
        match menu {
            Some(TabMenu::Close(i)) => self.close_tabs(vec![i], false),
            Some(TabMenu::Pin(i)) => {
                if !self.pinned_tabs.remove(&i) {
                    self.pinned_tabs.insert(i);
                    if self.soft_tab.as_deref().is_some_and(|p| file_open::tab_is_file(&self.tabs[i], p)) {
                        self.soft_tab = None;
                    }
                }
            }
            Some(TabMenu::CloseOthers(i)) => self.close_unpinned_tabs((0..self.tabs.len()).filter(|&j| j != i).collect()),
            Some(TabMenu::CloseRight(i)) => self.close_unpinned_tabs((i + 1..self.tabs.len()).collect()),
            Some(TabMenu::CloseAll) => self.run_command(Command::CloseAllTabs),
            Some(TabMenu::Copy(text)) => ui.ctx().copy_text(text),
            Some(TabMenu::Format(i)) => self.format_document(i),
            Some(TabMenu::Split(i)) => self.show_in_split(i),
            Some(TabMenu::MoveTerminal(id)) => self.move_terminal(id),
            Some(TabMenu::History(path)) => self.open_file_history(&path, None),
            Some(TabMenu::SelectForCompare(path)) => self.select_for_compare(path),
            Some(TabMenu::Compare(path)) => self.compare_with_selected(path),
            Some(TabMenu::Reveal(path)) => self.reveal_in_file_manager(&path),
            None => {}
        }
    }

    /// Below the tabs: the shown file's path relative to the folder, as breadcrumbs;
    /// clicking a folder shows it in the Explorer.
    fn path_bar(&mut self, ui: &mut egui::Ui) {
        let Some(path) = self.active_path().map(Path::to_owned) else {
            return;
        };
        let mut reveal = None;
        let crumb_style = egui::TextStyle::Name(fonts::BREADCRUMB_STYLE.into());
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            if self.can_preview(self.active) && icon_button(ui, ic::EYE).on_hover_text("Open Preview to the Side").clicked() {
                self.open_markdown_preview(self.active);
            }
            let sep = |ui: &mut egui::Ui| {
                ui.label(RichText::new(ic::CARET_RIGHT).text_style(crumb_style.clone()).weak());
            };
            match self.root.as_deref().filter(|root| path.starts_with(root)) {
                Some(root) => {
                    let crumb = |ui: &mut egui::Ui, text: String, dir: &Path| {
                        ui.add(egui::Button::new(RichText::new(text).text_style(crumb_style.clone())).frame(false))
                            .on_hover_text(format!("Show {} in the Explorer", dir.display()))
                            .clicked()
                    };
                    // Relative to the project folder, without its name: `models > cosa.c`.
                    let mut dir = root.to_path_buf();
                    let rel = path.strip_prefix(root).unwrap_or(&path);
                    let parts: Vec<_> = rel.iter().collect();
                    for (i, part) in parts.iter().enumerate() {
                        if i > 0 {
                            sep(ui);
                        }
                        dir.push(part);
                        let name = part.to_string_lossy().into_owned();
                        if i + 1 == parts.len() {
                            ui.label(RichText::new(name).text_style(crumb_style.clone()).strong());
                        } else if crumb(ui, name, &dir) {
                            reveal = Some(dir.clone());
                        }
                    }
                }
                None => {
                    ui.label(RichText::new(path.display().to_string()).text_style(crumb_style.clone()));
                }
            }
        });
        if self.settings.header_lines {
            ui.separator();
        } else {
            ui.add_space(ui.spacing().item_spacing.y);
        }
        if let Some(dir) = reveal {
            self.reveal_folder(dir);
        }
    }

    /// Show `dir` in the Explorer: open its parents and itself, scroll to it, highlight it.
    fn reveal_folder(&mut self, dir: PathBuf) {
        let Some(root) = self.root.clone() else { return };
        self.side = Side::Explorer;
        self.side_open = true;
        for d in dir.ancestors().take_while(|d| d.starts_with(&root) && *d != root) {
            self.expanded.insert(d.to_path_buf());
        }
        if dir != root {
            self.explorer_scroll_to = Some(dir.clone());
            self.explorer_marked = Some(dir);
            self.explorer_selection = None;
        }
    }

    /// The editor area with no tabs: the start page, or a hint when a folder is open.
    fn empty_editor(&mut self, ui: &mut egui::Ui) {
        if self.root.is_none() {
            self.start_page(ui);
        } else {
            ui.centered_and_justified(|ui| {
                ui.weak("Open a file from the Explorer, or press Ctrl/Cmd+P");
            });
        }
    }

    fn colors_window(&self, ui: &egui::Ui) -> bool {
        self.settings
            .themes
            .active(ui.visuals().dark_mode)
            .colors_window(self.settings.color_window)
    }

    fn central(&mut self, ui: &mut egui::Ui) {
        self.settle_soft_tab();
        if self.tabs.is_empty() {
            self.empty_editor(ui);
            return;
        }
        if self.colors_window(ui) {
            egui::Frame::new().fill(ui.visuals().faint_bg_color).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                self.tab_strip(ui);
            });
        } else {
            self.tab_strip(ui);
        }
        ui.separator();
        // The tab strip may have just closed tabs (its x buttons, its menu): the last
        // one, or the active one at the end. Never index a tab that is gone.
        if self.tabs.is_empty() {
            self.empty_editor(ui);
            return;
        }
        self.active = self.active.min(self.tabs.len() - 1);
        self.path_bar(ui);
        let active = self.active;
        let mut open_path = None;
        let mut goto_at = None;
        let mut editor_out = None;
        let mut disk_action = None;
        let mut view_memory = false;
        let mut stash_definition = None;
        let mut large_definition = None;
        let mut toolbar_action = None;
        let (jira_label, jira_pending) = match self.tabs.get(active) {
            Some(Tab::File(doc)) => (self.jira_label(doc.id), self.jira_pending(doc.id)),
            _ => (String::new(), false),
        };
        // Diagnostics of the active file, for squiggles (collected before borrowing the tab).
        let diags = self.squiggles_for(active, ui.visuals());
        // The completion popup takes its keys before the editor sees them.
        self.completion_keys(&ui.ctx().clone());
        if !self.markdown_pane(ui) {
            self.split_pane(ui);
            if self.split.is_some() && !self.split_focused {
                Self::pane_accent(ui);
            }
        }
        let marks = self.find_matches();
        let global_marks = self.search_marks(active);
        // .editorconfig's indent wins over the one detected from the file.
        let editorconfig_indent = match self.tabs.get(active) {
            Some(Tab::File(doc)) => self.editorconfig_indent(&doc.path),
            _ => None,
        };
        let rename_open = self.rename_open();
        let active_vcs = match self.tabs.get(active) {
            Some(Tab::File(doc)) => self.repo_of(&doc.path).map(|(_, vcs)| vcs),
            _ => None,
        };
        if matches!(self.tabs.get(active), Some(Tab::Diff(_))) {
            open_path = self.diff_tab_ui(ui, active);
            self.refresh_diff();
        } else {
            match &mut self.tabs[active] {
                Tab::File(doc) => {
                    if let Some(unit) = editorconfig_indent
                        && doc.indent != unit
                    {
                        doc.indent = unit;
                    }
                    let dialog_open = self.quick_open.is_some()
                        || self.confirm.is_some()
                        || self.install_prompt.is_some()
                        || self.open_folder.is_some()
                        || self.open_folder_choice.is_some()
                        || self.search_replace.confirming()
                        || self.c_flags.is_open()
                        || self.goto_line.is_some()
                        || self.image_paste.is_some()
                        || self.note_title.is_some()
                        || rename_open;
                    // While the split has focus, its own find bar takes F3 / Enter / Esc.
                    if notes::is_markdown(doc) && !doc.read_only {
                        let preview_open = self.preview.as_ref().is_some_and(|p| p.doc == doc.id);
                        toolbar_action = md_toolbar::toolbar(ui, &mut self.md_table, preview_open, &jira_label, jira_pending);
                    }
                    self.find.bar(ui, doc, dialog_open || (self.split.is_some() && self.split_focused));
                    disk_action = disk_changed_bar(ui, doc);
                    view_memory = hex_view::firmware_bar(ui, doc);
                    let fresh = match active_vcs {
                        Some(Vcs::Svn) => doc.blame_version.is_some() && !doc.dirty(),
                        _ => doc.blame_version == Some(doc.version),
                    };
                    let inline = if self.settings.inline_blame && fresh {
                        let line = doc.line_col().0;
                        doc.blame.as_ref().and_then(|b| b.line(line)).map(|l| l.describe(blame::now()))
                    } else {
                        None
                    };
                    if self.settings.sticky_scroll
                        && let Some(scopes) = self.outline.sticky_scopes((doc.id, doc.version))
                    {
                        doc.ed.set_sticky_outline(doc.version, scopes);
                    }
                    let (message, paste) = notes::paste_images(ui, ui.make_persistent_id(("editor", doc.id, 0u8)), doc);
                    if let Some(message) = message {
                        self.message = message;
                    }
                    if paste.is_some() {
                        self.image_paste = paste;
                    }
                    let out = editor(
                        ui,
                        doc,
                        &self.settings,
                        inline,
                        &diags,
                        marks.as_deref().map_or(&[], Vec::as_slice),
                        0,
                        None,
                        global_marks.as_deref().map_or(&[], Vec::as_slice),
                        &self.highlights,
                    );
                    if let Some(idx) = out.goto {
                        goto_at = Some(idx);
                    }
                    if out.focused {
                        self.split_focused = false;
                    }
                    editor_out = Some(out);
                    self.find.after_editor(ui, doc);
                }
                Tab::Diff(_) => {} // diff_tab_ui
                Tab::Large(v) => {
                    if let Some((text, idx)) = large_view(ui, v) {
                        large_definition = Some((v.path.clone(), text, idx));
                    }
                }
                Tab::Hex(v) => v.show(ui),
                Tab::Image(v) => {
                    v.show(ui);
                    if let Some(message) = v.message.take() {
                        self.message = message;
                    }
                }
                Tab::Settings => self.settings_tab(ui),
                Tab::Terminal(id) => {
                    let id = *id;
                    self.terminal_tab(ui, id);
                }
                Tab::FileHistory(v) => v.show(ui, self.settings.diff_ignore_eol),
                Tab::Stash(view) => {
                    let cx = commit_view::ViewCx {
                        settings: &self.settings,
                        highlights: &self.highlights,
                    };
                    stash_definition = view.show(ui, &cx);
                }
                Tab::Graph => self.graph_tab(ui),
            }
        }
        if let Some(p) = open_path {
            self.open_file(&p);
        }
        if let Some(md_toolbar::ToolbarAction::Run(command)) = toolbar_action {
            self.run_command(command);
        }
        if let Some(action) = disk_action {
            self.disk_changed(active, action);
        }
        if view_memory {
            self.view_firmware(active);
        }
        if let Some(out) = &editor_out {
            self.gutter_popup(ui, active, 0, out.gutter_click);
            self.last_caret = out.caret;
            self.after_editor(out);
            if let Some(command) = out.context_command {
                self.run_command(command);
            }
            self.sync_markdown_preview(active, out);
        }
        if let Some(idx) = goto_at {
            self.go_to_definition(idx, ui.ctx());
        }
        if let Some((path, text, idx)) = stash_definition.or(large_definition) {
            self.go_to_definition_in(&path, &text, idx, ui.ctx());
        }
    }

    fn background_activity(&self, server: Option<&lsp::Client>) -> Vec<(String, Option<String>)> {
        let mut activity = Vec::new();
        if self.save_batch_pending() || self.document_action_pending(|_| true) {
            activity.push(("Saving or formatting files…".into(), None));
        }
        if self.search_replace.busy() && !self.search_replace.confirming() {
            activity.push(("Preparing or applying replacements…".into(), None));
        }
        if self.tree_rx.is_some() {
            activity.push(("Loading folders…".into(), None));
        }
        if let Some(job) = &self.install {
            activity.push((job.progress.describe(job.command), None));
        }
        if self.goto_rx.is_some() {
            activity.push(("Finding definition…".into(), None));
        }
        if self.c_flags.running() {
            activity.push(("Generating compile database…".into(), None));
        }
        if self.search.rx.is_some() {
            let suffix = if self.search.total == 1 { "result" } else { "results" };
            activity.push((format!("Searching… {} {suffix}", self.search.total), None));
        }

        let mut clients: Vec<_> = self.lsp.clients().map(Arc::as_ref).collect();
        clients.sort_unstable_by_key(|client| (server.map(|s| s.name) != Some(client.name), client.name));
        for client in clients {
            for progress in client.active_progress() {
                let mut label = format!("{}: {}", client.name, progress.title);
                if let Some(percentage) = progress.percentage {
                    label.push_str(&format!(" {percentage}%"));
                }
                activity.push((label, progress.message));
            }
            if client.is_starting() {
                activity.push((format!("{}: Starting…", client.name), None));
            }
        }

        if let Some(job) = &self.bg_task {
            activity.push((format!("{}…", job.operation.label()), None));
        }
        if self.status_rx.is_some()
            && let Some(vcs) = self.vcs
        {
            activity.push((format!("Refreshing {}…", vcs.name()), None));
        }
        if self.diff_rx.is_some() {
            activity.push(("Loading diff…".into(), None));
        }
        if !self.open_jobs.is_empty() {
            activity.push(("Opening file…".into(), None));
        }
        activity
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        self.activity.observe(&self.message);
        let fps = self.settings.show_fps.then(|| match self.fps.current(Instant::now()) {
            (fps, Some(ms)) => format!("{fps} fps · {ms:.1} ms"),
            (fps, None) => format!("{fps} fps"),
        });
        let index = self.focused_document_index();
        let file = match self.tabs.get(index) {
            Some(Tab::File(doc)) => Some((doc, doc.ext())),
            _ => None,
        };
        let server = file.as_ref().and_then(|(doc, ext)| {
            if self.path_is_ignored(&doc.path) {
                return None;
            }
            let specs = lsp::servers_for(ext);
            self.lsp
                .clients()
                .find(|client| specs.iter().any(|spec| spec.name == client.name))
                .map(Arc::as_ref)
        });
        let activity = self.background_activity(server);
        let mut toggle_activity = false;
        let mut open_problems = false;
        let mut open_c_settings = false;
        let mut set_tab_size = None;
        let mut file_command = None;
        ui.horizontal(|ui| {
            if self.repo.is_some() {
                let branch = format!("{} {} {}", ic::GIT_BRANCH, self.status.branch, self.status.ahead_behind);
                ui.add(egui::Label::new(branch).truncate());
                ui.separator();
            }
            open_problems = self.problems.status_button(ui).clicked();
            toggle_activity = ui
                .selectable_label(self.activity.open, ic::INFO)
                .on_hover_text("Activity and notifications")
                .clicked();
            ui.separator();
            if let Some(text) = &fps {
                ui.add(egui::Label::new(RichText::new(text).weak().monospace())).on_hover_text(
                    "Frames drawn in the last second, and the time the last frame took to build. \
                         edittr only redraws when something changes, so an idle window shows about 1 fps.",
                );
                ui.separator();
                // Keep the count fresh while idle.
                if window_focused(ui.ctx()) {
                    ui.ctx().request_repaint_after(Duration::from_secs(1));
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some((doc, ext)) = &file {
                    let (backend, hint) = match server {
                        Some(client) => (client.name, "Language server for go to definition (Ctrl/Cmd+click or F12)"),
                        None => (
                            "text search",
                            "Go to definition (Ctrl/Cmd+click or F12) uses text search for this file",
                        ),
                    };
                    let language = format!("{} · {backend}", language_name(ext));
                    ui.add(
                        egui::Label::new(RichText::new(language).weak())
                            .truncate()
                            .show_tooltip_when_elided(false),
                    )
                    .on_hover_text(hint);
                    if server.is_some_and(|client| client.name == "clangd")
                        && let Some(root) = &self.root
                    {
                        let flags = &self.lsp.database.flags;
                        let text = RichText::new(self.lsp.database.label(root)).weak();
                        let text = if matches!(
                            flags,
                            crate::clangd::FlagSource::None | crate::clangd::FlagSource::Generated { stale: true }
                        ) {
                            text.color(ui.visuals().warn_fg_color)
                        } else {
                            text
                        };
                        let hint = "Where clangd's compile flags come from. Click for C/C++ settings \
                                    and \"Generate compile database\".";
                        if ui
                            .add(egui::Label::new(text).truncate().sense(egui::Sense::click()))
                            .on_hover_text(hint)
                            .clicked()
                        {
                            open_c_settings = true;
                        }
                    }
                    // Tab size: click to change.
                    let tab_size = self.settings.tab_size;
                    ui.menu_button(RichText::new(format!("Tab size: {tab_size}")).weak(), |ui| {
                        for n in 1..=8 {
                            if ui.radio(tab_size == n, n.to_string()).clicked() {
                                set_tab_size = Some(n);
                                ui.close();
                            }
                        }
                    });
                    file_command = file_open::format_status(ui, doc);
                    let (line, col) = if self.split_focused && self.split == Some(self.active) {
                        doc.side
                            .as_ref()
                            .map_or_else(|| doc.line_col(), |side| doc.line_col_at(side.cursor))
                    } else {
                        doc.line_col()
                    };
                    ui.add(egui::Label::new(RichText::new(format!("Ln {}, Col {}", line + 1, col + 1)).weak()).truncate());
                }
                if let Some((first, _)) = activity.first() {
                    if window_focused(ui.ctx()) {
                        ui.ctx().request_repaint_after(ACTIVITY_POLL);
                    }
                    if file.is_some() {
                        ui.separator();
                    }
                    let label = if activity.len() == 1 {
                        first.clone()
                    } else {
                        format!("{first} · +{}", activity.len() - 1)
                    };
                    let tooltip = activity
                        .iter()
                        .map(|(label, detail)| match detail {
                            Some(detail) if !detail.is_empty() => format!("{label}\n{detail}"),
                            _ => label.clone(),
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    status_spinner(ui).on_hover_text(&tooltip);
                    toggle_activity |= ui
                        .add(
                            egui::Label::new(label)
                                .truncate()
                                .sense(egui::Sense::click())
                                .show_tooltip_when_elided(false),
                        )
                        .on_hover_text(tooltip)
                        .clicked();
                }
                if !self.message.is_empty() {
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        toggle_activity |= ui
                            .add(egui::Label::new(&self.message).truncate().sense(egui::Sense::click()))
                            .clicked();
                    });
                }
            });
        });
        if toggle_activity {
            self.activity.open = !self.activity.open;
        }
        self.activity.show(ui.ctx(), &activity, &mut self.message, &mut self.search);
        if open_problems {
            self.open_problems();
        }
        if open_c_settings {
            self.open_c_settings();
        }
        if let Some(n) = set_tab_size {
            self.set_tab_size(n);
        }
        if let Some(command) = file_command {
            self.run_command(command);
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        self.goto_line_dialog(ctx);
        self.new_entry_dialog(ctx);
        self.image_paste_dialog(ctx);
        self.note_title_dialog(ctx);
        self.notes_dialog(ctx);
        self.lsp_edit_ui(ctx);
        self.graph_dialog(ctx);
        self.stash_dialog(ctx);
        self.remotes_dialog(ctx);
        self.task_inputs_dialog(ctx);
        self.c_flags_dialogs(ctx);
        self.affix_dialog(ctx);
        // Quick open
        if let Some(q) = &mut self.quick_open {
            let mut chosen = None;
            // Esc is taken here, before the text box can swallow it.
            let mut close = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
            let popup = egui::Window::new("Go to file")
                .title_bar(false)
                .anchor(egui::Align2::CENTER_TOP, [0.0, 60.0])
                .fixed_size([520.0, 360.0])
                .show(ctx, |ui| {
                    // Up/Down move through the list. Take them before the text box sees
                    // them, or it jumps its cursor to the start / end of the query.
                    let (up, down) = ui.input_mut(|i| {
                        (
                            i.consume_key(Modifiers::NONE, Key::ArrowUp),
                            i.consume_key(Modifiers::NONE, Key::ArrowDown),
                        )
                    });
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut q.query)
                            .hint_text("Type to search files…")
                            .desired_width(f32::INFINITY),
                    );
                    r.request_focus();
                    if r.changed() {
                        q.selected = 0;
                    }
                    let (name, target) = goto_line::split_line_target(&q.query);
                    // Rank only when the query or the file list changed, not every frame.
                    let rerank = q.matched_query.as_deref() != Some(q.query.as_str());
                    if rerank {
                        // `name:183` / `name:183-190`: rank by the name part only.
                        let name = workspace::with_slashes(name.to_owned());
                        q.matches = fuzzy_filter(&q.files.lower, &name, QUICK_OPEN_LIMIT, Some(q.recent_count));
                        q.selected = q.selected.min(q.matches.len().saturating_sub(1));
                        q.matched_query = Some(q.query.clone());
                    }
                    if down {
                        q.selected = (q.selected + 1).min(q.matches.len().saturating_sub(1));
                    }
                    if up {
                        q.selected = q.selected.saturating_sub(1);
                    }
                    // `:183` alone goes to a line in the current file.
                    if (q.query.trim().is_empty() || !name.is_empty()) && ui.input(|i| i.key_pressed(Key::Enter)) {
                        chosen = q.matches.get(q.selected).map(|&i| q.files.paths[i].clone());
                    }
                    if let Some(t) = target {
                        let lines = match t.end {
                            Some(end) => format!("lines {}\u{2013}{}", t.line + 1, end + 1),
                            None => format!("line {}", t.line + 1),
                        };
                        let what = if name.is_empty() { "in this file" } else { "of the chosen file" };
                        ui.weak(format!("Go to {lines} {what}"));
                    }
                    let row_height = ui.spacing().interact_size.y;
                    let step = row_height + ui.spacing().item_spacing.y;
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show_rows(ui, row_height, q.matches.len(), |ui, range| {
                            if (up || down || rerank) && !q.matches.is_empty() {
                                let y = ui.max_rect().top() + (q.selected as f32 - range.start as f32) * step;
                                let rect = egui::Rect::from_min_size(egui::pos2(ui.min_rect().left(), y), egui::vec2(1.0, row_height));
                                ui.scroll_to_rect_animation(rect, None, egui::style::ScrollAnimation::none());
                            }
                            for i in range {
                                let path = &q.files.paths[q.matches[i]];
                                if path_row(ui, path, i == q.selected, row_height).clicked() {
                                    chosen = Some(path.clone());
                                }
                            }
                        });
                });
            // A click anywhere outside the popup closes it.
            if let Some(popup) = popup {
                let outside =
                    ctx.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| !popup.response.rect.contains(p)));
                close |= outside;
            }
            let (name, target) = goto_line::split_line_target(&q.query);
            // `:183` on its own: a line in the current file.
            let here = name.is_empty() && target.is_some() && chosen.is_none() && ctx.input(|i| i.key_pressed(Key::Enter));
            if let (Some(f), Some(root)) = (chosen, self.root.clone()) {
                self.open_with_target(&root.join(f), target.map_or(file_open::Target::None, file_open::Target::Line));
                close = true;
            }
            if here
                && let Some(target) = target
                && let Some(Tab::File(doc)) = self.tabs.get_mut(self.active)
            {
                goto_line::select_target(doc, target);
            }
            if close || here {
                self.quick_open = None;
            }
        }

        self.open_folder_choice_dialog(ctx);
        // Linux fallback when a native picker isn't available.
        if let Some((kind, path)) = &mut self.open_folder {
            let kind = *kind;
            let mut done = None;
            egui::Modal::new(egui::Id::unique("open_folder")).show(ctx, |ui| {
                ui.set_width(480.0);
                ui.heading(kind.title());
                let r = ui.add(egui::TextEdit::singleline(path).desired_width(f32::INFINITY));
                r.request_focus();
                ui.horizontal(|ui| {
                    if ui.button("Open").clicked() || ui.input(|i| i.key_pressed(Key::Enter)) {
                        done = Some(true);
                    }
                    if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                        done = Some(false);
                    }
                });
            });
            match done {
                Some(true) => {
                    let p = expand_home(path.trim());
                    match kind {
                        OpenKind::File if !p.is_file() => self.message = format!("Not a file: {}", p.display()),
                        OpenKind::Folder if !p.is_dir() => self.message = format!("Not a directory: {}", p.display()),
                        _ => {
                            self.open_folder = None;
                            self.open_picked_path(kind, workspace::canonical(&p).unwrap_or(p));
                        }
                    }
                }
                Some(false) => self.open_folder = None,
                None => {}
            }
        }

        // Language server install offer
        if let Some(command) = self.install_prompt {
            let mut answer = None;
            let source = installer::installable(command).map(|i| i.source).unwrap_or_default();
            egui::Modal::new(egui::Id::unique("install_prompt")).show(ctx, |ui| {
                ui.set_max_width(440.0);
                ui.heading(format!("Install {command}?"));
                ui.add_space(4.0);
                ui.label(format!(
                    "Go to definition is much more accurate with the {command} language server. \
                     edittr can install it for you from {source}."
                ));
                ui.weak(format!("It goes into {}", installer::servers_dir().display()));
                ui.weak("Until then, go to definition uses text search.");
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button(format!("{} Install", ic::CLOUD_ARROW_DOWN)).clicked() {
                        answer = Some(true);
                    }
                    if ui.button("Not now").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                        answer = Some(false);
                    }
                });
            });
            match answer {
                Some(true) => {
                    self.install_prompt = None;
                    self.start_install(command, ctx);
                }
                Some(false) => {
                    self.install_prompt = None;
                    self.install_declined.insert(command);
                }
                None => {}
            }
        }

        // A modal keeps the affected tabs stable while asynchronous saves finish.
        if self.save_batch_pending() {
            egui::Modal::new(egui::Id::unique("saving_batch")).show(ctx, |ui| {
                ui.label("Saving files…");
            });
        }
        // Confirmations
        if let Some(c) = &self.confirm {
            let text = match c {
                Confirm::CloseTabs(idx) => {
                    let dirty: Vec<String> = idx
                        .iter()
                        .filter_map(|&i| match self.tabs.get(i) {
                            Some(Tab::File(d)) if d.dirty() => Some(d.name()),
                            _ => None,
                        })
                        .collect();
                    let running: Vec<String> = idx
                        .iter()
                        .filter_map(|&i| match self.tabs.get(i) {
                            Some(Tab::Terminal(id)) => self.terminals.get(*id)?.busy(),
                            _ => None,
                        })
                        .collect();
                    let files = match dirty.as_slice() {
                        [] => None,
                        [one] => Some(format!("{one} has unsaved changes. Save changes before closing?")),
                        many => Some(format!(
                            "{} files have unsaved changes ({}). Save changes before closing?",
                            many.len(),
                            many.join(", ")
                        )),
                    };
                    let programs = match running.as_slice() {
                        [] => None,
                        [one] => Some(format!("{one} is still running in a terminal. Close it and end the program?")),
                        many => Some(format!(
                            "{} programs are still running in terminals ({}). Close them and end the programs?",
                            many.len(),
                            many.join(", ")
                        )),
                    };
                    match [files, programs].into_iter().flatten().collect::<Vec<_>>() {
                        // What was running has ended meanwhile.
                        none if none.is_empty() => "Close these tabs?".into(),
                        some => some.join("\n"),
                    }
                }
                Confirm::ReopenEncoding(_, encoding, name) => {
                    format!("{name} has unsaved changes. Discard them and reopen with {}?", encoding.label())
                }
                Confirm::SwitchWorkspace(_) => "Save changes before opening the folder?".into(),
                Confirm::CloseFolder => "Save changes before closing the folder?".into(),
                Confirm::Quit => {
                    let dirty: Vec<String> = self
                        .tabs
                        .iter()
                        .filter_map(|t| match t {
                            Tab::File(d) if d.dirty() => Some(d.name()),
                            _ => None,
                        })
                        .collect();
                    match dirty.as_slice() {
                        [one] => format!("{one} has unsaved changes.\nSave changes before quitting?"),
                        many => format!(
                            "{} files have unsaved changes:\n{}\n\nSave changes before quitting?",
                            many.len(),
                            many.join("\n")
                        ),
                    }
                }
                Confirm::Discard(f) => format!("Discard all changes to {}?\nThis cannot be undone.", f.path),
                Confirm::DiscardFolder(path, changes) => {
                    let new = changes.iter().filter(|c| c.code == '?').count();
                    let files = if changes.len() == 1 {
                        "1 file".to_owned()
                    } else {
                        format!("{} files", changes.len())
                    };
                    let deleted = match new {
                        0 => String::new(),
                        1 => "\n1 new (untracked) file will be deleted.".into(),
                        n => format!("\n{n} new (untracked) files will be deleted."),
                    };
                    format!("Discard all changes in {path}/ ({files})?{deleted}\nThis cannot be undone.")
                }
                Confirm::StageFolder(path, count, stage) => {
                    let files = if *count == 1 {
                        "1 file".to_owned()
                    } else {
                        format!("{count} files")
                    };
                    format!("{} {files} in {path}/?", if *stage { "Stage" } else { "Unstage" })
                }
                Confirm::DropStash(entry) => format!("Drop {}?\nThis cannot be undone.", entry.title()),
                Confirm::CloseTerminal(_, program) => {
                    format!("{program} is still running in this terminal.\nClose the terminal and end it?")
                }
            };
            let button = match c {
                Confirm::StageFolder(_, _, true) => "Stage",
                Confirm::StageFolder(_, _, false) => "Unstage",
                Confirm::Quit => "Quit without saving",
                Confirm::DropStash(_) => "Drop",
                Confirm::CloseTerminal(..) => "Close terminal",
                Confirm::CloseTabs(idx) if !idx.iter().any(|&i| matches!(self.tabs.get(i), Some(Tab::File(d)) if d.dirty())) => "Close",
                Confirm::CloseTabs(_)
                | Confirm::ReopenEncoding(..)
                | Confirm::SwitchWorkspace(_)
                | Confirm::CloseFolder
                | Confirm::Discard(_)
                | Confirm::DiscardFolder(..) => "Discard",
            };
            let dirty_count = self
                .tabs
                .iter()
                .enumerate()
                .filter(|(i, tab)| {
                    matches!(tab, Tab::File(doc) if doc.dirty())
                        && match c {
                            Confirm::CloseTabs(indices) => indices.contains(i),
                            Confirm::SwitchWorkspace(_) | Confirm::CloseFolder | Confirm::Quit => true,
                            _ => false,
                        }
                })
                .count();
            let mut answer = None;
            egui::Modal::new(egui::Id::unique("confirm")).show(ctx, |ui| {
                ui.label(text);
                ui.horizontal(|ui| {
                    if dirty_count > 0 && ui.button(if dirty_count == 1 { "Save" } else { "Save All" }).clicked() {
                        answer = Some(2);
                    }
                    if ui.button(button).clicked() {
                        answer = Some(1);
                    }
                    if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                        answer = Some(0);
                    }
                });
            });
            if let Some(yes) = answer {
                let c = self.confirm.take().unwrap();
                if yes == 2 {
                    self.save_all(Some(c));
                } else if yes == 0
                    && let Confirm::CloseTerminal(id, _) = c
                {
                    // Back to the program.
                    self.reveal_terminal(id, true);
                } else if yes == 1 {
                    match c {
                        Confirm::CloseTabs(idx) => self.close_tabs(idx, true),
                        Confirm::ReopenEncoding(id, encoding, _) => self.start_reopen_with_encoding(id, encoding),
                        Confirm::SwitchWorkspace(root) => self.switch_workspace_confirmed(root),
                        Confirm::CloseFolder => self.close_folder(true),
                        Confirm::Discard(f) => {
                            if let Some(repo) = &self.repo {
                                let path = repo.join(&f.path);
                                self.spawn_vcs(VcsOperation::Discard(path), move |vcs, repo| vcs.discard(repo, &f));
                            }
                        }
                        Confirm::DiscardFolder(path, changes) => {
                            if let Some(repo) = &self.repo {
                                let path = repo.join(&path);
                                self.spawn_vcs(VcsOperation::Discard(path), move |vcs, repo| vcs.discard_many(repo, &changes));
                            }
                        }
                        Confirm::StageFolder(path, _, stage) => self.stage_change(Some(path), stage),
                        Confirm::DropStash(entry) => self.run_stash_action(*entry, vcs::StashAction::Drop),
                        Confirm::CloseTerminal(id, _) => self.end_terminal(id),
                        Confirm::Quit => {
                            self.quit_confirmed = true;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    }
                }
            }
        }
    }
}

impl App {
    /// Closing the window (or quitting) with unsaved changes asks first.
    fn confirm_quit(&mut self, ctx: &egui::Context) {
        if !ctx.input(|i| i.viewport().close_requested()) || self.quit_confirmed {
            return;
        }
        if self.save_batch_pending() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            return;
        }
        if self.tabs.iter().any(|t| matches!(t, Tab::File(d) if d.dirty())) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.confirm = Some(Confirm::Quit);
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.settings.show_fps {
            self.fps.record(Instant::now(), frame.info().cpu_usage);
        }
        self.confirm_quit(&ctx);
        if self.poll_session_restore() {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.centered_and_justified(|ui| ui.weak("Restoring session…"));
            });
            return;
        }
        self.activity.observe(&self.message);
        self.poll_background(&ctx);
        self.activity.observe(&self.message);
        self.file_drops(&ctx, || crate::pointer::position(frame, &ctx));
        self.notes_key_shortcuts(&ctx);
        self.explorer_rename_shortcut(&ctx);
        self.begin_explorer_input(&ctx);
        self.shortcuts(&ctx);
        self.picker_dialog(&ctx);
        self.delete_dialog(&ctx);
        self.rename_dialog(&ctx);

        let title = match &self.root {
            Some(r) => format!("{} — edittr", dir_name(r)),
            None => "edittr".to_string(),
        };
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }

        let status = egui::Panel::bottom("status");
        let status = if self.colors_window(ui) {
            status.frame(egui::Frame::side_top_panel(ui.style()).fill(ui.visuals().extreme_bg_color))
        } else {
            status
        };
        status.show(ui, |ui| self.status_bar(ui));
        egui::Panel::left("activity")
            .resizable(false)
            .exact_size(44.0)
            .show(ui, |ui| self.activity_bar(ui));
        self.show_session_sidebar(ui);
        self.terminal_panel(ui);
        self.call_hierarchy_panel(ui);
        egui::CentralPanel::default().show(ui, |ui| self.central(ui));
        self.open_requested_path(frame);
        self.pick_notes_folder(frame);
        self.save_as_dialog(frame);
        self.insert_image_dialog(frame);
        self.dialogs(&ctx);
        self.sync_active_document();
        self.refresh_outline();
        self.project_replace_modal(&ctx);
        self.assist_ui(&ctx);
        self.explorer_delete_shortcut(&ctx);
        self.snapshot.retain(match self.tabs.get(self.active) {
            Some(Tab::File(doc)) => Some((doc.id, doc.version)),
            _ => None,
        });
        self.recovery_ui(&ctx);
        self.record_session(false);
        #[cfg(feature = "tour")]
        if let Some(mut t) = self.tour.take() {
            t.tick(self, &ctx);
            self.tour = Some(t);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.record_session(true);
        if let Some(recovery) = &mut self.recovery {
            recovery.finish();
        }
    }

    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw: &mut egui::RawInput) {
        #[cfg(feature = "tour")]
        if let Some(t) = &mut self.tour {
            t.raw_input_hook(raw);
        }
        self.alt_code.filter(raw);
    }
}

fn language_name(ext: &str) -> &'static str {
    match ext {
        "rs" => "Rust",
        "c" | "h" => "C",
        "cc" | "cpp" | "cxx" | "hh" | "hpp" | "hxx" => "C++",
        "ts" | "mts" | "cts" => "TypeScript",
        "tsx" => "TypeScript React",
        "js" | "mjs" | "cjs" => "JavaScript",
        "jsx" => "JavaScript React",
        "py" | "pyi" => "Python",
        "go" => "Go",
        "md" | "markdown" => "Markdown",
        "json" | "jsonc" => "JSON",
        "toml" => "TOML",
        "yaml" | "yml" => "YAML",
        "sh" | "bash" | "zsh" | "fish" => "Shell",
        "htm" | "html" => "HTML",
        "css" => "CSS",
        "scss" => "SCSS",
        "xml" | "svg" => "XML",
        "java" => "Java",
        "rb" => "Ruby",
        "php" => "PHP",
        "lua" => "Lua",
        "zig" => "Zig",
        "cs" => "C#",
        "swift" => "Swift",
        "kt" | "kts" => "Kotlin",
        "vue" => "Vue",
        "less" => "Less",
        "sass" => "Sass",
        "cmake" | "CMakeLists.txt" => "CMake",
        "tf" | "tfvars" | "hcl" => "Terraform",
        "proto" => "Protocol Buffers",
        "graphql" | "gql" => "GraphQL",
        "ps1" | "psm1" | "psd1" => "PowerShell",
        "Dockerfile" | "dockerfile" | "Containerfile" | "containerfile" => "Dockerfile",
        "sql" => "SQL",
        "can" | "cin" => "CAPL",
        _ => "Plain Text",
    }
}

// Advance on the activity timer so the spinner doesn't request full-speed animation.
/// Frames drawn in the last second and the CPU time of the last one (Settings > Show FPS).
#[derive(Default)]
struct FrameStats {
    times: std::collections::VecDeque<Instant>,
    cpu_ms: Option<f32>,
}

impl FrameStats {
    fn record(&mut self, now: Instant, cpu_seconds: Option<f32>) {
        self.times.push_back(now);
        self.cpu_ms = cpu_seconds.map(|s| s * 1000.0);
        self.forget_before(now);
    }

    fn forget_before(&mut self, now: Instant) {
        while self.times.front().is_some_and(|t| now.duration_since(*t) > Duration::from_secs(1)) {
            self.times.pop_front();
        }
    }

    fn current(&mut self, now: Instant) -> (usize, Option<f32>) {
        self.forget_before(now);
        (self.times.len(), self.cpu_ms)
    }
}

fn window_focused(ctx: &egui::Context) -> bool {
    ctx.input(|i| i.viewport().focused.unwrap_or(i.focused))
}

fn status_spinner(ui: &mut egui::Ui) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::Vec2::splat(14.0), egui::Sense::hover());
    response.widget_info(|| egui::WidgetInfo::new(egui::Role::ProgressIndicator));
    if ui.is_rect_visible(rect) {
        let step = std::f32::consts::TAU / 12.0;
        let phase = ui.input(|i| (i.time / ACTIVITY_POLL.as_secs_f64()).floor() % 12.0) as f32 * step;
        let points = (0..9)
            .map(|i| rect.center() + egui::Vec2::angled(phase + i as f32 * step) * 5.0)
            .collect();
        ui.painter().line(points, egui::Stroke::new(1.5, ui.visuals().strong_text_color()));
    }
    response
}

#[cfg(target_os = "linux")]
mod folder_picker {
    use std::cell::Cell;
    use std::sync::Once;

    struct PickerLog;

    thread_local! {
        static FAILED: Cell<bool> = const { Cell::new(false) };
    }

    impl log::Log for PickerLog {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            // rfd 0.18.0 reports its final picker error here. Portal errors
            // are logged by submodules and can be followed by a Zenity dialog.
            metadata.level() == log::Level::Error && metadata.target() == "rfd::backend::xdg_desktop_portal"
        }

        fn log(&self, record: &log::Record<'_>) {
            if self.enabled(record.metadata()) {
                FAILED.set(true);
            }
        }

        fn flush(&self) {}
    }

    pub(super) fn pick(kind: super::OpenKind, picker: rfd::FileDialog) -> (Option<std::path::PathBuf>, bool) {
        static INIT: Once = Once::new();
        INIT.call_once(|| {
            if log::set_logger(&PickerLog).is_ok() {
                log::set_max_level(log::LevelFilter::Error);
            }
        });
        FAILED.set(false);
        let path = kind.pick(picker);
        (path, FAILED.get())
    }
}

// -------------------------------------------------------------- widgets

/// Draws the editor. Returns a char index when the user Ctrl/Cmd+clicked a symbol.
#[allow(clippy::too_many_arguments)]
fn editor(
    ui: &mut egui::Ui,
    doc: &mut Doc,
    settings: &Settings,
    inline: Option<String>,
    diags: &[(usize, usize, usize, usize, Color32, String)],
    find_marks: &[std::ops::Range<usize>],
    pane: u8,
    diff_marks: Option<LiveDiffMarks<'_>>,
    global_marks: &[std::ops::Range<usize>],
    highlights: &[editor::highlights::Highlight],
) -> EditorOut {
    let id = ui.make_persistent_id(("editor", doc.id, pane));
    if doc.focus_pane == Some(pane) {
        doc.focus_pane = None;
        ui.memory_mut(|memory| memory.request_focus(id));
    }
    // A pending selection from elsewhere (search hit, go to definition): char range.
    // The main pane (0) takes it, so a file open in both panes jumps once.
    // The live diff's working-copy pane (3) is the only one shown while it is active; the split
    // (1) draws a file the main editor doesn't show, or its own view of the same one.
    if (pane == 0 || pane == 1 || pane == 3)
        && let Some((a, b)) = doc.goto.take()
    {
        let ix = doc.ed.index(&doc.text, doc.version);
        let (a, b) = (ix.char_to_byte(&doc.text, a), ix.char_to_byte(&doc.text, b));
        doc.ed.select(a..b);
        if !std::mem::take(&mut doc.goto_keeps_focus) {
            ui.memory_mut(|m| m.request_focus(id));
        }
    }
    let palette = settings.themes.active(ui.visuals().dark_mode);
    let opts = editor::Options {
        palette,
        lang: &doc.lang,
        highlight: doc.text.len() <= HIGHLIGHT_LIMIT,
        whitespace: settings.show_whitespace,
        current_line: settings.highlight_line,
        selection_matches: settings.highlight_selection,
        indent: &doc.indent,
        comment: doc.comment,
        // Comparisons keep the room for the text: only the editable working copy has one.
        minimap: settings.minimap && !(pane == 3 && doc.read_only),
        bracket_colors: settings.bracket_colors,
        sticky_scroll: settings.sticky_scroll && pane != 3,
        sticky_control_flow: settings.sticky_control_flow,
        sticky_line: settings.header_lines,
        wrap: settings.word_wrap,
        sticky_shown: settings.sticky_shown,
        navigation_menu: pane != 3,
        read_only: doc.read_only,
    };
    // Diagnostics: (line, char col) pairs to byte ranges.
    let squiggles: Vec<(std::ops::Range<usize>, Color32)> = {
        let ix = doc.ed.index(&doc.text, doc.version);
        let text = &doc.text;
        let at = |line: usize, col: usize| {
            if line >= ix.lines() {
                return text.len();
            }
            let r = ix.line_range(text, line);
            r.start + text[r.clone()].char_indices().nth(col).map_or(r.len(), |(i, _)| i)
        };
        diags
            .iter()
            .map(|(l0, c0, l1, c1, color, _)| (at(*l0, *c0)..at(*l1, *c1), *color))
            .collect()
    };
    let dark = ui.visuals().dark_mode;
    let gutter_marks: Vec<(usize, Color32, bool)> = doc
        .markers
        .lines(doc.version)
        .iter()
        .filter(|_| pane != 3)
        .map(|&(l, c)| (l, gutter::color(c, dark), c == gutter::Change::Deleted))
        .collect();
    let decorations = diff_marks.unwrap_or(LiveDiffMarks {
        line_bg: &[],
        gutter: &gutter_marks,
        button: None,
        skip: &[],
        char_bg: &[],
    });
    let semantic = if opts.highlight && settings.semantic_highlighting {
        doc.lsp.align(&doc.text, doc.version);
        doc.lsp.token_lines()
    } else {
        &[]
    };
    let extras = editor::Extras {
        inline: inline.as_deref(),
        squiggles: &squiggles,
        marks: find_marks,
        global_marks,
        gutter: decorations.gutter,
        gutter_button: decorations.button,
        line_bg: decorations.line_bg,
        symbol_marks: doc.lsp.marks_for(doc.version),
        semantic,
        highlights,
        skip: decorations.skip,
        char_bg: decorations.char_bg,
    };
    let before = doc.version;
    let out = editor::show(ui, id, &mut doc.ed, &mut doc.text, &mut doc.version, &mut doc.hl, &opts, &extras);
    if doc.version != before {
        doc.edited_at = Some(Instant::now());
    }
    // Mirror the primary selection as char indices for the rest of the app.
    let p = doc.ed.primary();
    let ix = doc.ed.index(&doc.text, doc.version);
    doc.cursor = ix.byte_to_char(&doc.text, p.head);
    doc.anchor = ix.byte_to_char(&doc.text, p.anchor);
    // A diagnostic under the resting pointer is shown in the hover tooltip.
    let hover = out.hover.map(|(b, pos)| {
        let message = squiggles
            .iter()
            .zip(diags)
            .filter(|((r, _), _)| r.start <= b && b <= r.end.max(r.start + 1))
            .map(|(_, d)| d.5.clone())
            .collect::<Vec<_>>()
            .join("\n");
        (b, pos, (!message.is_empty()).then_some(message))
    });
    EditorOut {
        gutter_click: out.gutter_click.map(|(line, deleted, rect)| (line, deleted, rect, id)),
        goto: out.goto.map(|b| ix.byte_to_char(&doc.text, b)),
        context_command: out.context_command,
        hover,
        caret: out.caret_rect,
        changed: out.changed,
        focused: out.focused,
        top_line: out.top_line,
    }
}

/// The read-only viewer for very large files: line numbers, find, go to line.
/// The read-only viewer of a very large file. Returns a Ctrl/Cmd+click: (line text, char index).
fn large_view(ui: &mut egui::Ui, v: &mut crate::large::Viewer) -> Option<(String, usize)> {
    let ctx = ui.ctx().clone();
    if let Some(rx) = &v.find_rx
        && let Ok(found) = rx.try_recv()
    {
        v.matches = found;
        v.find_rx = None;
        v.current = 0;
        if let Some(&l) = v.matches.first() {
            v.scroll_to = Some(l);
        }
    }
    let lines = v.index.lines();
    ui.horizontal(|ui| {
        let size = v.size as f64 / (1024.0 * 1024.0);
        if v.index.done() {
            ui.weak(format!("Read-only · {size:.0} MB · {lines} lines"));
        } else {
            let pct = v.index.scanned() as f64 * 100.0 / v.size.max(1) as f64;
            ui.spinner();
            ui.weak(format!("Read-only · {size:.0} MB · indexing {pct:.0}% ({lines} lines so far)"));
            ctx.request_repaint_after(Duration::from_millis(200));
        }
        ui.separator();
        let r = ui.add(egui::TextEdit::singleline(&mut v.query).hint_text("Find").desired_width(180.0));
        // Ctrl+F: here, with the selection (on one line) as the query.
        if std::mem::take(&mut v.focus_find) {
            if let Some(text) = v.selected_text().filter(|t| !t.contains('\n')) {
                v.query = text;
                v.start_find(&ctx);
            }
            tab_field::focus_all(&ctx, r.id, &v.query);
        }
        if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
            v.start_find(&ctx);
        }
        if v.find_rx.is_some() {
            let pct = v.find_progress.load(std::sync::atomic::Ordering::Relaxed) as f64 * 100.0 / v.size.max(1) as f64;
            ui.weak(format!("searching {pct:.0}%"));
            ctx.request_repaint_after(Duration::from_millis(200));
        } else if !v.matches.is_empty() {
            ui.weak(format!("{} of {}", v.current + 1, v.matches.len()));
            if icon_button(ui, ic::ARROW_UP).clicked() {
                v.current = (v.current + v.matches.len() - 1) % v.matches.len();
                v.scroll_to = Some(v.matches[v.current]);
            }
            if icon_button(ui, ic::ARROW_DOWN).clicked() {
                v.current = (v.current + 1) % v.matches.len();
                v.scroll_to = Some(v.matches[v.current]);
            }
        } else if !v.query.is_empty() && v.error.is_none() {
            ui.weak("no results");
        }
        if let Some(e) = &v.error {
            ui.colored_label(ui.visuals().error_fg_color, e);
        }
        ui.separator();
        let r = ui.add(
            egui::TextEdit::singleline(&mut v.goto_line)
                .hint_text("Go to line")
                .desired_width(90.0),
        );
        if r.lost_focus()
            && ui.input(|i| i.key_pressed(Key::Enter))
            && let Ok(n) = v.goto_line.trim().parse::<usize>()
        {
            v.scroll_to = Some(n.saturating_sub(1).min(lines.saturating_sub(1)));
        }
    });
    ui.separator();
    let font = fonts::editor_font(ui.style());
    let row_h = ui.fonts_mut(|f| f.row_height(&font));
    let digits = lines.to_string().len().max(4);
    let current = v.matches.get(v.current).copied();
    let mut area = egui::ScrollArea::both().id_salt(("large", &v.path)).auto_shrink([false, false]);
    if let Some(l) = v.scroll_to.take() {
        // A few lines of context above the target.
        area = area.vertical_scroll_offset(l.saturating_sub(3) as f32 * row_h);
    }
    // Lines: selectable (drag, Shift+click, double-click a word; Ctrl/Cmd+C copies) and
    // Ctrl/Cmd+click goes to the definition of the word.
    let focus_id = ui.make_persistent_id(("large-selection", &v.path));
    let (pressed, down, pointer, mods, double) = ui.input(|i| {
        (
            i.pointer.primary_pressed(),
            i.pointer.primary_down(),
            i.pointer.interact_pos(),
            i.modifiers,
            i.pointer.button_double_clicked(egui::PointerButton::Primary),
        )
    });
    let sel_color = ui.visuals().selection.bg_fill.gamma_multiply(0.6);
    let gutter_w = ui.fonts_mut(|f| f.glyph_width(&font, '0')) * (digits as f32 + 2.0);
    let mut goto = None;
    let mut sel = v.sel;
    let out = area.show_rows(ui, row_h, lines, |ui, range| {
        v.request(range.clone(), &ctx);
        let min_w = ui.available_width();
        for l in range {
            let text = v.line(l).unwrap_or("");
            let galley = ui.fonts_mut(|f| f.layout_no_wrap(text.to_owned(), font.clone(), ui.visuals().text_color()));
            let (rect, _) = ui.allocate_exact_size(
                egui::vec2(min_w.max(gutter_w + galley.size().x + 20.0), row_h),
                egui::Sense::hover(),
            );
            if current == Some(l) {
                ui.painter().rect_filled(rect, 2.0, ui.visuals().warn_fg_color.gamma_multiply(0.15));
            }
            ui.painter().text(
                rect.left_top(),
                egui::Align2::LEFT_TOP,
                format!("{:>digits$}  ", l + 1),
                font.clone(),
                ui.visuals().weak_text_color(),
            );
            let origin = egui::pos2(rect.left() + gutter_w, rect.top());
            let char_at = |p: egui::Pos2| galley.cursor_from_pos(p - origin).index.0;
            if let Some(p) = pointer.filter(|p| rect.contains(*p) && ui.is_rect_visible(rect)) {
                let at = (l, char_at(p));
                if pressed {
                    ui.memory_mut(|m| m.request_focus(focus_id));
                    if mods.command {
                        goto = Some((text.to_owned(), at.1));
                        sel = None;
                    } else if mods.shift
                        && let Some((anchor, _)) = sel
                    {
                        sel = Some((anchor, at));
                    } else {
                        sel = Some((at, at));
                    }
                } else if double {
                    let chars: Vec<char> = text.chars().collect();
                    let word = |c: &char| c.is_alphanumeric() || *c == '_';
                    let start = (0..at.1.min(chars.len()))
                        .rev()
                        .take_while(|&i| word(&chars[i]))
                        .last()
                        .unwrap_or(at.1);
                    let end = (at.1..chars.len()).take_while(|&i| word(&chars[i])).last().map_or(at.1, |i| i + 1);
                    sel = Some(((l, start), (l, end)));
                } else if down && let Some((anchor, _)) = sel {
                    sel = Some((anchor, at));
                }
            }
            if let Some((a, b)) = sel {
                let (start, end) = if a <= b { (a, b) } else { (b, a) };
                if (start.0..=end.0).contains(&l) && start != end {
                    let len = text.chars().count();
                    let from = if l == start.0 { start.1.min(len) } else { 0 };
                    let to = if l == end.0 { end.1.min(len) } else { len };
                    let x = |c: usize| galley.pos_from_cursor(egui::text::CCursor::new(c)).min.x;
                    let x1 = x(to) + if l < end.0 { 6.0 } else { 0.0 };
                    let band = egui::Rect::from_x_y_ranges(origin.x + x(from)..=origin.x + x1, rect.y_range());
                    ui.painter().rect_filled(band, 0.0, sel_color);
                }
            }
            ui.painter().galley(origin, galley, ui.visuals().text_color());
        }
    });
    if pressed && pointer.is_some_and(|p| !out.inner_rect.contains(p)) {
        sel = None; // a click elsewhere drops the selection
    }
    v.sel = sel;
    if ui.memory(|m| m.focused() == Some(focus_id))
        && ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Copy)))
        && let Some(text) = v.selected_text()
    {
        ui.ctx().copy_text(text);
    }
    goto
}

/// What the editor reports back to the app each frame.
pub(super) struct EditorOut {
    gutter_click: Option<gutter::Click>,
    /// Cmd/Ctrl+click: go to the definition at this char index.
    goto: Option<usize>,
    context_command: Option<Command>,
    /// Pointer resting at (byte, screen pos), with any diagnostic messages there.
    hover: Option<(usize, egui::Pos2, Option<String>)>,
    caret: Option<egui::Rect>,
    changed: bool,
    focused: bool,
    /// First visible line (fractional), for syncing two panes.
    top_line: f32,
}

/// The language key for a path: its extension, or the file name (Makefile, Dockerfile, …).
/// `Dockerfile.dev` / `Containerfile.prod` count as Dockerfiles, `CMakeLists.txt` as CMake.
fn language_of(path: &Path) -> String {
    let name = path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
    if name.eq_ignore_ascii_case("CMakeLists.txt") {
        return "CMakeLists.txt".to_string();
    }
    if let Some(kind) = ["Dockerfile", "Containerfile"]
        .into_iter()
        .find(|k| name.starts_with(&format!("{k}.")))
    {
        return kind.to_string();
    }
    path.extension()
        .or_else(|| path.file_name())
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn activity_button(ui: &mut egui::Ui, icon: &str, on: bool) -> egui::Response {
    let color = if on {
        ui.visuals().strong_text_color()
    } else {
        ui.visuals().weak_text_color()
    };
    ui.add(
        egui::Button::new(RichText::new(icon).size(22.0).color(color))
            .frame(false)
            .min_size(egui::vec2(36.0, 36.0)),
    )
}

impl App {
    /// Copies `relative/path:line` (or `path:first-last` for a selection over several lines)
    /// of the caret in the active file.
    fn copy_line_reference(&mut self) {
        let root = self.root.clone();
        let Some(Tab::File(doc)) = self.tabs.get_mut(self.active) else {
            self.message = "Open a file to copy a line reference".into();
            return;
        };
        let path = root
            .as_deref()
            .and_then(|root| workspace::relative_path(root, &doc.path))
            .unwrap_or_else(|| doc.path.to_string_lossy().into_owned());
        let len = doc.text.len();
        let range = doc.ed.primary().range();
        let range = range.start.min(len)..range.end.min(len);
        let index = doc.ed.index(&doc.text, doc.version);
        let lines = crate::file_history::selected_lines(range.clone(), |byte| index.line_of_byte(byte))
            .unwrap_or_else(|| (index.line_of_byte(range.start) + 1)..=(index.line_of_byte(range.start) + 1));
        let text = line_reference(&path, lines);
        self.ctx.copy_text(text.clone());
        self.message = format!("Copied {text}");
    }
}

/// `path:line`, or `path:first-last` for several lines (1-based).
fn line_reference(path: &str, lines: std::ops::RangeInclusive<usize>) -> String {
    if lines.start() == lines.end() {
        format!("{path}:{}", lines.start())
    } else {
        format!("{path}:{}-{}", lines.start(), lines.end())
    }
}

/// A selectable list row showing a path, left-aligned; a path too long for the row
/// loses the middle of its folders, so its start and the whole file name stay visible.
fn path_row(ui: &mut egui::Ui, path: &str, selected: bool, height: f32) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(ui.available_width(), height), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let visuals = ui.style().interact_selectable(&response, selected);
        if selected || response.hovered() {
            ui.painter().rect_filled(rect, visuals.corner_radius, visuals.weak_bg_fill);
        }
        let pad = ui.spacing().button_padding.x;
        let font = egui::TextStyle::Button.resolve(ui.style());
        let shown = elide_path_middle(ui, path, &font, rect.width() - 2.0 * pad);
        let painter = ui.painter_at(rect);
        painter.text(
            rect.left_center() + egui::vec2(pad, 0.0),
            egui::Align2::LEFT_CENTER,
            &shown,
            font,
            visuals.text_color(),
        );
        if shown != path {
            return response.on_hover_text(path);
        }
    }
    response
}

/// `path` if it fits in `width`, else its start + "…" + its end, keeping the whole file
/// name (after the last `/` or `\`) and as much of the start as fits. A file name too long
/// by itself loses its own middle, so its start and its extension stay visible.
fn elide_path_middle(ui: &egui::Ui, path: &str, font: &egui::FontId, width: f32) -> String {
    let fits = |text: &str| ui.fonts_mut(|f| f.layout_no_wrap(text.to_owned(), font.clone(), Color32::WHITE).size().x) <= width;
    if fits(path) {
        return path.to_owned();
    }
    let chars: Vec<char> = path.chars().collect();
    let name_start = chars.iter().rposition(|&c| c == '/' || c == '\\').unwrap_or(0);
    let with = |head: usize, tail: usize| -> String {
        chars[..head]
            .iter()
            .chain(std::iter::once(&'…'))
            .chain(&chars[chars.len() - tail..])
            .collect()
    };
    let name_len = chars.len() - name_start;
    if !fits(&with(0, name_len)) {
        let name = &chars[if name_start == 0 { 0 } else { name_start + 1 }..];
        let cut = |keep: usize| -> String {
            let tail = keep / 2;
            name[..keep - tail]
                .iter()
                .chain(std::iter::once(&'…'))
                .chain(&name[name.len() - tail..])
                .collect()
        };
        let (mut lo, mut hi) = (0, name.len().saturating_sub(1));
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            if fits(&cut(mid)) { lo = mid } else { hi = mid - 1 }
        }
        return cut(lo);
    }
    // The longest start that fits beside the whole file name.
    let (mut lo, mut hi) = (0, name_start);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if fits(&with(mid, name_len)) { lo = mid } else { hi = mid - 1 }
    }
    with(lo, name_len)
}

const SKIP_COMMENTS_TIP: &str = "Skip matches in comments (// and /* */ in C-like languages, # in Python and shell, ...)";

fn toggle(ui: &mut egui::Ui, on: &mut bool, label: &str, tip: &str) {
    let text = RichText::new(label).monospace().strong();
    if ui.selectable_label(*on, text).on_hover_text(tip).clicked() {
        *on = !*on;
    }
}

fn icon_button(ui: &mut egui::Ui, icon: &str) -> egui::Response {
    ui.add(egui::Button::new(RichText::new(icon).size(15.0)).frame(false))
}

fn badge(ui: &egui::Ui, rect: egui::Rect, n: usize, color_window: bool) {
    let text = if n > 99 { "99+".to_string() } else { n.to_string() };
    let center = rect.right_bottom() - egui::vec2(8.0, 8.0);
    ui.painter().circle_filled(center, 8.0, ui.visuals().selection.bg_fill);
    ui.painter().text(
        center,
        egui::Align2::CENTER_CENTER,
        text,
        egui::FontId::proportional(10.0),
        if color_window {
            ui.visuals().selection.stroke.color
        } else {
            Color32::WHITE
        },
    );
}

enum TabMenu {
    Close(usize),
    Pin(usize),
    CloseOthers(usize),
    CloseRight(usize),
    CloseAll,
    Copy(String),
    Format(usize),
    Split(usize),
    /// Back to the bottom panel.
    MoveTerminal(u64),
    History(PathBuf),
    SelectForCompare(PathBuf),
    Compare(PathBuf),
    Reveal(PathBuf),
}

/// (added, removed) text colors.
fn diff_colors(dark: bool) -> (Color32, Color32) {
    if dark {
        (Color32::from_rgb(0x8b, 0xd5, 0x8b), Color32::from_rgb(0xf0, 0x80, 0x80))
    } else {
        (Color32::from_rgb(0x1a, 0x7f, 0x37), Color32::from_rgb(0xcf, 0x22, 0x2e))
    }
}

/// Two synchronized panes: old file on the left, new on the right.
/// Previous / next change, "change N of M" (side by side only) and the +/− counts,
/// for a diff tab's toolbar and the history's commit view.
/// The "Changes only" switch of a comparison's toolbar (only the changes and the lines
/// around them, or the whole file).
fn changes_only_switch(ui: &mut egui::Ui, changes_only: &mut bool) {
    ui.checkbox(changes_only, "Changes only").on_hover_text(format!(
        "Hide unchanged lines more than {} lines away from a change",
        crate::diff::CONTEXT
    ));
}

/// Share of the width the left side of a side-by-side comparison takes (all comparisons
/// share it, and it is kept across restarts).
fn diff_split(ui: &egui::Ui) -> f32 {
    ui.data_mut(|d| *d.get_persisted_mut_or(egui::Id::unique("diff-split"), 0.5))
}

/// Half the width of the strip around the divider that can be dragged.
const SPLIT_GRAB: f32 = 4.0;

/// The divider between the two sides at `x`, spanning `ys`: dragging it moves it within
/// `across` (the width both sides share), a double click centers it. True while held or hovered.
fn split_handle(ui: &egui::Ui, salt: impl std::hash::Hash + std::fmt::Debug, x: f32, ys: egui::Rangef, across: egui::Rangef) -> bool {
    let rect = egui::Rect::from_x_y_ranges(x - SPLIT_GRAB..=x + SPLIT_GRAB, ys);
    let resp = ui.interact(
        rect,
        egui::Id::unique("diff-split-handle").with(salt),
        egui::Sense::click_and_drag(),
    );
    let active = resp.hovered() || resp.dragged();
    if active {
        ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
    }
    let set = |ratio: f32| ui.data_mut(|d| d.insert_persisted(egui::Id::unique("diff-split"), ratio.clamp(0.1, 0.9)));
    if resp.double_clicked() {
        set(0.5);
    } else if resp.dragged()
        && let Some(p) = resp.interact_pointer_pos()
        && across.span() > 0.0
    {
        set((p.x - across.min) / across.span());
    }
    active
}

enum RowAction {
    None,
    Open,
    Button(usize),
}

enum ChangeAction {
    OpenDiff(FileChange, bool),
    OpenFile(String),
    Stage(String),
    Unstage(String),
    Discard(FileChange),
    DiscardFolder(String),
    StageFolder(String, bool),
    ToggleFolder(String),
}

/// One row of the Changes view (list or folder tree), with indices into `Status`.
enum ChangeRow {
    Header {
        staged: bool,
    },
    Gap,
    Folder {
        staged: bool,
        depth: usize,
        path: String,
        label: String,
        files: usize,
        collapsed: bool,
    },
    File {
        staged: bool,
        depth: usize,
        index: usize,
        show_dir: bool,
    },
}

impl ChangeRow {
    fn staged(&self) -> bool {
        match self {
            Self::Header { staged } | Self::Folder { staged, .. } | Self::File { staged, .. } => *staged,
            Self::Gap => false,
        }
    }
}

fn collapse_key(staged: bool, path: &str) -> String {
    format!("{}{path}", if staged { "S:" } else { "U:" })
}

/// A folder path for display: the home folder as `~`, long paths cut from the left
/// ("…/projects/app") so the folder name next to it stays readable.
fn short_path(path: &Path) -> String {
    const MAX: usize = 40;
    let home = dirs::home_dir();
    let text = match home.as_deref().and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Some(rest) => format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display()),
        None => path.display().to_string(),
    };
    let chars = text.chars().count();
    if chars <= MAX {
        return text;
    }
    let tail: String = text.chars().skip(chars - MAX).collect();
    // Start at a separator so no folder name is cut in half.
    let tail = tail.find(['/', '\\']).map_or(tail.as_str(), |i| &tail[i..]);
    format!("…{tail}")
}

/// Whether `path` is inside the repo-relative folder `folder`.
fn in_folder(path: &str, folder: &str) -> bool {
    path.strip_prefix(folder).is_some_and(|rest| rest.starts_with('/'))
}

/// The visible rows of both sections, as a flat list or a folder tree.
fn change_rows(status: &Status, has_index: bool, as_tree: bool, collapsed: &HashSet<String>) -> Vec<ChangeRow> {
    let mut rows = Vec::new();
    let sections: &[(bool, &[FileChange])] = if has_index {
        &[(true, &status.staged), (false, &status.unstaged)]
    } else {
        &[(false, &status.unstaged)]
    };
    for (i, (staged, items)) in sections.iter().enumerate() {
        if i > 0 {
            rows.push(ChangeRow::Gap);
        }
        rows.push(ChangeRow::Header { staged: *staged });
        if !as_tree {
            rows.extend((0..items.len()).map(|index| ChangeRow::File {
                staged: *staged,
                depth: 0,
                index,
                show_dir: true,
            }));
            continue;
        }
        let prefix = if *staged { "S:" } else { "U:" };
        let section_collapsed: HashSet<String> = collapsed
            .iter()
            .filter_map(|k| k.strip_prefix(prefix).map(str::to_string))
            .collect();
        let paths: Vec<&str> = items.iter().map(|c| c.path.as_str()).collect();
        for row in crate::tree::layout(&paths, &section_collapsed) {
            rows.push(match row {
                crate::tree::Row::File { depth, index } => ChangeRow::File {
                    staged: *staged,
                    depth,
                    index,
                    show_dir: false,
                },
                crate::tree::Row::Folder {
                    depth,
                    path,
                    label,
                    files,
                    collapsed,
                } => ChangeRow::Folder {
                    staged: *staged,
                    depth,
                    path,
                    label,
                    files,
                    collapsed,
                },
            });
        }
    }
    rows
}

fn draw_change_row(ui: &mut egui::Ui, row: &ChangeRow, status: &Status, show_stage: bool, can_discard: bool) -> Option<ChangeAction> {
    match row {
        ChangeRow::File {
            staged,
            depth,
            index,
            show_dir,
        } => {
            let items = if *staged { &status.staged } else { &status.unstaged };
            let c = items.get(*index)?;
            const UNSTAGED_BUTTONS: &[(&str, &str)] = &[
                (ic::PLUS, "Stage"),
                (ic::ARROW_U_UP_LEFT, "Discard changes"),
                (ic::ARROW_SQUARE_OUT, "Open file"),
            ];
            let buttons = if *staged {
                if show_stage { &[(ic::MINUS, "Unstage")][..] } else { &[] }
            } else {
                &UNSTAGED_BUTTONS[usize::from(!show_stage)..]
            };
            match change_row(ui, c, buttons, *depth, *show_dir) {
                RowAction::Open => Some(ChangeAction::OpenDiff(c.clone(), *staged)),
                RowAction::Button(0) if *staged => Some(ChangeAction::Unstage(c.path.clone())),
                RowAction::Button(0) if show_stage => Some(ChangeAction::Stage(c.path.clone())),
                RowAction::Button(i) if i == usize::from(show_stage) => Some(ChangeAction::Discard(c.clone())),
                RowAction::Button(_) => Some(ChangeAction::OpenFile(c.path.clone())),
                _ => None,
            }
        }
        ChangeRow::Folder {
            staged,
            depth,
            path,
            label,
            files,
            collapsed,
        } => {
            let mut action = None;
            ui.add_space(*depth as f32 * 12.0);
            let (caret, folder) = if *collapsed {
                (ic::CARET_RIGHT, ic::FOLDER)
            } else {
                (ic::CARET_DOWN, ic::FOLDER_OPEN)
            };
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (icon, tip) = if *staged {
                    (ic::MINUS, "Unstage folder…")
                } else {
                    (ic::PLUS, "Stage folder…")
                };
                if show_stage && icon_button(ui, icon).on_hover_text(tip).clicked() {
                    action = Some(ChangeAction::StageFolder(path.clone(), !*staged));
                }
                if !*staged
                    && can_discard
                    && icon_button(ui, ic::ARROW_U_UP_LEFT)
                        .on_hover_text("Discard folder changes…")
                        .clicked()
                {
                    action = Some(ChangeAction::DiscardFolder(path.clone()));
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let text = format!("{caret} {folder} {label}");
                    if ui
                        .add(egui::Button::selectable(false, text).truncate())
                        .on_hover_text(path)
                        .clicked()
                    {
                        action = Some(ChangeAction::ToggleFolder(collapse_key(*staged, path)));
                    }
                    ui.weak(files.to_string());
                });
            });
            action
        }
        ChangeRow::Header { .. } | ChangeRow::Gap => None,
    }
}

fn change_row(ui: &mut egui::Ui, c: &FileChange, buttons: &[(&str, &str)], depth: usize, show_dir: bool) -> RowAction {
    let mut action = RowAction::None;
    ui.horizontal(|ui| {
        ui.add_space(depth as f32 * 12.0);
        ui.label(RichText::new(c.code.to_string()).monospace().color(status_color(c.code)));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            for (i, (icon, tip)) in buttons.iter().enumerate().rev() {
                if icon_button(ui, icon).on_hover_text(*tip).clicked() {
                    action = RowAction::Button(i);
                }
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                let dir = Path::new(&c.path).parent().map(|p| p.display().to_string()).unwrap_or_default();
                let r = ui
                    .add(egui::Button::selectable(false, file_name(&c.path)).truncate())
                    .on_hover_text(&c.path);
                if r.clicked() {
                    action = RowAction::Open;
                }
                if show_dir && !dir.is_empty() {
                    ui.add(egui::Label::new(RichText::new(dir).weak().small()).truncate());
                }
            });
        });
    });
    action
}

// --------------------------------------------------------------- helpers

fn status_color(code: char) -> Color32 {
    match code {
        'M' => Color32::from_rgb(0xe2, 0xb3, 0x40),
        'A' | '?' => Color32::from_rgb(0x73, 0xc9, 0x91),
        'D' => Color32::from_rgb(0xe0, 0x6c, 0x75),
        'R' | 'C' => Color32::from_rgb(0x56, 0xb6, 0xc2),
        'U' => Color32::from_rgb(0xff, 0x6b, 0x6b),
        _ => Color32::GRAY,
    }
}

fn file_name(p: &str) -> String {
    Path::new(p)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string())
}

fn dir_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

fn expand_home(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~") {
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
        if let Some(h) = home {
            return PathBuf::from(h).join(rest.trim_start_matches(['/', '\\']));
        }
    }
    PathBuf::from(p)
}

fn recent_file() -> Option<PathBuf> {
    Some(dirs::config_dir()?.join("edittr").join("recent-folders.txt"))
}

fn load_recent() -> Vec<PathBuf> {
    recent_file()
        .and_then(|f| std::fs::read_to_string(f).ok())
        .map(|s| {
            let mut list: Vec<PathBuf> = Vec::new();
            for path in s
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| workspace::plain_path(Path::new(l)))
            {
                if !list.contains(&path) {
                    list.push(path);
                }
            }
            list
        })
        .unwrap_or_default()
}

#[derive(Debug, PartialEq)]
enum FolderTarget {
    Here,
    NewWindow,
    /// Another folder is open in this window.
    Ask,
}

fn save_recent(list: &[PathBuf]) {
    // Neither the screenshot tour nor the tests may touch the user's recent list.
    if cfg!(test) || (cfg!(feature = "tour") && std::env::var_os("EDITTR_TOUR_OUT").is_some()) {
        return; // the screenshot tour must not touch the user's recent list
    }
    let Some(f) = recent_file() else { return };
    let _ = std::fs::create_dir_all(f.parent().unwrap());
    let text: String = list.iter().map(|p| format!("{}\n", p.display())).collect();
    let _ = std::fs::write(f, text);
}

#[derive(Clone)]
struct DiskText {
    text: String,
    crlf: bool,
    encoding: Encoding,
    raw_crlf: Option<Arc<str>>,
}

#[derive(Clone, Copy, PartialEq)]
enum DiskAction {
    Reload,
    Compare,
    KeepMine,
}

/// "Changed on disk" notice above the editor; returns the user's choice.
fn disk_changed_bar(ui: &mut egui::Ui, doc: &Doc) -> Option<DiskAction> {
    doc.disk.as_ref()?;
    let mut action = None;
    egui::Frame::new()
        .fill(ui.visuals().warn_fg_color.gamma_multiply(0.15))
        .inner_margin(egui::Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.colored_label(ui.visuals().warn_fg_color, ic::WARNING);
                let what = if doc.dirty() {
                    format!("{} changed on disk, and you have unsaved changes.", doc.name())
                } else {
                    format!("{} changed on disk.", doc.name())
                };
                ui.label(what);
                let reload = if doc.dirty() { "Reload (discard my changes)" } else { "Reload" };
                if ui
                    .button(reload)
                    .on_hover_text("Replace the editor text with the file on disk")
                    .clicked()
                {
                    action = Some(DiskAction::Reload);
                }
                if ui
                    .button("Compare")
                    .on_hover_text("Show the differences: on disk ↔ in the editor")
                    .clicked()
                {
                    action = Some(DiskAction::Compare);
                }
                if ui
                    .button("Keep mine")
                    .on_hover_text("Keep the editor text; saving will overwrite the file on disk")
                    .clicked()
                {
                    action = Some(DiskAction::KeepMine);
                }
            });
        });
    action
}

/// Unified diff from the disk version to the editor text, as `DiffTab` shows it.
fn disk_vs_editor(path: &Path, disk: &str, editor: &str, ignore_eol: bool) -> (String, bool) {
    // The whole file as context: the comparison shows both sides in full.
    let context = disk.lines().count().max(editor.lines().count());
    let hunks = crate::diff::unified_hunks(disk, editor, ignore_eol, context, str::to_owned);
    if hunks.is_empty() {
        return (hunks, disk != editor);
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut out = format!("diff --git a/{name} b/{name}\n--- a/{name} (on disk)\n+++ b/{name} (in the editor)\n");
    out.push_str(&hunks);
    (out, false)
}

fn read_doc_text(path: &Path) -> std::io::Result<Option<DiskText>> {
    file_open::read_disk_text(path, None)
}

fn read_dir_sorted(dir: &Path) -> DirEntries {
    let mut v: DirEntries = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(Result::ok)
                .filter(|e| e.file_name() != ".git" && e.file_name() != ".svn")
                .filter(|e| !(dir.file_name().is_some_and(|name| name == ".cache") && e.file_name() == "clangd"))
                .map(|e| {
                    let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
                    (e.path(), is_dir)
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.file_name().cmp(&b.0.file_name())));
    v
}

fn background<T: Send + 'static>(ctx: &egui::Context, work: impl FnOnce() -> T + Send + 'static) -> Receiver<T> {
    let (tx, rx) = channel();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let _ = tx.send(work());
        drop(tx);
        ctx.request_repaint();
    });
    rx
}

fn receive<T>(rx: &mut Option<Receiver<T>>) -> Option<T> {
    match rx.as_ref()?.try_recv() {
        Ok(value) => {
            *rx = None;
            Some(value)
        }
        Err(TryRecvError::Disconnected) => {
            *rx = None;
            None
        }
        Err(TryRecvError::Empty) => None,
    }
}

/// Root-relative files from version control (tracked and untracked, excluding ignored
/// paths) or a directory walk that skips common build dirs.
fn project_files(root: &Path, vcs: Option<Vcs>, ignored: &[String]) -> Vec<String> {
    project_files_for_search(root, vcs, ignored).0
}

/// Return whether the fallback directory walk omitted files beyond its limit.
fn project_files_for_search(root: &Path, vcs: Option<Vcs>, ignored: &[String]) -> (Vec<String>, bool) {
    if let Some(mut files) = vcs::list_files(root, vcs) {
        files.retain(|rel| !workspace::is_ignored(rel, ignored) && !crate::clangd::is_index_path(Path::new(rel)));
        (files, false)
    } else {
        let mut files = walk_files(root, 50_001, ignored);
        let limited = files.len() > 50_000;
        files.truncate(50_000);
        (files, limited)
    }
}

/// [`project_files`] and the gitignored ones: files such as `.env` are often the ones people go
/// looking for.
fn all_project_files(root: &Path, vcs: Option<Vcs>, ignored: &[String]) -> Vec<String> {
    let mut files = project_files(root, vcs, ignored);
    if vcs == Some(Vcs::Git) {
        files.extend(
            crate::git::list_ignored_files(root)
                .into_iter()
                .filter(|rel| !workspace::is_ignored(rel, ignored) && !crate::clangd::is_index_path(Path::new(rel))),
        );
    }
    files
}

fn walk_files(root: &Path, limit: usize, ignored: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for (p, is_dir) in read_dir_sorted(&dir) {
            let Some(rel) = workspace::relative_path(root, &p) else { continue };
            if workspace::is_ignored(&rel, ignored) {
                continue;
            }
            if is_dir {
                let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                if !IGNORED_DIRS.contains(&name.as_str()) {
                    stack.push(p);
                }
            } else {
                out.push(rel);
                if out.len() >= limit {
                    return out;
                }
            }
        }
    }
    out
}

/// Fuzzy subsequence score of `q` in `text` (greedy, from the left): contiguous runs
/// and matches in the file name (from `name_start`) score higher. `None` if no match.
/// Works on bytes: `q` is UTF-8 too, so a byte subsequence is a char subsequence.
fn subsequence_score(text: &[u8], q: &[u8], name_start: usize) -> Option<i32> {
    let (mut qi, mut score, mut prev) = (0, 0, usize::MAX - 1);
    for (i, &b) in text.iter().enumerate() {
        if b == q[qi] {
            score += if i == prev + 1 { 5 } else { 1 };
            if i >= name_start {
                score += 3;
            }
            prev = i;
            qi += 1;
            if qi == q.len() {
                return Some(score);
            }
        }
    }
    None
}

/// Files listed by "Go to file". The list draws only its visible rows, so this just bounds
/// the sorting: a low limit hides long file names, which rank below shorter ones.
const QUICK_OPEN_LIMIT: usize = 10_000;

/// Indices of the best `limit` matches of `query` (case-insensitive) among `lower`
/// (lowercased paths), best first. Closer matches always win: the exact file name,
/// then a path ending in the query, a file name starting with it, a file name or path
/// containing it, and last any subsequence (preferring ones within the file name).
/// With `Some(recent_count)`, the first paths are ordered most recent first.
/// An empty query shows only those paths. Their bonus favors them within a match tier.
fn fuzzy_filter(lower: &[String], query: &str, limit: usize, recent_count: Option<usize>) -> Vec<usize> {
    // Keep the largest bonus below the score step for one extra
    // character in a prefix or substring match's file name.
    fuzzy_filter_with_bonus(lower, query, limit, recent_count, 128)
}

/// [`fuzzy_filter`] where the most recent entry scores `recent_bonus` more, the next one 2 less, ...
fn fuzzy_filter_with_bonus(lower: &[String], query: &str, limit: usize, recent_count: Option<usize>, recent_bonus: i64) -> Vec<usize> {
    let q_str: String = query.to_lowercase().chars().filter(|c| !c.is_whitespace()).collect();
    let q = q_str.as_bytes();
    if q.is_empty() {
        return (0..recent_count.unwrap_or(lower.len()).min(limit)).collect();
    }
    let recent_count = recent_count.unwrap_or(0);
    let has_slash = q_str.contains('/');
    let mut scored: Vec<(u8, i64, usize)> = lower
        .iter()
        .enumerate()
        .filter_map(|(idx, f)| {
            // Cheapest test first: most paths don't match at all.
            let path_score = subsequence_score(f.as_bytes(), q, usize::MAX)?;
            let name_start = f.rfind('/').map_or(0, |i| i + 1);
            let name = &f[name_start..];
            let (len, name_len) = (f.len() as i64, name.len() as i64);
            let ends_at_boundary = f.ends_with(q_str.as_str())
                && (f.len() == q_str.len() || q_str.starts_with('/') || f.as_bytes()[f.len() - q_str.len() - 1] == b'/');
            let (tier, sub) = if name == q_str {
                (7, -len)
            } else if has_slash && ends_at_boundary {
                (6, -len)
            } else if name.starts_with(q_str.as_str()) {
                (5, -(name_len * 4096 + len))
            } else if let Some(pos) = name.find(q_str.as_str()) {
                // `else.rtc` in `something.else.rtc` starts a word: how far in doesn't matter.
                let starts_word = !q[0].is_ascii_alphanumeric()
                    || name
                        .match_indices(q_str.as_str())
                        .any(|(i, _)| i > 0 && matches!(name.as_bytes()[i - 1], b'.' | b'_' | b'-' | b' '));
                let pos = if starts_word { 0 } else { pos as i64 };
                (4, -(pos * 65_536 + name_len * 256 + len))
            } else if let Some(pos) = f.find(q_str.as_str()) {
                (3, -((len - pos as i64) * 4096 + len))
            } else if let Some(score) = subsequence_score(name.as_bytes(), q, 0) {
                (2, i64::from(score) * 4096 - name_len * 16 - len)
            } else {
                // Rescore with the file-name bonus only for the paths that matched.
                let score = subsequence_score(f.as_bytes(), q, name_start).unwrap_or(path_score);
                (1, i64::from(score) * 4096 - len)
            };
            let bonus = if idx < recent_count { recent_bonus - 2 * idx as i64 } else { 0 };
            Some((tier, sub + bonus, idx))
        })
        .collect();
    let key = |&(tier, sub, idx): &(u8, i64, usize)| (std::cmp::Reverse(tier), std::cmp::Reverse(sub), idx);
    if scored.len() > limit {
        scored.select_nth_unstable_by_key(limit, key);
        scored.truncate(limit);
    }
    scored.sort_unstable_by_key(key);
    scored.into_iter().map(|(.., idx)| idx).collect()
}

#[cfg(test)]
mod tests {
    use super::{Color32, egui, elide_path_middle, language_name, line_reference};

    #[test]
    fn line_references() {
        assert_eq!(line_reference("src/main.c", 345..=345), "src/main.c:345");
        assert_eq!(line_reference("src/main.c", 10..=12), "src/main.c:10-12");
    }

    #[test]
    fn long_paths_lose_their_middle_not_their_file_name() {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            let font = egui::TextStyle::Button.resolve(ui.style());
            let width = |t: &str| ui.fonts_mut(|f| f.layout_no_wrap(t.to_owned(), font.clone(), Color32::WHITE).size().x);
            let path = "src/some/very/deeply/nested/folder/structure/component/widget_file.rs";
            assert_eq!(elide_path_middle(ui, path, &font, 10_000.0), path);
            let room = width("src/some/…/widget_file.rs") + 1.0;
            let shown = elide_path_middle(ui, path, &font, room);
            assert!(shown.starts_with("src/some/") && shown.ends_with("…/widget_file.rs"), "{shown}");
            assert!(width(&shown) <= room);
            // A file name too long by itself keeps its start and its extension.
            let long = "cfg/something.else.component.subsystem.module.feature.variant.revision.target.final.rtc";
            let room = width("something.else.component.subsystem.module");
            let shown = elide_path_middle(ui, long, &font, room);
            assert!(
                shown.starts_with("something.") && shown.contains('…') && shown.ends_with(".rtc"),
                "{shown}"
            );
            assert!(width(&shown) <= room);
            // No room at all.
            assert_eq!(elide_path_middle(ui, path, &font, 0.0), "…");
        });
        output.textures_delta.clear();
    }

    #[test]
    fn fuzzy_filter_ranks_file_name_matches_first_and_is_fast() {
        use super::fuzzy_filter;
        let files: Vec<String> = ["src/app.rs", "docs/apples.md", "src/main.rs", "a/p/p.rs"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let m = fuzzy_filter(&files, "App", 10, None);
        assert_eq!(files[m[0]], "src/app.rs");
        assert_eq!(m.len(), 3);
        assert!(fuzzy_filter(&files, "zzz", 10, None).is_empty());
        assert_eq!(fuzzy_filter(&files, "", 2, None), [0, 1]);
        assert_eq!(fuzzy_filter(&files, "  ", 2, None), [0, 1]);

        // The closest match wins over longer names that also match.
        let files: Vec<String> = [
            "src/mainsjs.c",
            "test/main.c.test",
            "lib/domain.c",
            "very/deep/path/to/main.c",
            "src/main.c",
            "src/maintenance.c",
            "docs/main_c_notes.md",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let order: Vec<&str> = fuzzy_filter(&files, "main.c", 10, None)
            .into_iter()
            .map(|i| files[i].as_str())
            .collect();
        // main_c_notes.md has no "." before a "c", so it isn't a match at all.
        assert_eq!(
            order,
            [
                "src/main.c",
                "very/deep/path/to/main.c",
                "test/main.c.test",
                "lib/domain.c",
                "src/mainsjs.c",
                "src/maintenance.c"
            ]
        );
        // A folder in the query matches the path's end; partial names still work.
        assert_eq!(files[fuzzy_filter(&files, "to/main.c", 10, None)[0]], "very/deep/path/to/main.c");
        assert_eq!(files[fuzzy_filter(&files, "Main", 10, None)[0]], "src/main.c");
        assert_eq!(files[fuzzy_filter(&files, "mjs", 10, None)[0]], "src/mainsjs.c");

        let many: Vec<String> = (0..100_000).map(|i| format!("crates/module{}/src/file_{i}.rs", i % 97)).collect();
        let t = std::time::Instant::now();
        let m = fuzzy_filter(&many, "mod5file9", 200, None);
        assert_eq!(m.len(), 200);
        eprintln!("fuzzy_filter over 100k paths: {:?}", t.elapsed());
        let t = std::time::Instant::now();
        assert_eq!(
            fuzzy_filter(&many, "rs", super::QUICK_OPEN_LIMIT, None).len(),
            super::QUICK_OPEN_LIMIT
        );
        eprintln!("fuzzy_filter, every path matching: {:?}", t.elapsed());
    }

    #[test]
    fn fuzzy_filter_keeps_long_dotted_names_among_many_matches() {
        let long = "cfg/something.else.component.subsystem.module.feature.variant.revision.target.final.rtc";
        let mut files: Vec<String> = (0..1_000).map(|i| format!("cfg/part_{i}.rtc")).collect();
        files.push(long.to_owned());
        for query in ["rtc", ".rtc", "final.rtc", "something.else", "something rtc", "else.rtc"] {
            let m = super::fuzzy_filter(&files, query, super::QUICK_OPEN_LIMIT, Some(0));
            assert!(m.contains(&1_000), "{query}: {} matches without the long name", m.len());
        }
        // A later word of a long name beats the same letters inside another word.
        let files = ["a/xfinal.rtc", long].map(String::from);
        assert_eq!(super::fuzzy_filter(&files, "final.rtc", 10, Some(0)), [1, 0]);
    }

    #[test]
    fn fuzzy_filter_puts_an_exact_dotfile_name_first() {
        let lower: Vec<String> = ["config/template.env", "template.env", ".env"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(super::fuzzy_filter(&lower, ".env", 10, Some(0)).first(), Some(&2));
    }

    #[test]
    fn file_search_shows_one_kind_of_separator() {
        // A recent file as the system writes it, then one as git lists it.
        let recent = std::path::Path::new("src")
            .join("app")
            .join("Main.c")
            .to_string_lossy()
            .into_owned();
        let files = super::QuickOpenFiles::new(vec![recent, "src/app/other.c".into()]);
        assert_eq!(files.paths, ["src/app/Main.c", "src/app/other.c"]);
        assert_eq!(files.lower, ["src/app/main.c", "src/app/other.c"]);
        // On Windows `\` separates folders; elsewhere it belongs to the name.
        let typed = if cfg!(windows) { "src/a.c" } else { r"src\a.c" };
        assert_eq!(crate::workspace::with_slashes(r"src\a.c".into()), typed);
    }

    #[test]
    fn fuzzy_filter_empty_query_shows_only_recent_files_in_order() {
        let files = ["last.rs", "previous.rs", "older.rs", "unopened.rs"].map(String::from);
        assert!(super::fuzzy_filter(&files, "", 10, Some(0)).is_empty());
        assert_eq!(super::fuzzy_filter(&files, "", 10, Some(3)), [0, 1, 2]);
        assert_eq!(super::fuzzy_filter(&files, "  ", 2, Some(3)), [0, 1]);
    }

    #[test]
    fn fuzzy_filter_boosts_similar_recent_matches_without_displacing_stronger_matches() {
        let files = [
            "deep/app.rs",
            "lib/app.rs",
            "test/a_pp.rs",
            "main.rs",
            "app.rs",
            "src/app.rs",
            "app",
        ]
        .map(String::from);
        assert_eq!(super::fuzzy_filter(&files, "app", 10, Some(4)), [6, 0, 1, 4, 5, 2]);
        assert_eq!(super::fuzzy_filter(&files, "app", 3, Some(4)), [6, 0, 1]);
    }

    #[test]
    fn disk_vs_editor_diff_shows_both_sides() {
        let path = std::path::Path::new("/p/main.c");
        let (diff, only_line_endings) = super::disk_vs_editor(path, "a\r\nb\r\nc\r\n", "a\nB\nc\nd\n", true);
        assert!(!only_line_endings);
        assert!(diff.contains("(on disk)") && diff.contains("(in the editor)"));
        assert!(diff.contains("-b\r\n+B\n"));
        let sides = crate::diff::side_by_side(&diff);
        let kinds: Vec<_> = sides.rows.iter().map(|row| row.kind).collect();
        use crate::diff::Kind::*;
        assert_eq!(kinds, [Same, Changed, Same, Added]);
        assert_eq!(super::disk_vs_editor(path, "a\r\n", "a\n", true), (String::new(), true));
        assert!(!super::disk_vs_editor(path, "a\r\n", "a\n", false).0.is_empty());
        assert!(
            super::disk_vs_editor(path, "a\r\n", "a", true)
                .0
                .contains("No newline at end of file")
        );
    }

    #[test]
    fn short_paths_keep_the_end() {
        use super::short_path;
        let home = dirs::home_dir().unwrap();
        assert_eq!(short_path(&home.join("code")), format!("~{}code", std::path::MAIN_SEPARATOR));
        let long = std::path::Path::new("/very/long/path/to/some/deeply/nested/projects/folder/here");
        let s = short_path(long);
        assert!(s.starts_with("…/") && s.ends_with("/folder/here") && s.chars().count() <= 41, "{s}");
    }

    #[test]
    fn folder_membership_is_by_whole_path_components() {
        use super::in_folder;
        assert!(in_folder("src/ui/a.rs", "src"));
        assert!(in_folder("src/ui/a.rs", "src/ui"));
        assert!(!in_folder("src2/a.rs", "src"));
        assert!(!in_folder("src", "src"));
    }

    #[test]
    fn language_names_for_extensions() {
        for (ext, name) in [
            ("rs", "Rust"),
            ("h", "C"),
            ("hpp", "C++"),
            ("mts", "TypeScript"),
            ("tsx", "TypeScript React"),
            ("jsx", "JavaScript React"),
            ("yml", "YAML"),
            ("zsh", "Shell"),
            ("can", "CAPL"),
            ("", "Plain Text"),
            ("unknown", "Plain Text"),
        ] {
            assert_eq!(language_name(ext), name, "extension {ext:?}");
        }
    }
}

#[cfg(test)]
mod row_cache_tests {
    use super::*;

    #[test]
    fn explorer_reveals_an_offscreen_file_without_drawing_the_whole_tree() {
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
        let root = PathBuf::from("root");
        app.tree
            .insert(root.clone(), (0..5000).map(|i| (root.join(format!("target-{i}")), false)).collect());
        let draw = |app: &mut App| {
            let mut frame = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320., 400.))),
                    ..Default::default()
                },
                |ui| app.explorer_list(ui, &root, &mut None),
            );
            frame.textures_delta.clear();
            frame
                .shapes
                .into_iter()
                .filter_map(|shape| match shape.shape {
                    egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let first = draw(&mut app);
        assert!(!first.is_empty() && first.len() < 40);
        let rows = app.explorer_rows.as_ref().unwrap().rows.as_ptr();
        app.explorer_scroll_to = Some(root.join("target-4800"));
        let next = draw(&mut app);
        assert!(next.iter().any(|s| s.contains("target-4800")));
        assert!(app.explorer_scroll_to.is_none());
        assert_eq!(app.explorer_rows.as_ref().unwrap().rows.as_ptr(), rows);
        drop(app);
        worker.join().unwrap();
    }

    #[test]
    #[ignore = "release benchmark"]
    fn benchmark_explorer_rows() {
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
        let root = PathBuf::from("benchmark-root");
        app.root = Some(root.clone());
        app.tree.insert(
            root.clone(),
            (0..100_000).map(|i| (root.join(format!("file-{i:06}")), false)).collect(),
        );
        let mut start = std::time::Instant::now();
        for frame_no in 0..101 {
            if frame_no == 1 {
                eprintln!("Explorer initial layout: {:?}", start.elapsed());
                start = Instant::now();
            }
            let mut frame = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320., 800.))),
                    ..Default::default()
                },
                |ui| app.explorer(ui),
            );
            frame.textures_delta.clear();
        }
        eprintln!("Explorer: 100 frames, 100000 rows: {:?}", start.elapsed());
        assert_eq!(app.explorer_rows.as_ref().unwrap().rows.len(), 100_000);
        drop(app);
        worker.join().unwrap();
    }

    #[test]
    fn flattened_rows_follow_expansion_and_request_missing_directories() {
        let root = PathBuf::from("root");
        let dir = root.join("dir");
        let file = dir.join("file");
        let mut tree = HashMap::new();
        tree.insert(root.clone(), vec![(dir.clone(), true)]);
        let mut expanded = session::FolderSet::default();
        let mut requested = HashSet::new();
        let mut rows = Vec::new();
        flatten_explorer_rows(&root, &tree, &expanded, &mut rows, &mut requested, &HashSet::new());
        assert_eq!(rows, vec![(dir.clone(), true, 0)]);
        expanded.insert(dir.clone());
        rows.clear();
        flatten_explorer_rows(&root, &tree, &expanded, &mut rows, &mut requested, &HashSet::new());
        assert!(requested.contains(&dir));
        tree.insert(dir.clone(), vec![(file.clone(), false)]);
        rows.clear();
        flatten_explorer_rows(&root, &tree, &expanded, &mut rows, &mut HashSet::new(), &HashSet::new());
        assert_eq!(rows, vec![(dir, true, 0), (file, false, 1)]);
    }
    fn search_test_file(n: usize) -> FileHits {
        FileHits {
            rel: String::new(),
            truncated: false,
            hits: (0..n)
                .map(|_| search::Hit {
                    line: 0,
                    cols: 0..0,
                    snippet: String::new(),
                    highlight: 0..0,
                })
                .collect(),
        }
    }

    #[test]
    fn search_rows_follow_appends_and_collapse() {
        let mut st = SearchState::default();
        st.append_result(search_test_file(2));
        st.collapsed.insert(0);
        st.rows_dirty = true;
        st.append_result(search_test_file(1));
        st.refresh_rows();
        assert_eq!(st.rows, [SearchRow::File(0), SearchRow::File(1), SearchRow::Hit(1, 0)]);
        st.collapsed.clear();
        st.rows_dirty = true;
        st.refresh_rows();
        assert_eq!(
            st.rows,
            [
                SearchRow::File(0),
                SearchRow::Hit(0, 0),
                SearchRow::Hit(0, 1),
                SearchRow::File(1),
                SearchRow::Hit(1, 0)
            ]
        );
        st.append_result(search_test_file(1));
        assert_eq!(st.rows.last(), Some(&SearchRow::Hit(2, 0)));
    }

    #[test]
    #[ignore = "release performance benchmark"]
    fn benchmark_search_rows() {
        use std::time::Instant;
        let mut st = SearchState::default();
        for _ in 0..200 {
            st.append_result(search_test_file(100));
        }
        let start = Instant::now();
        for _ in 0..100 {
            let mut rows = Vec::with_capacity(st.total + st.results.len());
            for (fi, f) in st.results.iter().enumerate() {
                rows.push(SearchRow::File(fi));
                rows.extend((0..f.hits.len()).map(|hi| SearchRow::Hit(fi, hi)));
            }
            std::hint::black_box(rows);
        }
        let old = start.elapsed();
        let start = Instant::now();
        for _ in 0..100 {
            st.refresh_rows();
            std::hint::black_box(&st.rows);
        }
        eprintln!("100 frames: rebuild {:?}, cached {:?}", old, start.elapsed());
    }
}
