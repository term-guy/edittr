use super::*;

#[derive(Default)]
pub(super) enum Target {
    #[default]
    None,
    Caret(usize),
    Position(usize, symbols::Columns),
    Line(goto_line::LineTarget),
}

impl Target {
    fn select(self, tab: &mut Tab) {
        if let Tab::File(doc) = tab {
            match self {
                Self::None => {}
                Self::Caret(index) => doc.goto = Some((index, index)),
                Self::Position(line, cols) => doc.goto = Some(symbols::selection(&doc.text, line, cols)),
                Self::Line(target) => goto_line::select_target(doc, target),
            }
        }
    }
}

enum Opened {
    Text(DiskText),
    Large(u64),
    Hex(crate::hex::Source),
    Image,
}

pub(super) struct OpenJob {
    pub(super) path: PathBuf,
    target: Target,
    focus: bool,
    /// Show it in the split editor (it had the focus when the file was asked for).
    into_split: bool,
    /// Preview requested by Explorer or Go to Definition. See `App::soft_tab`.
    soft: bool,
    rx: Option<Receiver<Result<Opened, String>>>,
}

pub(super) struct ReopenJob {
    id: u64,
    version: u64,
    path: PathBuf,
    rx: Option<Receiver<std::io::Result<DiskText>>>,
}

fn is_text_sample(sample: &[u8], previous: Option<Encoding>) -> bool {
    Encoding::detect_bom(sample).is_some_and(Encoding::is_utf16)
        || previous.is_some_and(Encoding::is_unmarked_utf16)
        || !crate::hex::has_binary_controls(sample)
}

fn normalize(text: String, encoding: Encoding) -> DiskText {
    let crlf = text.contains("\r\n");
    DiskText {
        raw_crlf: crlf.then(|| Arc::from(text.as_str())),
        text: if crlf { text.replace("\r\n", "\n") } else { text },
        crlf,
        encoding,
    }
}

pub(super) fn read_disk_text(path: &Path, previous: Option<Encoding>) -> std::io::Result<Option<DiskText>> {
    let bytes = std::fs::read(path)?;
    if !is_text_sample(&bytes[..bytes.len().min(8000)], previous) {
        return Ok(None);
    }
    let (text, encoding) = Encoding::decode_auto(bytes, previous)?;
    Ok(Some(normalize(text, encoding)))
}

/// Whether `tab` shows the file at `path`.
pub(super) fn tab_is_file(tab: &Tab, path: &Path) -> bool {
    match tab {
        Tab::File(d) => d.path == path,
        Tab::Large(v) => v.path == path,
        Tab::Hex(v) => v.is_file(path),
        Tab::Image(v) => v.is_file(path),
        _ => false,
    }
}

/// Cover `area` with what dropping there does.
pub(super) fn drop_hint(ctx: &egui::Context, area: egui::Rect, text: &str) {
    let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("file-drop")));
    let visuals = ctx.global_style().visuals.clone();
    painter.rect_filled(area, 0.0, visuals.extreme_bg_color.gamma_multiply(0.75));
    painter.rect_stroke(
        area.shrink(6.0),
        8.0,
        egui::Stroke::new(2.0, visuals.selection.stroke.color),
        egui::StrokeKind::Inside,
    );
    painter.text(
        area.center(),
        egui::Align2::CENTER_CENTER,
        text,
        egui::FontId::proportional(20.0),
        visuals.strong_text_color(),
    );
}

impl App {
    /// A preview remains eligible for replacement until edited, pinned or explicitly opened.
    pub(super) fn settle_soft_tab(&mut self) {
        let Some(path) = &self.soft_tab else { return };
        let Some(i) = self.tabs.iter().position(|tab| tab_is_file(tab, path)) else {
            self.soft_tab = None;
            return;
        };
        if matches!(&self.tabs[i], Tab::File(d) if d.dirty()) {
            self.soft_tab = None;
        }
    }

    /// Files and folders dragged in from the system's file manager: a hint while they hover,
    /// then each dropped file opens in a tab and a dropped folder becomes the project. Dropped
    /// on the terminal, their paths are pasted there; so are those of dragged Explorer rows.
    /// `pointer` finds the pointer, which egui doesn't know during a drag from outside.
    pub(super) fn file_drops(&mut self, ctx: &egui::Context, pointer: impl FnOnce() -> Option<egui::Pos2>) {
        self.explorer_drops(ctx);
        let (hovering, dropped) = ctx.input(|i| {
            let paths: Vec<std::path::PathBuf> = i
                .raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .filter(|p| !p.as_os_str().is_empty())
                .collect();
            (!i.raw.hovered_files.is_empty(), paths)
        });
        if !hovering && dropped.is_empty() {
            return;
        }
        let terminal = self.terminals.drop_target(ctx, pointer());
        if hovering {
            match terminal {
                Some((_, area)) => drop_hint(ctx, area, "Drop to paste the path"),
                None => drop_hint(ctx, ctx.content_rect(), "Drop to open (a folder opens as the project)"),
            }
            // Moving the pointer doesn't wake the window during such a drag.
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
        if let Some((id, _)) = terminal {
            if !dropped.is_empty() {
                self.drop_in_terminal(id, &dropped);
                // The keyboard is still with the program the files come from.
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
            return;
        }
        let mut folder = None;
        for path in dropped {
            if path.is_dir() {
                folder.get_or_insert(path);
            } else if path.is_file() {
                self.open_file(&path);
            }
        }
        if let Some(dir) = folder {
            self.set_root(workspace::canonical(&dir).unwrap_or(dir));
        }
    }

    pub(super) fn open_file(&mut self, path: &Path) {
        self.open_with_target(path, Target::None);
    }

    pub(super) fn unfocus_pending_opens(&mut self) {
        for job in &mut self.open_jobs {
            job.focus = false;
        }
    }

    pub(super) fn open_with_target(&mut self, path: &Path, target: Target) {
        self.open_tab(path, target, false);
    }

    /// Opens `path` in a soft tab (unless it is open already): the next successful preview replaces it.
    pub(super) fn open_soft(&mut self, path: &Path, target: Target) {
        self.open_tab(path, target, true);
    }

    fn open_tab(&mut self, path: &Path, target: Target, soft: bool) {
        let path = workspace::plain_path(path);
        self.unfocus_pending_opens();
        if !soft && self.soft_tab.as_ref() == Some(&path) {
            self.soft_tab = None;
        }
        if let Some(i) = self.tabs.iter().position(|tab| tab_is_file(tab, &path)) {
            // The split had the focus: show the file there (in its own view if the main editor
            // shows it too).
            if self.split.is_some() && self.split_focused && matches!(self.tabs[i], Tab::File(_)) {
                self.show_in_split(i);
                let same = i == self.active;
                if same && let Tab::File(doc) = &mut self.tabs[i] {
                    doc.swap_view();
                }
                target.select(&mut self.tabs[i]);
                if same && let Tab::File(doc) = &mut self.tabs[i] {
                    doc.swap_view();
                }
                return;
            }
            self.activate_tab(i);
            target.select(&mut self.tabs[i]);
            return;
        }
        if self.search_replace.is_writing(&path) {
            self.message = "Wait for replacements to finish before opening this file".into();
            return;
        }
        if let Some(job) = self.open_jobs.iter_mut().find(|job| job.path == path) {
            job.focus = true;
            job.target = target;
            job.soft &= soft;
            job.into_split = self.split.is_some() && self.split_focused;
            return;
        }
        let requested = path.clone();
        let rx = background(&self.ctx, move || {
            let opened = || -> std::io::Result<Opened> {
                let source = crate::hex::Source::open(&requested)?;
                let size = source.size;
                let sample = source.read(0..8000)?;
                if super::image_view::is_image(&requested, &sample) {
                    Ok(Opened::Image)
                } else if size >= crate::large::THRESHOLD {
                    // The large-file viewer indexes UTF-8 by byte. Keep its existing binary check.
                    if crate::hex::is_binary(&sample) || Encoding::detect_bom(&sample).is_some_and(Encoding::is_utf16) {
                        Ok(Opened::Hex(source))
                    } else {
                        Ok(Opened::Large(size))
                    }
                } else if !is_text_sample(&sample, None) {
                    Ok(Opened::Hex(source))
                } else {
                    match read_doc_text(&requested)? {
                        Some(text) => Ok(Opened::Text(text)),
                        None => Ok(Opened::Hex(source)),
                    }
                }
            };
            opened().map_err(|err| format!("{}: {err}", requested.display()))
        });
        self.open_jobs.push(OpenJob {
            path,
            target,
            focus: true,
            into_split: self.split.is_some() && self.split_focused,
            soft,
            rx: Some(rx),
        });
    }

    pub(super) fn reopen_with_encoding(&mut self, index: usize, encoding: Encoding) {
        let Some(Tab::File(doc)) = self.tabs.get(index) else {
            return;
        };
        if doc.untitled {
            return;
        }
        if doc.dirty() {
            self.confirm = Some(Confirm::ReopenEncoding(doc.id, encoding, doc.name()));
        } else {
            self.start_reopen_with_encoding(doc.id, encoding);
        }
    }

    pub(super) fn start_reopen_with_encoding(&mut self, id: u64, encoding: Encoding) {
        let Some(doc) = self.tabs.iter().find_map(|tab| match tab {
            Tab::File(doc) if doc.id == id => Some(doc),
            _ => None,
        }) else {
            return;
        };
        if self.document_action_pending(|path| path == doc.path) || self.search_replace.is_writing(&doc.path) {
            self.message = "Wait for the file operation to finish before reopening".into();
            return;
        }
        let (version, path) = (doc.version, doc.path.clone());
        let source = path.clone();
        let rx = background(&self.ctx, move || {
            let bytes = std::fs::read(source)?;
            let encoding = encoding.for_reopen(&bytes);
            Ok(normalize(encoding.decode(&bytes)?, encoding))
        });
        self.reopen_jobs.retain(|job| job.id != id);
        self.reopen_jobs.push(ReopenJob {
            id,
            version,
            path,
            rx: Some(rx),
        });
    }

    fn poll_reopen_files(&mut self) {
        let jobs = std::mem::take(&mut self.reopen_jobs);
        for mut job in jobs {
            let result = receive(&mut job.rx);
            if job.rx.is_some() {
                self.reopen_jobs.push(job);
                continue;
            }
            let busy = self.document_action_pending(|path| path == job.path) || self.search_replace.is_writing(&job.path);
            let Some(doc) = self.document_mut(job.id).filter(|doc| doc.path == job.path) else {
                continue;
            };
            self.message = match result {
                Some(Ok(disk)) if !busy && doc.version == job.version => {
                    doc.reload(disk);
                    format!("Reopened {} with {}", job.path.display(), doc.encoding.label())
                }
                Some(Ok(_)) => format!("{} changed while reopening. Run the command again.", job.path.display()),
                Some(Err(err)) => format!("Reopen failed for {}: {err}", job.path.display()),
                None => format!("Reopen worker stopped for {}", job.path.display()),
            };
        }
    }

    pub(super) fn poll_open_files(&mut self) {
        self.poll_reopen_files();
        let mut jobs = std::mem::take(&mut self.open_jobs);
        for mut job in jobs.drain(..) {
            let result = receive(&mut job.rx);
            if job.rx.is_some() {
                self.open_jobs.push(job);
                continue;
            }
            if job.soft && !job.focus {
                continue;
            }
            let path = job.path;
            let soft = (job.soft && job.focus && !job.into_split).then(|| path.clone());
            if soft.is_some() && matches!(&result, Some(Ok(_))) {
                self.settle_soft_tab();
                if let Some(old) = self.soft_tab.take()
                    && let Some(i) = self.tabs.iter().position(|tab| tab_is_file(tab, &old))
                    && self.split != Some(i)
                    && !self.pinned_tabs.contains(&i)
                {
                    self.close_tab(i, false);
                }
            }
            let index = self.tabs.len();
            match result {
                Some(Ok(Opened::Text(text))) => {
                    if self.tabs.iter().any(|t| matches!(t, Tab::File(doc) if doc.path == path)) {
                        continue;
                    }
                    self.add_file_tab(&path, text.text, text.crlf, text.encoding);
                }
                Some(Ok(Opened::Large(size))) => {
                    let viewer = crate::large::Viewer::open(&path, size, &self.ctx);
                    self.tabs.push(Tab::Large(Box::new(viewer)));
                }
                Some(Ok(Opened::Image)) => {
                    self.tabs
                        .push(Tab::Image(Box::new(super::image_view::Viewer::open(path, &self.ctx))));
                }
                Some(Ok(Opened::Hex(source))) => {
                    self.tabs.push(Tab::Hex(Box::new(super::hex_view::Viewer::file(path, source))));
                }
                Some(Err(err)) => {
                    self.message = err;
                    continue;
                }
                None => continue,
            }
            job.target.select(&mut self.tabs[index]);
            if job.into_split && self.split.is_some() && job.focus && matches!(self.tabs[index], Tab::File(_)) {
                self.show_in_split(index);
                self.record_tab_recent(index);
            } else if job.focus {
                self.activate_tab(index);
                if soft.is_some() {
                    self.soft_tab = soft;
                }
            } else {
                self.record_tab_recent(index);
            }
        }
    }
}

pub(super) fn format_status(ui: &mut egui::Ui, doc: &Doc) -> Option<Command> {
    let mut command = None;
    ui.menu_button(RichText::new(if doc.crlf { "CRLF" } else { "LF" }).weak(), |ui| {
        for (crlf, label) in [(false, "LF"), (true, "CRLF")] {
            if ui.radio(doc.crlf == crlf, label).clicked() {
                command = Some(Command::ChangeLineEndings(crlf));
                ui.close();
            }
        }
    });
    ui.menu_button(RichText::new(doc.encoding.label()).weak(), |ui| {
        ui.add_enabled_ui(!doc.untitled, |ui| {
            ui.menu_button("Reopen with encoding", |ui| {
                for encoding in Encoding::ALL {
                    if ui.button(encoding.label()).clicked() {
                        command = Some(Command::ReopenWithEncoding(encoding));
                    }
                }
            });
        });
        ui.menu_button("Save with encoding", |ui| {
            for encoding in Encoding::ALL {
                if ui.button(encoding.label()).clicked() {
                    command = Some(Command::SaveWithEncoding(encoding));
                }
            }
        });
        if command.is_some() {
            ui.close();
        }
    });
    command
}
