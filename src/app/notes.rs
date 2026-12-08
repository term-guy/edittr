//! Notes: New note (a Markdown file in the notes folder, opened with its preview), images
//! pasted into Markdown files (saved in an `images` folder next to the file), and
//! "Copy for Jira" (rich text with the images embedded, Jira wiki markup as plain text).

use super::*;
use std::cell::RefCell;

const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp", "svg"];

/// Folder pasted images go to, next to the Markdown file.
const IMAGES_DIR: &str = "images";

thread_local! {
    /// Kept alive: on X11 the clipboard contents are served by this instance.
    static CLIPBOARD: RefCell<Option<arboard::Clipboard>> = const { RefCell::new(None) };
}

fn with_clipboard<T>(f: impl FnOnce(&mut arboard::Clipboard) -> Result<T, arboard::Error>) -> Result<T, String> {
    CLIPBOARD.with(|cell| {
        let mut cell = cell.borrow_mut();
        if cell.is_none() {
            *cell = Some(arboard::Clipboard::new().map_err(|err| err.to_string())?);
        }
        f(cell.as_mut().expect("created above")).map_err(|err| err.to_string())
    })
}

/// Put an image's pixels on the clipboard.
pub(super) fn copy_image(image: arboard::ImageData<'static>) -> Result<(), String> {
    with_clipboard(|c| c.set_image(image))
}

/// Put files on the clipboard, as a file manager copies them.
pub(super) fn copy_files(files: &[PathBuf]) -> Result<(), String> {
    with_clipboard(|c| c.set().file_list(files))
}

/// Local date and time: (year, month, day, hour, minute, second).
fn local_now() -> (i64, u32, u32, u32, u32, u32) {
    let utc = blame::now();
    let t = utc + blame::local_offset(utc);
    let (days, secs) = (t.div_euclid(86_400), t.rem_euclid(86_400));
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (
        year,
        month,
        day,
        (secs / 3600) as u32,
        (secs % 3600 / 60) as u32,
        (secs % 60) as u32,
    )
}

/// Reserve a new file `stem.ext` (or `stem-2.ext`, ...) in `dir` by creating it empty.
fn reserve(dir: &Path, stem: &str, ext: &str) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    for n in 1..10_000 {
        let name = if n == 1 {
            format!("{stem}.{ext}")
        } else {
            format!("{stem}-{n}.{ext}")
        };
        let path = dir.join(name);
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok(path),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "too many files with this name",
    ))
}

/// A file name safe in a Markdown link without escaping.
fn link_safe(stem: &str) -> String {
    let safe: String = stem
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    if safe.trim_matches('-').is_empty() { "image".into() } else { safe }
}

pub(super) fn is_markdown(doc: &Doc) -> bool {
    matches!(doc.ext().as_str(), "md" | "markdown")
}

fn is_image(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| IMAGE_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

fn image_link(file: &Path) -> String {
    let name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let alt = Path::new(&name)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    format!("![{alt}]({IMAGES_DIR}/{name})")
}

fn write_png(path: &Path, image: &egui::ColorImage) -> Result<(), String> {
    let [w, h] = image.size;
    let bytes: Vec<u8> = image.pixels.iter().flat_map(|c| c.to_srgba_unmultiplied()).collect();
    image::save_buffer(path, &bytes, w as u32, h as u32, image::ColorType::Rgba8).map_err(|err| err.to_string())
}

/// What was pasted: an image's pixels (a screenshot, an image copied from a browser) or an
/// image file copied in the file manager.
pub(super) enum Source {
    Pixels(Arc<egui::ColorImage>),
    File(PathBuf),
}

pub(super) struct PastedImage {
    source: Source,
    /// The file name without extension, as typed (the suggestion at first).
    name: String,
    ext: String,
    thumbnail: Option<egui::TextureHandle>,
}

/// Copy for Jira in steps: after the text (with the first image), each press copies the next image.
pub(super) struct JiraSteps {
    doc: u64,
    /// Editing the note starts over.
    version: u64,
    images: Vec<PathBuf>,
    /// Index of the next image to copy.
    next: usize,
}

impl JiraSteps {
    /// After copying the text with the first of `images`.
    pub(super) fn new(doc: u64, version: u64, images: Vec<PathBuf>) -> Self {
        Self {
            doc,
            version,
            images,
            next: 1,
        }
    }
}

/// An image of Copy for Jira's steps being decoded for the clipboard.
pub(super) struct JiraImage {
    n: usize,
    total: usize,
    rx: Option<Receiver<Result<arboard::ImageData<'static>, String>>>,
}

/// Pasted images waiting for their file names (the "Save pasted image" dialog).
/// The new note's title, asked for before it is created.
pub(super) struct NoteTitle {
    folder: PathBuf,
    title: String,
    /// The dated title used when none is typed.
    default: String,
    focused: bool,
}

/// A file name for a note titled `title`: characters that file systems refuse become `-`.
fn note_file_name(title: &str) -> String {
    let name: String = title
        .chars()
        .map(|c| if c.is_control() || "/\\:*?\"<>|".contains(c) { '-' } else { c })
        .collect();
    name.trim().trim_matches('.').trim().chars().take(120).collect()
}

pub(super) struct ImagePaste {
    doc: u64,
    dir: PathBuf,
    images: Vec<PastedImage>,
    error: Option<String>,
    focused: bool,
}

/// A name for a new file in `dir` from `base`: `base`, else `base-2`, ... (not on disk, not in `taken`).
fn unused_name(dir: &Path, base: &str, ext: &str, taken: &[String]) -> String {
    let base = link_safe(base);
    (1..10_000)
        .map(|n| if n == 1 { base.clone() } else { format!("{base}-{n}") })
        .find(|name| !taken.contains(name) && !dir.join(format!("{name}.{ext}")).exists())
        .unwrap_or(base)
}

/// The heading the caret is under, as a file name ("Login bug" -> "login-bug").
fn heading_slug(text: &str, caret: usize) -> Option<String> {
    // Up to the end of the caret's line: the caret may be on the heading itself.
    let caret = caret.min(text.len());
    let end = text[caret..].find('\n').map_or(text.len(), |n| caret + n);
    let before = &text[..end];
    let heading = before
        .lines()
        .rev()
        .find_map(|line| line.trim_start().strip_prefix('#').map(|h| h.trim_start_matches('#').trim()))
        .filter(|h| !h.is_empty())?;
    let mut slug = String::new();
    for c in heading.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() {
            slug.push(c);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
        if slug.chars().count() >= 40 {
            break;
        }
    }
    let slug = slug.trim_end_matches('-').to_owned();
    (!slug.is_empty()).then_some(slug)
}

/// Before the editor of a Markdown file reads its input: take out pasted images (a
/// screenshot, an image copied from a browser, image files copied in the file manager) so
/// the app can ask for their names; files already in the `images` folder are linked at once.
/// Returns a status message and the images to name.
pub(super) fn paste_images(ui: &egui::Ui, id: egui::Id, doc: &Doc) -> (Option<String>, Option<ImagePaste>) {
    if doc.read_only || !is_markdown(doc) || !ui.memory(|m| m.has_focus(id)) {
        return (None, None);
    }
    let pastes = ui.input(|i| {
        i.events
            .iter()
            .any(|e| matches!(e, egui::Event::Paste(_) | egui::Event::PasteImage(_)))
    });
    if !pastes {
        return (None, None);
    }
    let dir = doc.path.parent().unwrap_or(Path::new(".")).join(IMAGES_DIR);
    let mut sources = Vec::new();
    let mut events = ui.input(|i| i.events.clone());
    let mut changed = false;
    for event in &mut events {
        match event {
            egui::Event::PasteImage(image) => {
                sources.push(Source::Pixels(image.clone()));
                *event = egui::Event::Paste(String::new());
                changed = true;
            }
            egui::Event::Paste(_) => {
                // Files copied in the file manager paste as their names: take the image files.
                let files = with_clipboard(|c| c.get().file_list()).unwrap_or_default();
                let images: Vec<PathBuf> = files.into_iter().filter(|f| is_image(f) && f.is_file()).collect();
                if images.is_empty() {
                    continue;
                }
                changed = true;
                let mut links = Vec::new();
                for file in images {
                    let in_place = file
                        .parent()
                        .is_some_and(|p| workspace::plain_path(p) == workspace::plain_path(&dir));
                    if in_place && !doc.untitled {
                        links.push(image_link(&file));
                    } else {
                        sources.push(Source::File(file));
                    }
                }
                *event = egui::Event::Paste(links.join("\n\n"));
            }
            _ => {}
        }
    }
    if !changed {
        return (None, None);
    }
    // An empty paste would delete the selection: drop it.
    events.retain(|e| !matches!(e, egui::Event::Paste(text) if text.is_empty()));
    ui.ctx().input_mut(|i| i.events = events);
    if sources.is_empty() {
        return (None, None);
    }
    if doc.untitled {
        return (
            Some("Save the file before pasting images: they go in a folder next to it".into()),
            None,
        );
    }
    (None, Some(ask_names(doc, dir, sources)))
}

/// The name dialog for images going into `dir` for `doc`, with suggested names.
fn ask_names(doc: &Doc, dir: PathBuf, sources: Vec<Source>) -> ImagePaste {
    let (year, month, day, hour, minute, second) = local_now();
    let stamp = format!("screenshot-{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}");
    let heading = heading_slug(&doc.text, doc.ed.primary().head);
    let mut taken = Vec::new();
    let images = sources
        .into_iter()
        .map(|source| {
            let (base, ext) = match &source {
                Source::Pixels(_) => (heading.clone().unwrap_or_else(|| stamp.clone()), "png".to_owned()),
                Source::File(file) => (
                    file.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
                    file.extension()
                        .map(|e| e.to_string_lossy().to_ascii_lowercase())
                        .unwrap_or_default(),
                ),
            };
            let name = unused_name(&dir, &base, &ext, &taken);
            taken.push(name.clone());
            PastedImage {
                source,
                name,
                ext,
                thumbnail: None,
            }
        })
        .collect();
    ImagePaste {
        doc: doc.id,
        dir,
        images,
        error: None,
        focused: false,
    }
}

impl ImagePaste {
    /// Check the typed names: the final file names (link-safe), in order.
    fn file_names(&self) -> Result<Vec<String>, String> {
        let mut names: Vec<String> = Vec::new();
        for image in &self.images {
            let typed = image.name.trim();
            let typed = typed
                .strip_suffix(&format!(".{}", image.ext))
                .or_else(|| typed.strip_suffix(&format!(".{}", image.ext.to_uppercase())))
                .unwrap_or(typed);
            if typed.is_empty() {
                return Err("Enter a file name".into());
            }
            if typed.contains(['/', '\\']) {
                return Err("Use a name without folders".into());
            }
            let name = format!("{}.{}", link_safe(typed), image.ext);
            if names.contains(&name) {
                return Err(format!("{name} is used twice"));
            }
            if self.dir.join(&name).exists() {
                return Err(format!("{IMAGES_DIR}/{name} already exists"));
            }
            names.push(name);
        }
        Ok(names)
    }

    /// Write the images (pixels are encoded in the background) and return their links.
    fn save(&self, ctx: &egui::Context) -> Result<Vec<String>, String> {
        let names = self.file_names()?;
        std::fs::create_dir_all(&self.dir).map_err(|err| format!("Could not create {}: {err}", self.dir.display()))?;
        let mut links = Vec::new();
        for (image, name) in self.images.iter().zip(names) {
            let target = self.dir.join(&name);
            // Claim the name, so nothing else takes it while the image is written.
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target)
                .map_err(|err| format!("Could not create {}: {err}", target.display()))?;
            match &image.source {
                Source::Pixels(pixels) => {
                    let (pixels, file, ctx) = (pixels.clone(), target.clone(), ctx.clone());
                    std::thread::spawn(move || {
                        if let Err(err) = write_png(&file, &pixels) {
                            eprintln!("edittr: could not save {}: {err}", file.display());
                            let _ = std::fs::remove_file(&file);
                        }
                        ctx.request_repaint();
                    });
                }
                Source::File(source) => {
                    if let Err(err) = std::fs::copy(source, &target) {
                        let _ = std::fs::remove_file(&target);
                        return Err(format!("Could not copy {}: {err}", source.display()));
                    }
                }
            }
            links.push(image_link(&target));
        }
        Ok(links)
    }
}

impl App {
    /// A new Markdown note in the notes folder, opened with its preview.
    pub(super) fn new_note(&mut self) {
        let folder = self.settings.notes_folder();
        self.new_note_in(folder);
    }

    /// A new note in `folder` (in the notes folder, or one of its folders).
    pub(super) fn new_note_in(&mut self, folder: PathBuf) {
        let (year, month, day, hour, minute, _) = local_now();
        let default = format!("{year:04}-{month:02}-{day:02} {hour:02}{minute:02}");
        self.note_title = Some(NoteTitle {
            folder,
            title: default.clone(),
            default,
            focused: false,
        });
    }

    /// Asks for the new note's title (the dated default is selected, so typing replaces it).
    pub(super) fn note_title_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = &mut self.note_title else { return };
        let mut done = None;
        egui::Modal::new(egui::Id::unique("note_title")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading("New note");
            let folder = format!("In {}", dialog.folder.display());
            ui.add(egui::Label::new(RichText::new(&folder).weak()).truncate())
                .on_hover_text(&folder);
            ui.add_space(6.0);
            let response = ui.add(
                egui::TextEdit::singleline(&mut dialog.title)
                    .hint_text(dialog.default.as_str())
                    .desired_width(f32::INFINITY),
            );
            if !std::mem::replace(&mut dialog.focused, true) {
                response.request_focus();
                if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), response.id) {
                    let all =
                        egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(dialog.title.chars().count()));
                    state.cursor.set_char_range(Some(all));
                    state.store(ui.ctx(), response.id);
                }
            }
            ui.weak("Type a title, or keep the date for an untitled note.");
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.button("Create").clicked() || ui.input(|i| i.key_pressed(Key::Enter)) {
                    done = Some(true);
                }
                if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                    done = Some(false);
                }
            });
        });
        match done {
            Some(true) => {
                if let Some(dialog) = self.note_title.take() {
                    self.create_note(dialog.folder, dialog.title.trim(), &dialog.default);
                }
            }
            Some(false) => self.note_title = None,
            None => {}
        }
    }

    /// A new note in `folder`: named after `title` with a `# title` heading, or (empty or the
    /// dated default) named by date with an empty heading to fill in.
    pub(super) fn create_note(&mut self, folder: PathBuf, title: &str, default: &str) {
        self.notes_panel.mark_stale();
        let titled = !title.is_empty() && title != default;
        let stem = if titled { note_file_name(title) } else { String::new() };
        let stem = if stem.is_empty() { default.to_owned() } else { stem };
        let text = if titled { format!("# {title}\n\n") } else { "# \n".to_owned() };
        let path = match reserve(&folder, &stem, "md").and_then(|path| std::fs::write(&path, &text).map(|()| path)) {
            Ok(path) => workspace::plain_path(&path),
            Err(err) => {
                self.message = format!("Could not create a note in {}: {err}", folder.display());
                return;
            }
        };
        let caret = if titled { text.chars().count() } else { 2 };
        self.add_file_tab(&path, text, false, Encoding::default());
        if let Some(Tab::File(doc)) = self.tabs.last_mut() {
            // The caret after "# ", ready for the title, or below the given title.
            doc.goto = Some((caret, caret));
        }
        self.active = self.tabs.len() - 1;
        self.open_markdown_preview(self.active);
        self.message = format!("New note in {}", folder.display());
    }

    /// "Save pasted image": name each pasted image (a suggestion is filled in), then save
    /// them in `images/` and insert their links at the caret.
    pub(super) fn image_paste_dialog(&mut self, ctx: &egui::Context) {
        let Some(paste) = &mut self.image_paste else { return };
        let mut done = None;
        egui::Modal::new(egui::Id::unique("image_paste")).show(ctx, |ui| {
            ui.set_width(460.0);
            ui.heading(if paste.images.len() == 1 {
                "Save pasted image".to_owned()
            } else {
                format!("Save {} pasted images", paste.images.len())
            });
            ui.weak(format!("In {}", paste.dir.display()));
            ui.add_space(6.0);
            let focus = !std::mem::replace(&mut paste.focused, true);
            for (i, image) in paste.images.iter_mut().enumerate() {
                if let Source::Pixels(pixels) = &image.source {
                    let texture = image
                        .thumbnail
                        .get_or_insert_with(|| ctx.load_texture("pasted-image", (**pixels).clone(), egui::TextureOptions::LINEAR));
                    let size = texture.size_vec2() / ctx.pixels_per_point();
                    let size = size * (440.0 / size.x).min(200.0 / size.y).min(1.0);
                    ui.add(egui::Image::new((texture.id(), size)));
                } else if let Source::File(file) = &image.source {
                    ui.weak(format!("From {}", file.display()));
                }
                ui.horizontal(|ui| {
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut image.name)
                            .hint_text("file name")
                            .desired_width(360.0),
                    );
                    ui.label(format!(".{}", image.ext));
                    if focus && i == 0 {
                        response.request_focus();
                        // Select the suggestion, so typing replaces it.
                        if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), response.id) {
                            let all = egui::text::CCursorRange::two(
                                egui::text::CCursor::new(0),
                                egui::text::CCursor::new(image.name.chars().count()),
                            );
                            state.cursor.set_char_range(Some(all));
                            state.store(ui.ctx(), response.id);
                        }
                    }
                    if response.changed() {
                        paste.error = None;
                    }
                });
                ui.add_space(4.0);
            }
            if let Some(err) = &paste.error {
                ui.colored_label(ui.visuals().error_fg_color, err);
            }
            ui.horizontal(|ui| {
                if ui.button("Save").clicked() || ui.input(|i| i.key_pressed(Key::Enter)) {
                    done = Some(true);
                }
                if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                    done = Some(false);
                }
            });
        });
        match done {
            Some(true) => match paste.save(ctx) {
                Ok(links) => {
                    let (doc_id, dir) = (paste.doc, paste.dir.clone());
                    self.image_paste = None;
                    self.insert_image_links(doc_id, &links.join("\n\n"));
                    self.message = format!("Saved {} image(s) in {}", links.len(), dir.display());
                }
                Err(err) => paste.error = Some(err),
            },
            Some(false) => {
                let doc_id = paste.doc;
                self.image_paste = None;
                self.insert_image_links(doc_id, "");
            }
            None => {}
        }
    }

    /// Put `links` over the selection of document `id` (as one undoable edit) and give it back the focus.
    fn insert_image_links(&mut self, id: u64, links: &str) {
        let Some(doc) = self.tabs.iter_mut().find_map(|t| match t {
            Tab::File(doc) if doc.id == id => Some(doc),
            _ => None,
        }) else {
            return;
        };
        if !links.is_empty() {
            let range = doc.ed.primary().range();
            doc.ed.replace(&mut doc.text, range, links);
            doc.version += 1;
            doc.edited_at = Some(std::time::Instant::now());
        }
        let head = doc.ed.primary().head.min(doc.text.len());
        let caret = doc.text[..head].chars().count();
        doc.goto = Some((caret, caret));
    }

    /// Toolbar "Insert image…": pick image files (the dialog needs the window), then name them.
    pub(super) fn insert_image_dialog(&mut self, frame: &eframe::Frame) {
        let Some(id) = self.insert_image_request.take() else { return };
        let Some(doc) = self.tabs.iter().find_map(|t| match t {
            Tab::File(doc) if doc.id == id => Some(doc),
            _ => None,
        }) else {
            return;
        };
        if doc.untitled {
            self.message = "Save the file before adding images: they go in a folder next to it".into();
            return;
        }
        let folder = doc.path.parent().unwrap_or(Path::new(".")).to_owned();
        let Some(files) = rfd::FileDialog::new()
            .set_title("Insert image")
            .add_filter("Images", IMAGE_EXTENSIONS)
            .set_directory(&folder)
            .set_parent(frame)
            .pick_files()
        else {
            return;
        };
        let dir = folder.join(IMAGES_DIR);
        let (linked, sources): (Vec<PathBuf>, Vec<PathBuf>) = files.into_iter().partition(|file| {
            file.parent()
                .is_some_and(|p| workspace::plain_path(p) == workspace::plain_path(&dir))
        });
        let links: Vec<String> = linked.iter().map(|file| image_link(file)).collect();
        if !links.is_empty() {
            self.insert_image_links(id, &links.join("\n\n"));
        }
        if !sources.is_empty() {
            let Some(doc) = self.tabs.iter().find_map(|t| match t {
                Tab::File(doc) if doc.id == id => Some(doc),
                _ => None,
            }) else {
                return;
            };
            self.image_paste = Some(ask_names(doc, dir, sources.into_iter().map(Source::File).collect()));
        }
    }

    /// The Markdown file the Jira commands act on: the active tab, else the previewed one.
    fn note_tab(&self) -> Option<&Doc> {
        fn markdown(tab: &Tab) -> Option<&Doc> {
            match tab {
                Tab::File(doc) if is_markdown(doc) => Some(doc),
                _ => None,
            }
        }
        self.tabs.get(self.active).and_then(markdown).or_else(|| {
            let id = self.preview_doc()?;
            self.tabs.iter().filter_map(markdown).find(|doc| doc.id == id)
        })
    }

    /// The Copy for Jira button's text: which image comes next while copying in steps.
    pub(super) fn jira_label(&self, doc_id: u64) -> String {
        match self.jira_next(doc_id) {
            Some((n, total)) => format!("Copy image {n}/{total} for Jira"),
            None => "Copy for Jira".into(),
        }
    }

    /// Copy for Jira is part way through the images of document `doc_id`.
    pub(super) fn jira_pending(&self, doc_id: u64) -> bool {
        self.jira_next(doc_id).is_some()
    }

    /// The next image to copy (1-based) and the count, while copying document `doc_id` in steps.
    fn jira_next(&self, doc_id: u64) -> Option<(usize, usize)> {
        let steps = self.jira_steps.as_ref().filter(|steps| steps.doc == doc_id)?;
        let current = self
            .tabs
            .iter()
            .any(|t| matches!(t, Tab::File(doc) if doc.id == doc_id && doc.version == steps.version));
        (current && steps.next < steps.images.len()).then(|| (steps.next + 1, steps.images.len()))
    }

    /// Copy the note for Jira: rich text (HTML with the first image embedded and placeholders
    /// for the others) with Jira wiki markup as the plain-text version, or only the wiki markup.
    /// While images remain, each further press copies the next image's pixels instead.
    pub(super) fn copy_for_jira(&mut self, markup_only: bool) {
        let Some((id, version)) = self.note_tab().map(|doc| (doc.id, doc.version)) else {
            self.message = "Open a Markdown note to copy it for Jira".into();
            return;
        };
        if !markup_only
            && let Some((n, total)) = self.jira_next(id)
            && let Some(steps) = &mut self.jira_steps
        {
            let path = steps.images[steps.next].clone();
            steps.next += 1;
            if steps.next == steps.images.len() {
                self.jira_steps = None;
            }
            let rx = background(&self.ctx, move || markdown_preview::clipboard_image(&path));
            self.jira_image = Some(JiraImage { n, total, rx: Some(rx) });
            self.message = format!("Copying image {n} of {total}…");
            return;
        }
        let Some(doc) = self.note_tab() else { return };
        let wiki = crate::jira::wiki(&doc.text);
        let images = crate::jira::local_images(&doc.text, &doc.path);
        let result = if markup_only {
            with_clipboard(|c| c.set_text(wiki))
        } else {
            let html = crate::jira::html(&doc.text, &doc.path);
            with_clipboard(|c| c.set_html(html, Some(wiki)))
        };
        let total = images.len();
        self.jira_steps = (result.is_ok() && !markup_only && total > 1).then_some(JiraSteps::new(id, version, images));
        self.message = match (result, markup_only, total) {
            (Err(err), ..) => format!("Could not copy: {err}"),
            (Ok(()), false, 0) => "Copied for Jira: paste into the issue's comment or description".into(),
            (Ok(()), false, 1) => "Copied for Jira with its image: paste into the issue's comment or description".into(),
            (Ok(()), false, n) => format!(
                "Copied for Jira with image 1 of {n}: paste it in Jira, then Copy for Jira again to copy image 2 and paste it over its placeholder"
            ),
            (Ok(()), true, 0) => "Copied as Jira wiki markup".into(),
            (Ok(()), true, n) => {
                format!(
                    "Copied as Jira wiki markup. Attach its {n} image(s) to the issue (\"Copy the note's images\") so !name! finds them"
                )
            }
        };
    }

    /// An image of Copy for Jira's steps finished decoding: put it on the clipboard.
    pub(super) fn poll_jira_image(&mut self) {
        let Some(job) = &mut self.jira_image else { return };
        let Some(result) = receive(&mut job.rx) else {
            if job.rx.is_none() {
                self.jira_image = None;
            }
            return;
        };
        let (n, total) = (job.n, job.total);
        self.jira_image = None;
        self.message = match result.and_then(copy_image) {
            Ok(()) if n < total => format!(
                "Image {n} of {total} copied: paste it over its placeholder in Jira, then Copy for Jira again for image {}",
                n + 1
            ),
            Ok(()) => format!("Image {n} of {total} copied: paste it over its placeholder in Jira. All images done"),
            Err(err) => format!("Could not copy image {n}: {err}"),
        };
    }

    /// Put the note's local image files on the clipboard, to paste or attach them in Jira.
    pub(super) fn copy_note_images(&mut self) {
        let Some(doc) = self.note_tab() else {
            self.message = "Open a Markdown note to copy its images".into();
            return;
        };
        let images: Vec<PathBuf> = crate::jira::local_images(&doc.text, &doc.path)
            .into_iter()
            .filter(|path| path.is_file())
            .collect();
        if images.is_empty() {
            self.message = "This note has no local images".into();
            return;
        }
        self.message = match copy_files(&images) {
            Ok(()) => format!("Copied {} image file(s)", images.len()),
            Err(err) => format!("Could not copy the images: {err}"),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserves_unique_names_and_makes_safe_links() {
        let dir = std::env::temp_dir().join(format!("edittr-notes-{}", std::process::id()));
        let a = reserve(&dir, "shot", "png").unwrap();
        let b = reserve(&dir, "shot", "png").unwrap();
        assert_eq!(a, dir.join("shot.png"));
        assert_eq!(b, dir.join("shot-2.png"));
        assert_eq!(image_link(&b), "![shot-2](images/shot-2.png)");
        assert_eq!(link_safe("My Screen shot (1)"), "My-Screen-shot--1-");
        assert_eq!(link_safe("  "), "image");
        assert!(is_image(Path::new("a/B.JPG")));
        assert!(!is_image(Path::new("a/b.txt")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn local_time_is_a_valid_date() {
        let (year, month, day, hour, minute, second) = local_now();
        assert!(year >= 2024);
        assert!((1..=12).contains(&month) && (1..=31).contains(&day));
        assert!(hour < 24 && minute < 60 && second < 60);
    }

    #[test]
    fn pasted_images_are_named_then_saved() {
        let dir = std::env::temp_dir().join(format!("edittr-paste-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("images")).unwrap();
        std::fs::write(dir.join("images/login-bug.png"), b"taken").unwrap();
        let mut doc = Doc::new(1, &dir.join("note.md"), "# Login bug!\n\n".into(), false, Encoding::default(), 4);
        doc.ed.select(14..14);
        let ctx = egui::Context::default();
        let id = egui::Id::unique("editor");
        let image = Arc::new(egui::ColorImage::filled([2, 2], Color32::RED));
        let mut paste = None;
        let mut left = 1;
        let mut frame = ctx.run_ui(
            egui::RawInput {
                events: vec![egui::Event::PasteImage(image)],
                ..Default::default()
            },
            |ui| {
                ui.memory_mut(|m| m.request_focus(id));
                paste = paste_images(ui, id, &doc).1;
                left = ui.input(|i| i.events.len());
            },
        );
        frame.textures_delta.clear();
        assert_eq!(left, 0, "the editor doesn't see the paste");
        let mut paste = paste.expect("asks for a name");
        // Suggested from the heading above the caret, next to the existing file.
        assert_eq!(paste.images[0].name, "login-bug-2");
        paste.images[0].name = "login-bug".into();
        assert!(paste.file_names().unwrap_err().contains("already exists"));
        paste.images[0].name = "Error dialog.png".into();
        assert_eq!(paste.file_names().unwrap(), vec!["Error-dialog.png"]);
        let links = paste.save(&ctx).unwrap();
        assert_eq!(links, vec!["![Error-dialog](images/Error-dialog.png)"]);
        let file = dir.join("images/Error-dialog.png");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while image::open(&file).is_err() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(image::open(&file).unwrap().width(), 2);
        // Other kinds of files aren't touched.
        doc.path = dir.join("main.rs");
        let mut frame = ctx.run_ui(
            egui::RawInput {
                events: vec![egui::Event::PasteImage(Arc::new(egui::ColorImage::filled([1, 1], Color32::RED)))],
                ..Default::default()
            },
            |ui| {
                ui.memory_mut(|m| m.request_focus(id));
                assert!(paste_images(ui, id, &doc).1.is_none());
                assert_eq!(ui.input(|i| i.events.len()), 1);
            },
        );
        frame.textures_delta.clear();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn heading_slugs() {
        let text = "# Notes\n\n## Crash on Save (v2)\ntext\n";
        assert_eq!(heading_slug(text, text.len()).as_deref(), Some("crash-on-save-v2"));
        assert_eq!(heading_slug(text, 3).as_deref(), Some("notes"));
        assert_eq!(heading_slug("no heading", 5), None);
    }
}
