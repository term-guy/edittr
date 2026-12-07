use std::collections::HashSet;
use std::ffi::OsString;
use std::io;
use std::path::{Component, MAIN_SEPARATOR, Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use eframe::egui;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(crate) fn enabled() -> bool {
    !(cfg!(feature = "tour") && std::env::var_os("EDITTR_TOUR_OUT").is_some())
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Side {
    Explorer,
    Changes,
    Search,
    Problems,
    Notes,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Sidebar {
    pub side: Side,
    pub open: bool,
    pub width: f32,
}

impl Default for Sidebar {
    fn default() -> Self {
        Self {
            side: Side::Explorer,
            open: true,
            width: 260.0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct FileTab {
    pub path: OsString,
    pub cursor: usize,
    pub anchor: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct WorkspaceLayout {
    pub tabs: Vec<FileTab>,
    pub active: Option<OsString>,
    pub sidebar: Sidebar,
}

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SidebarUi {
    pub explorer_expanded: Vec<String>,
    pub changes_collapsed: HashSet<String>,
    /// Older sessions infer visibility from the saved include and exclude filters.
    pub search_filters_shown: Option<bool>,
    pub search_replace_shown: bool,
}

const MAX_EXPANDED_FOLDERS: usize = 2000;

impl SidebarUi {
    pub(crate) fn capture_expanded(root: &Path, expanded: &HashSet<PathBuf>) -> Vec<String> {
        let mut relative: Vec<_> = expanded
            .iter()
            .filter_map(|path| path.strip_prefix(root).ok()?.to_str())
            .filter(|path| !path.is_empty())
            .collect();
        // Keep parents ahead of their descendants when the saved list is capped.
        relative.sort_unstable();
        relative.truncate(MAX_EXPANDED_FOLDERS);
        relative.into_iter().map(|path| path.replace(MAIN_SEPARATOR, "/")).collect()
    }

    /// Called by the workspace loader, off the UI thread.
    pub(crate) fn restore_expanded(&self, root: &Path) -> HashSet<PathBuf> {
        self.explorer_expanded
            .iter()
            .take(MAX_EXPANDED_FOLDERS)
            .filter_map(|relative| {
                let path = Path::new(relative);
                if relative.is_empty()
                    || (cfg!(windows) && relative.contains('\\'))
                    || !path.components().all(|component| matches!(component, Component::Normal(_)))
                {
                    return None;
                }
                let path = root.join(path);
                path.is_dir().then_some(path)
            })
            .collect()
    }
}

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Workspace {
    #[serde(flatten)]
    pub layout: WorkspaceLayout,
    #[serde(default)]
    pub sidebar_ui: SidebarUi,
    #[serde(default)]
    pub recent_files: Vec<OsString>,
}

impl Workspace {
    pub(crate) fn load(root: Option<&Path>) -> Self {
        read(&workspace_filename(root)).unwrap_or_default()
    }
}

pub(crate) const MAX_RECENT_FILES: usize = 50;

pub(crate) fn is_relative_file_path(path: &Path) -> bool {
    !path.as_os_str().is_empty() && path.components().all(|component| matches!(component, Component::Normal(_)))
}

/// Validate saved paths off the UI thread, including symlinks that now lead outside the project.
pub(crate) fn validate_recent_files(root: &Path, paths: &mut Vec<OsString>) {
    if paths.is_empty() {
        return;
    }
    let Ok(root) = crate::workspace::canonical(root) else {
        paths.clear();
        return;
    };
    paths.truncate(MAX_RECENT_FILES);
    let mut seen = HashSet::new();
    paths.retain(|path| {
        let relative = Path::new(path);
        is_relative_file_path(relative)
            && crate::workspace::canonical(&root.join(relative)).is_ok_and(|path| path.starts_with(&root) && path.is_file())
            && seen.insert(relative.to_owned())
    });
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Geometry {
    position: Option<[f32; 2]>,
    inner_size: Option<[f32; 2]>,
}

impl Geometry {
    pub(crate) fn capture(&mut self, ctx: &egui::Context) {
        ctx.input(|input| {
            let viewport = input.viewport();
            if viewport.minimized == Some(true) {
                return;
            }
            if let Some(rect) = viewport.outer_rect.filter(|rect| rect.is_finite()) {
                self.position = Some([rect.min.x, rect.min.y]);
            }
            let size = viewport.inner_rect.unwrap_or_else(|| input.viewport_rect()).size();
            if size.is_finite() && size.x > 0.0 && size.y > 0.0 {
                self.inner_size = Some([size.x, size.y]);
            }
        });
    }

    pub(crate) fn apply(self, mut viewport: egui::ViewportBuilder) -> egui::ViewportBuilder {
        if let Some(size) = self.inner_size.filter(|size| size.iter().all(|v| v.is_finite() && *v > 0.0)) {
            viewport = viewport.with_inner_size(size);
        }
        if let Some(pos) = self.position.filter(|pos| pos.iter().all(|v| v.is_finite())) {
            viewport = viewport.with_position(pos);
        }
        viewport
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Window {
    pub root: Option<OsString>,
    pub geometry: Geometry,
}

impl Window {
    pub(crate) fn load() -> Self {
        if enabled() {
            read("window.json").unwrap_or_default()
        } else {
            Self::default()
        }
    }
}

pub(crate) struct Startup {
    pub root: Option<PathBuf>,
    pub file: Option<PathBuf>,
    pub restore: bool,
    pub window: Window,
}

impl Startup {
    pub(crate) fn new(arg: Option<PathBuf>, restore_previous: bool) -> Self {
        let window = Window::load();
        let (root, file, restore) = match arg {
            Some(p) if p.is_file() => (None, Some(crate::workspace::canonical(&p).unwrap_or(p)), true),
            Some(p) if p.is_dir() => (Some(crate::workspace::canonical(&p).unwrap_or(p)), None, true),
            Some(_) => (None, None, false),
            None if restore_previous && enabled() => (
                window
                    .root
                    .clone()
                    .map(|p| crate::workspace::plain_path(Path::new(&p)))
                    .filter(|path| path.is_dir()),
                None,
                true,
            ),
            None => (None, None, false),
        };
        Self {
            root,
            file,
            restore,
            window,
        }
    }
}

fn workspace_filename(root: Option<&Path>) -> String {
    match root {
        Some(root) => {
            let hash: String = Sha256::digest(root.as_os_str().as_encoded_bytes())
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            format!("{hash}.json")
        }
        None => "no-folder.json".into(),
    }
}

fn directory() -> Option<PathBuf> {
    Some(dirs::config_dir()?.join("edittr/sessions"))
}

fn read<T: serde::de::DeserializeOwned>(filename: &str) -> Option<T> {
    let path = directory()?.join(filename);
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

pub(crate) enum Update {
    Workspace(Option<PathBuf>, Workspace),
    Window(Window),
    SearchFilters(PathBuf, crate::workspace::SearchFilters),
}

impl Update {
    fn write(self, dir: &Path) -> io::Result<()> {
        let (filename, json) = match self {
            Self::Workspace(root, mut data) => {
                if let Some(root) = &root {
                    validate_recent_files(root, &mut data.recent_files);
                }
                (workspace_filename(root.as_deref()), serde_json::to_string(&data)?)
            }
            Self::Window(data) => ("window.json".into(), serde_json::to_string(&data)?),
            Self::SearchFilters(root, filters) => return crate::workspace::save_search_filters(&root, &filters),
        };
        crate::workspace::write_config(&dir.join(filename), &json)
    }
}

pub(crate) struct Writer {
    requests: Sender<Request>,
    pub errors: Receiver<io::Error>,
}

enum Request {
    Save(Update, egui::Context),
    Barrier(Sender<()>),
}

impl Writer {
    pub(crate) fn start() -> Option<(Self, JoinHandle<()>)> {
        let dir = directory().filter(|_| enabled())?;
        let (requests, queue) = channel::<Request>();
        let (report, errors) = channel();
        let worker = thread::spawn(move || {
            for request in queue {
                match request {
                    Request::Save(update, ctx) => {
                        if let Err(error) = update.write(&dir)
                            && report.send(error).is_ok()
                        {
                            ctx.request_repaint();
                        }
                    }
                    Request::Barrier(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
        Some((Self { requests, errors }, worker))
    }

    pub(crate) fn save(&self, update: Update, ctx: &egui::Context) {
        let _ = self.requests.send(Request::Save(update, ctx.clone()));
    }

    /// A restore may follow a write for the same workspace before it reaches disk.
    pub(crate) fn after_pending_writes(&self) -> Receiver<()> {
        let (done, ready) = channel();
        let _ = self.requests.send(Request::Barrier(done));
        ready
    }
}

const WRITE_INTERVAL: Duration = Duration::from_secs(2);

pub(crate) struct Debounce<T> {
    last_value: Option<T>,
    last_write: Option<Instant>,
}

impl<T: PartialEq> Debounce<T> {
    pub(crate) fn new(baseline: Option<T>) -> Self {
        Self {
            last_value: baseline,
            last_write: None,
        }
    }

    pub(crate) fn update(&mut self, value: T, now: Instant, flush: bool) -> Decision<'_, T> {
        if self.last_value.as_ref() == Some(&value) {
            return Decision::Unchanged;
        }
        if !flush
            && let Some(last) = self.last_write
            && let Some(remaining) = WRITE_INTERVAL.checked_sub(now.duration_since(last))
            && !remaining.is_zero()
        {
            return Decision::Wait(remaining);
        }
        self.last_value = Some(value);
        self.last_write = Some(now);
        Decision::Write(self.last_value.as_ref().unwrap())
    }
}

pub(crate) enum Decision<'a, T> {
    Unchanged,
    Wait(Duration),
    Write(&'a T),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_round_trip() {
        let first = FileTab {
            path: "project/main.rs".into(),
            cursor: 24,
            anchor: 17,
        };
        let second = FileTab {
            path: "project/lib.rs".into(),
            cursor: 6,
            anchor: 10,
        };
        let workspace = Workspace {
            layout: WorkspaceLayout {
                active: Some(first.path.clone()),
                tabs: vec![first, second],
                sidebar: Sidebar {
                    side: Side::Search,
                    open: false,
                    width: 324.0,
                },
            },
            sidebar_ui: SidebarUi {
                explorer_expanded: vec!["src".into(), "src/ui".into()],
                changes_collapsed: HashSet::from(["S:src".into(), "U:src/ui".into()]),
                search_filters_shown: Some(false),
                search_replace_shown: true,
            },
            recent_files: vec!["main.rs".into(), "lib.rs".into()],
        };
        let json = serde_json::to_string(&workspace).unwrap();
        assert_eq!(serde_json::from_str::<Workspace>(&json).unwrap(), workspace);
    }

    #[test]
    fn legacy_workspace_loads_with_sidebar_ui_defaults() {
        let json = r#"{"tabs":[],"active":null,"sidebar":{"side":"changes","open":true,"width":320.0}}"#;
        let workspace: Workspace = serde_json::from_str(json).unwrap();
        assert_eq!(workspace.layout.sidebar.side, Side::Changes);
        assert_eq!(workspace.sidebar_ui, SidebarUi::default());
        assert!(workspace.recent_files.is_empty());
    }

    #[test]
    fn recent_files_restore_keeps_existing_project_files_in_order() {
        let dir = std::env::temp_dir().join(format!("edittr-session-recent-{}", std::process::id()));
        let root = dir.join("project");
        std::fs::create_dir_all(&root).unwrap();
        for file in [root.join("last.rs"), root.join("previous.rs"), dir.join("outside.rs")] {
            std::fs::write(file, "").unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("outside.rs"), root.join("link.rs")).unwrap();
        let root = crate::workspace::canonical(&root).unwrap();
        let mut recent = ["last.rs", "missing.rs", "../outside.rs", "link.rs", "previous.rs", "last.rs"]
            .map(OsString::from)
            .to_vec();
        recent.push(root.join("last.rs").into_os_string());
        validate_recent_files(&root, &mut recent);
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(recent, ["last.rs", "previous.rs"]);
    }

    #[test]
    fn explorer_restore_keeps_only_existing_workspace_folders() {
        let root = std::env::temp_dir().join(format!("edittr-session-explorer-{}", std::process::id()));
        let nested = root.join("src/ui");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(root.join("src/main.rs"), "").unwrap();
        let vanished = root.join("removed");
        std::fs::create_dir(&vanished).unwrap();
        let ui = SidebarUi {
            explorer_expanded: SidebarUi::capture_expanded(
                &root,
                &HashSet::from([root.clone(), nested.clone(), vanished.clone(), root.join("src/main.rs")]),
            ),
            ..SidebarUi::default()
        };
        std::fs::remove_dir(&vanished).unwrap();
        let restored = ui.restore_expanded(&root);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(ui.explorer_expanded, ["removed", "src/main.rs", "src/ui"]);
        assert_eq!(restored, HashSet::from([nested]));
    }

    #[test]
    fn window_round_trip() {
        let window = Window {
            root: Some("project".into()),
            geometry: Geometry {
                position: Some([-90.0, 128.0]),
                inner_size: Some([1000.0, 700.0]),
            },
        };
        let json = serde_json::to_string(&window).unwrap();
        assert_eq!(serde_json::from_str::<Window>(&json).unwrap(), window);
    }

    #[test]
    fn saves_latest_change_at_interval_and_flushes_early_on_exit() {
        let start = Instant::now();
        let mut debounce = Debounce::new(None);
        assert!(matches!(debounce.update(1, start, false), Decision::Write(&1)));
        assert!(matches!(debounce.update(2, start, false), Decision::Wait(d) if d == WRITE_INTERVAL));
        assert!(matches!(debounce.update(3, start + WRITE_INTERVAL, false), Decision::Write(&3)));
        assert!(matches!(debounce.update(3, start + WRITE_INTERVAL, false), Decision::Unchanged));
        assert!(matches!(debounce.update(4, start + WRITE_INTERVAL, true), Decision::Write(&4)));
    }

    #[test]
    fn unchanged_baseline_and_reverted_changes_do_not_write() {
        let now = Instant::now();
        let mut debounce = Debounce::new(Some(0));
        assert!(matches!(debounce.update(0, now, true), Decision::Unchanged));
        assert!(matches!(debounce.update(1, now, false), Decision::Write(&1)));
        assert!(matches!(debounce.update(2, now, false), Decision::Wait(_)));
        assert!(matches!(debounce.update(1, now + WRITE_INTERVAL, false), Decision::Unchanged));
    }
}
