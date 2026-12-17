//! Per-window crash snapshots. A held lock prevents another window from claiming live work.
use super::*;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io;

#[derive(Clone, Serialize, Deserialize)]
struct Buffer {
    name: String,
    text: String,
    crlf: bool,
    encoding: Encoding,
}

struct Pending {
    path: PathBuf,
    _lock: File,
    buffers: Vec<Buffer>,
}

pub(super) struct Recovery {
    path: PathBuf,
    _lock: File,
    pending: Vec<Pending>,
    backups: Vec<Pending>,
    signature: Vec<(u64, u64, bool, bool)>,
    changed: Option<Instant>,
    first_changed: Option<Instant>,
    write_failed: bool,
    writing: Option<std::thread::JoinHandle<io::Result<()>>>,
}

fn lock(path: &Path, create: bool) -> io::Result<File> {
    let file = OpenOptions::new().read(true).write(true).create_new(create).open(path)?;
    file.try_lock()?;
    Ok(file)
}

impl Pending {
    fn remove(self) {
        let _ = fs::remove_file(self.path.with_extension("json"));
        let _ = fs::remove_file(self.path);
    }
}

impl Recovery {
    pub(super) fn start() -> Option<Self> {
        if cfg!(test) || !crate::session::enabled() {
            return None;
        }
        let dir = dirs::config_dir()?.join("edittr/recovery");
        Self::in_dir(&dir).ok()
    }

    fn in_dir(dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        let mut pending = Vec::new();
        for entry in fs::read_dir(dir)?.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("lock") {
                continue;
            }
            let Ok(guard) = lock(&path, false) else { continue };
            let data = path.with_extension("json");
            if let Ok(bytes) = fs::read(&data)
                && let Ok(buffers) = serde_json::from_slice::<Vec<Buffer>>(&bytes)
                && !buffers.is_empty()
            {
                pending.push(Pending {
                    path,
                    _lock: guard,
                    buffers,
                });
            }
        }
        let (path, guard) = loop {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = dir.join(format!("{}-{nonce}.lock", std::process::id()));
            match lock(&path, true) {
                Ok(guard) => break (path, guard),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        };
        Ok(Self {
            path,
            _lock: guard,
            pending,
            backups: Vec::new(),
            signature: Vec::new(),
            changed: None,
            first_changed: None,
            write_failed: false,
            writing: None,
        })
    }

    fn tick(&mut self, tabs: &[Tab], ctx: &egui::Context) {
        if self.writing.as_ref().is_some_and(|job| job.is_finished()) {
            let result = self
                .writing
                .take()
                .unwrap()
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("recovery writer panicked")));
            self.write_failed = result.is_err();
            if result.is_ok() {
                for item in self.backups.drain(..) {
                    item.remove();
                }
            } else {
                self.changed = Some(Instant::now());
                self.first_changed = self.changed;
            }
        }
        let signature: Vec<_> = tabs
            .iter()
            .filter_map(|tab| match tab {
                Tab::File(doc) if doc.dirty() => Some((doc.id, doc.version, doc.crlf, doc.untitled)),
                _ => None,
            })
            .collect();
        if signature != self.signature {
            self.signature = signature;
            self.changed = Some(Instant::now());
            self.first_changed.get_or_insert_with(Instant::now);
        }
        if self.writing.is_some() {
            ctx.request_repaint_after(Duration::from_millis(250));
            return;
        }
        if let Some(changed) = self.changed {
            let delay = Duration::from_secs(1);
            let deadline = (changed + delay).min(self.first_changed.unwrap_or(changed) + Duration::from_secs(5));
            if Instant::now() < deadline {
                ctx.request_repaint_after(deadline.saturating_duration_since(Instant::now()));
                return;
            }
            let buffers: Vec<_> = tabs
                .iter()
                .filter_map(|tab| match tab {
                    Tab::File(doc) if doc.dirty() => Some(Buffer {
                        name: doc.path.display().to_string(),
                        text: doc.text.clone(),
                        crlf: doc.crlf,
                        encoding: doc.encoding,
                    }),
                    _ => None,
                })
                .collect();
            let data = self.path.with_extension("json");
            self.changed = None;
            self.first_changed = None;
            self.writing = Some(std::thread::spawn(move || {
                if buffers.is_empty() {
                    match fs::remove_file(&data) {
                        Ok(()) => Ok(()),
                        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                        Err(e) => Err(e),
                    }
                } else {
                    serde_json::to_string(&buffers)
                        .map_err(io::Error::other)
                        .and_then(|json| crate::workspace::write_config(&data, &json))
                }
            }));
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    pub(super) fn finish(&mut self) {
        if let Some(job) = self.writing.take() {
            let _ = job.join();
        }
        for item in self.backups.drain(..) {
            item.remove();
        }
        let _ = fs::remove_file(self.path.with_extension("json"));
        let _ = fs::remove_file(&self.path);
    }
}

impl App {
    fn restore_buffer(&mut self, buffer: Buffer) {
        let base = Path::new(&buffer.name).file_name().unwrap_or_default().to_string_lossy();
        let mut path = PathBuf::from(format!("Recovered - {base}"));
        let mut n = 1;
        while self.tabs.iter().any(|tab| matches!(tab, Tab::File(d) if d.path == path)) {
            n += 1;
            path = PathBuf::from(format!("Recovered {n} - {base}"));
        }
        self.add_file_tab(&path, String::new(), buffer.crlf, buffer.encoding);
        if let Some(Tab::File(doc)) = self.tabs.last_mut() {
            doc.untitled = true;
            doc.recovered = true;
            doc.text = buffer.text;
            doc.version += 1;
        }
        self.split_focused = false;
        self.active = self.tabs.len() - 1;
    }

    pub(super) fn recovery_ui(&mut self, ctx: &egui::Context) {
        let Some(recovery) = &mut self.recovery else { return };
        let failed = recovery.write_failed;
        recovery.tick(&self.tabs, ctx);
        if recovery.write_failed && !failed {
            self.message = "Could not update crash recovery. Save your work to disk.".into();
        }
        if recovery.pending.is_empty() {
            return;
        }
        let count: usize = recovery.pending.iter().map(|p| p.buffers.len()).sum();
        let mut choice = None;
        egui::Window::new("Recover unsaved work")
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.set_width(400.0);
                ui.label(format!("Unsaved files from an interrupted session ({count})"));
                egui::ScrollArea::vertical().max_height(160.0).show(ui, |ui| {
                    for buffer in recovery.pending.iter().flat_map(|p| &p.buffers) {
                        ui.label(&buffer.name);
                    }
                });
                ui.label("Restore opens a new copy of each file. Choose where to save it when you're ready.");
                ui.horizontal(|ui| {
                    if ui.add_enabled(recovery.writing.is_none(), egui::Button::new("Restore")).clicked() {
                        choice = Some(true);
                    }
                    if ui.button("Discard").clicked() {
                        choice = Some(false);
                    }
                });
            });
        if let Some(restore) = choice {
            let pending = std::mem::take(&mut self.recovery.as_mut().unwrap().pending);
            for mut item in pending {
                if restore {
                    for buffer in item.buffers.drain(..) {
                        self.restore_buffer(buffer);
                    }
                    self.recovery.as_mut().unwrap().backups.push(item);
                } else {
                    let _ = fs::remove_file(item.path.with_extension("json"));
                    let _ = fs::remove_file(item.path);
                }
            }
            if restore {
                let recovery = self.recovery.as_mut().unwrap();
                recovery.first_changed = Some(Instant::now() - Duration::from_secs(5));
                recovery.tick(&self.tabs, ctx);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> PathBuf {
        std::env::temp_dir().join(format!(
            "edittr-recovery-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[test]
    fn snapshots_restore_empty_edits_as_unsaved_copies() {
        let dir = dir();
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
        let path = dir.join("work.txt");
        let mut recovery = Recovery::in_dir(&dir).unwrap();
        fs::write(&path, "original").unwrap();
        app.add_file_tab(&path, "original".into(), true, Encoding::Utf16Le);
        let Tab::File(doc) = &mut app.tabs[0] else { panic!() };
        doc.text.clear();
        doc.version += 1;
        recovery.first_changed = Some(Instant::now() - Duration::from_secs(6));
        recovery.tick(&app.tabs, &ctx);
        recovery.writing.take().unwrap().join().unwrap().unwrap();
        recovery._lock.unlock().unwrap();
        drop(recovery);
        let mut next = Recovery::in_dir(&dir).unwrap();
        app.restore_buffer(next.pending[0].buffers.pop().unwrap());
        let Tab::File(copy) = &app.tabs[1] else { panic!() };
        assert!(copy.dirty() && copy.untitled && copy.text.is_empty() && copy.crlf);
        assert_eq!(copy.encoding, Encoding::Utf16Le);
        assert_eq!(fs::read_to_string(path).unwrap(), "original");
        next.finish();
        drop((app, next));
        worker.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn live_windows_are_not_claimed_and_crashed_snapshots_are() {
        let dir = dir();
        let first = Recovery::in_dir(&dir).unwrap();
        let path = first.path.clone();
        let buffers = vec![Buffer {
            name: "Untitled-1".into(),
            text: "unsaved".into(),
            crlf: false,
            encoding: Encoding::Utf8,
        }];
        fs::write(path.with_extension("json"), serde_json::to_vec(&buffers).unwrap()).unwrap();
        let mut second = Recovery::in_dir(&dir).unwrap();
        assert!(second.pending.is_empty());
        first._lock.unlock().unwrap();
        drop(first);
        let mut third = Recovery::in_dir(&dir).unwrap();
        assert_eq!(third.pending.len(), 1);
        assert_eq!(third.pending[0].buffers[0].text, "unsaved");
        let mut fourth = Recovery::in_dir(&dir).unwrap();
        assert!(fourth.pending.is_empty());
        second.finish();
        third.finish();
        fourth.finish();
        drop((second, third, fourth));
        let _ = fs::remove_dir_all(dir);
    }
}
