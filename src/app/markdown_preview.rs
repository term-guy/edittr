use super::*;
use crate::markdown::{self, Block, Content, Marker, Span};
use egui::text::LayoutJob;
use std::ops::Range;

#[derive(Default)]
pub(super) struct Preview {
    pub(super) doc: u64,
    version: Option<u64>,
    rx: Option<Receiver<(u64, Vec<Block>)>>,
    blocks: Vec<Block>,
    /// Cumulative heights, with the last entry marking the bottom of the document.
    offsets: Vec<f32>,
    width: f32,
    last_scroll: f32,
    editor_top: Option<f32>,
    reveal: Option<f32>,
    images: Images,
    /// The block being edited in place (double-click): its source lines in a text box.
    editing: Option<Editing>,
    /// An edit made in the preview, applied to the document by the app.
    change: Option<Change>,
    held: Option<Held>,
}

/// Blocks that contain the ends of the text selection. egui drops a selection as soon as one of
/// its ends isn't laid out, so these are laid out (hidden) also when they are scrolled away.
#[derive(Clone)]
struct Held {
    /// The blocks on screen when the mouse was pressed.
    anchor: Range<usize>,
    /// The blocks on screen when the drag last moved the other end.
    head: Range<usize>,
}

struct Editing {
    /// Source lines of the block (end exclusive).
    lines: Range<usize>,
    text: String,
    /// The document version the lines were read from.
    version: u64,
    focus: bool,
}

/// An edit made in the preview: replace source `lines` (end exclusive) of document `version`.
struct Change {
    lines: Range<usize>,
    text: String,
    version: u64,
}

/// Byte range of source lines `lines` (end exclusive) of `text`, without the last line break.
fn line_bytes(text: &str, lines: Range<usize>) -> Option<Range<usize>> {
    let mut starts = std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1));
    let start = starts.nth(lines.start)?;
    let mut end = text.len();
    if lines.end > lines.start {
        let mut rest = std::iter::once(start).chain(text[start..].match_indices('\n').map(|(i, _)| start + i + 1));
        if let Some(next) = rest.nth(lines.end - lines.start) {
            end = next - 1;
        }
    } else {
        end = start;
    }
    Some(start..end.max(start))
}

/// Source lines of block `i`: up to the next block on a later line, without trailing blank lines.
fn block_lines(blocks: &[Block], i: usize, text: &str) -> Range<usize> {
    let start = blocks[i].line;
    let total = text.lines().count().max(start + 1);
    let mut end = blocks[i + 1..].iter().map(|b| b.line).find(|&l| l > start).unwrap_or(total);
    let lines: Vec<&str> = text.lines().collect();
    while end > start + 1 && lines.get(end - 1).is_some_and(|l| l.trim().is_empty()) {
        end -= 1;
    }
    start..end
}

/// The line with its first task box (`[ ]` / `[x]`) flipped.
fn toggle_task(line: &str) -> Option<String> {
    let (i, checked) = ["[ ]", "[x]", "[X]"]
        .iter()
        .filter_map(|m| line.find(m).map(|i| (i, *m != "[ ]")))
        .min()?;
    Some(format!("{}{}{}", &line[..i], if checked { "[ ]" } else { "[x]" }, &line[i + 3..]))
}

/// Decoded images of the preview, loaded on background threads.
#[derive(Default)]
pub(super) struct Images {
    map: HashMap<PathBuf, Image>,
    /// Chosen in an image's right-click menu, handled by the app after drawing.
    action: Option<(ImageAction, PathBuf)>,
    /// An image being decoded at full size for Copy image.
    copying: Option<Receiver<Result<arboard::ImageData<'static>, String>>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ImageAction {
    /// The pixels, to paste into Jira, chats or image editors.
    Copy,
    /// The file, to attach it or paste it in a file manager.
    CopyFile,
    /// Every local image of the note, as files.
    CopyAll,
    Open,
}

/// The whole image, for the clipboard (the preview's copy may be scaled down).
pub(super) fn clipboard_image(path: &Path) -> Result<arboard::ImageData<'static>, String> {
    let rgba = image::open(path).map_err(|err| err.to_string())?.to_rgba8();
    Ok(arboard::ImageData {
        width: rgba.width() as usize,
        height: rgba.height() as usize,
        bytes: rgba.into_raw().into(),
    })
}

enum Image {
    Loading(Option<Receiver<Result<egui::ColorImage, String>>>, Duration),
    Ready(egui::TextureHandle),
    /// Retried after a moment: a pasted image may still be being written.
    Failed(String, Instant, Duration),
}

/// Wider images are scaled down when loaded (the preview is never that wide).
const MAX_IMAGE_WIDTH: u32 = 2400;

fn decode(path: &Path) -> Result<egui::ColorImage, String> {
    let mut image = image::open(path).map_err(|err| err.to_string())?;
    if image.width() > MAX_IMAGE_WIDTH {
        let height = (u64::from(image.height()) * u64::from(MAX_IMAGE_WIDTH) / u64::from(image.width())).max(1) as u32;
        image = image.resize_exact(MAX_IMAGE_WIDTH, height, image::imageops::FilterType::Triangle);
    }
    let rgba = image.to_rgba8();
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    ))
}

impl Images {
    fn get(&mut self, ctx: &egui::Context, path: &Path) -> &Image {
        // Pasted files may still be in flight. A permanently broken link should
        // not wake an idle window and start a decoder thread every second.
        let delay = match self.map.get(path) {
            None => Some(Duration::from_secs(1)),
            Some(Image::Failed(_, at, delay)) if window_focused(ctx) && at.elapsed() >= *delay => {
                Some((*delay * 2).min(Duration::from_secs(30)))
            }
            _ => None,
        };
        if let Some(delay) = delay {
            let owned = path.to_owned();
            self.map.insert(
                path.to_owned(),
                Image::Loading(Some(background(ctx, move || decode(&owned))), delay),
            );
        }
        let entry = self.map.get_mut(path).expect("inserted above");
        if let Image::Loading(rx, delay) = entry {
            match receive(rx) {
                Some(Ok(image)) => *entry = Image::Ready(ctx.load_texture(path.to_string_lossy(), image, egui::TextureOptions::LINEAR)),
                Some(Err(err)) => *entry = Image::Failed(err, Instant::now(), *delay),
                None if rx.is_none() => *entry = Image::Failed("could not be read".into(), Instant::now(), *delay),
                None => {}
            }
        }
        if let Image::Failed(_, at, delay) = entry
            && window_focused(ctx)
        {
            ctx.request_repaint_after(delay.saturating_sub(at.elapsed()));
        }
        entry
    }
}

impl App {
    pub(super) fn can_preview(&self, i: usize) -> bool {
        matches!(self.tabs.get(i), Some(Tab::File(doc)) if matches!(doc.ext().as_str(), "md" | "markdown"))
    }

    /// A block of the preview is being edited in place (its text box takes the keys).
    pub(super) fn preview_editing(&self) -> bool {
        self.preview.as_ref().is_some_and(|p| p.editing.is_some())
    }

    pub(super) fn preview_doc(&self) -> Option<u64> {
        self.preview.as_ref().map(|preview| preview.doc)
    }

    pub(super) fn open_markdown_preview(&mut self, i: usize) {
        if !self.can_preview(i) {
            self.message = "Open a Markdown file to preview it".into();
            return;
        }
        self.activate_tab(i);
        self.close_split();
        self.preview_wanted = true;
        self.follow_markdown_tab();
    }

    /// While the preview is on, show the active Markdown file; hide it for other tabs.
    pub(super) fn follow_markdown_tab(&mut self) {
        if !self.preview_wanted {
            return;
        }
        let markdown = match self.tabs.get(self.active) {
            Some(Tab::File(doc)) if matches!(doc.ext().as_str(), "md" | "markdown") => Some(doc.id),
            _ => None,
        };
        match markdown {
            Some(id) if self.preview.as_ref().is_some_and(|preview| preview.doc == id) => {}
            Some(id) => {
                // Keep the decoded images: notes often share them.
                let images = self.preview.take().map(|old| old.images).unwrap_or_default();
                self.preview = Some(Preview {
                    doc: id,
                    images,
                    ..Default::default()
                });
            }
            None => self.preview = None,
        }
    }

    /// Returns whether the right pane was reserved for a preview.
    pub(super) fn markdown_pane(&mut self, ui: &mut egui::Ui) -> bool {
        let mut command = None;
        let shown = self.markdown_pane_ui(ui, &mut command);
        if let Some(command) = command {
            self.run_command(command);
        }
        shown
    }

    fn markdown_pane_ui(&mut self, ui: &mut egui::Ui, command: &mut Option<Command>) -> bool {
        self.follow_markdown_tab();
        let jira_label = self.preview_doc().map(|id| self.jira_label(id)).unwrap_or_default();
        let jira_pending = self.preview_doc().is_some_and(|id| self.jira_pending(id));
        let Some(preview) = self.preview.as_mut() else { return false };
        let Some((index, doc)) = self.tabs.iter_mut().enumerate().find_map(|(i, t)| match t {
            Tab::File(doc) if doc.id == preview.doc => Some((i, doc)),
            _ => None,
        }) else {
            self.preview = None;
            return false;
        };
        preview.update(doc, ui.ctx());
        if let Some(result) = receive(&mut preview.images.copying) {
            self.message = match result.and_then(notes::copy_image) {
                Ok(()) => "Image copied: paste it into Jira (it's attached and shown there)".into(),
                Err(err) => format!("Could not copy the image: {err}"),
            };
        }
        let mut close = false;
        egui::Panel::right("split-pane")
            .resizable(true)
            .default_size(ui.available_width() / 2.0)
            .min_size(200.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong(format!("{} Preview", doc.name()))
                        .on_hover_text("Drag to select text (Ctrl/Cmd+C copies it). Double-click a block to edit its Markdown in place: Ctrl/Cmd+Enter or a click elsewhere applies it, Esc cancels. Click a task box to tick it.");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        close = icon_button(ui, ic::X).on_hover_text("Close preview").clicked();
                        if ui
                            .button(format!("{} {jira_label}", ic::FILES))
                            .on_hover_text(
                                "Copies the note as rich text with its first image (Jira keeps one pasted image) and placeholders \
                 for the others; press again to copy each next image and paste it over its placeholder. \
                 The plain-text version is Jira wiki markup.",
                            )
                            .clicked()
                        {
                            *command = Some(Command::CopyForJira);
                        }
                        if jira_pending
                            && icon_button(ui, ic::ARROW_U_UP_LEFT)
                                .on_hover_text("Start over: the next Copy for Jira copies the text and the first image again")
                                .clicked()
                        {
                            *command = Some(Command::CopyForJiraReset);
                        }
                    });
                });
                ui.separator();
                if let Some(line) = preview.show(ui, &doc.path, &doc.text, doc.version)
                    && index == self.active
                {
                    doc.ed.scroll_to_line(line);
                    preview.editor_top = Some(line);
                }
                if let Some(change) = preview.change.take() {
                    match line_bytes(&doc.text, change.lines.clone()) {
                        Some(range) if change.version == doc.version && !doc.read_only => {
                            if doc.text[range.clone()] != change.text {
                                doc.ed.replace(&mut doc.text, range, &change.text);
                                doc.version += 1;
                                doc.edited_at = Some(std::time::Instant::now());
                            }
                        }
                        _ => self.message = "The file changed while editing in the preview: the edit was not applied".into(),
                    }
                }
            });
        let action = self.preview.as_mut().and_then(|preview| {
            let action = preview.images.action.take()?;
            if action.0 == ImageAction::Copy {
                let path = action.1.clone();
                preview.images.copying = Some(background(ui.ctx(), move || clipboard_image(&path)));
            }
            Some(action)
        });
        match action {
            Some((ImageAction::Copy, _)) => self.message = "Copying the image…".into(),
            Some((ImageAction::CopyFile, path)) => {
                self.message = match notes::copy_files(std::slice::from_ref(&path)) {
                    Ok(()) => format!("Copied the file {}", path.display()),
                    Err(err) => format!("Could not copy the file: {err}"),
                };
            }
            Some((ImageAction::CopyAll, _)) => *command = Some(Command::CopyNoteImages),
            Some((ImageAction::Open, path)) => {
                if let Ok(url) = url::Url::from_file_path(&path) {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(url));
                }
            }
            None => {}
        }
        if close {
            self.preview = None;
            self.preview_wanted = false;
        }
        true
    }

    pub(super) fn sync_markdown_preview(&mut self, active: usize, out: &EditorOut) {
        let (Some(preview), Some(Tab::File(doc))) = (&mut self.preview, self.tabs.get(active)) else {
            return;
        };
        if doc.id != preview.doc {
            return;
        }
        if preview.editor_top.is_none_or(|line| (line - out.top_line).abs() >= 0.8) {
            preview.reveal = Some(out.top_line);
            self.ctx.request_repaint();
        }
        preview.editor_top = Some(out.top_line);
        if out.changed {
            preview.update(doc, &self.ctx);
        }
    }
}

impl Preview {
    #[cfg(feature = "tour")]
    pub(super) fn loading(&self) -> bool {
        self.rx.is_some()
    }

    fn update(&mut self, doc: &Doc, ctx: &egui::Context) {
        if let Some((version, blocks)) = receive(&mut self.rx)
            && version == doc.version
        {
            self.version = Some(version);
            self.blocks = blocks;
            self.offsets.clear();
            self.reveal = self.editor_top;
        }
        if self.version != Some(doc.version) && self.rx.is_none() {
            let version = doc.version;
            let text = doc.text.clone();
            self.rx = Some(background(ctx, move || (version, markdown::parse(&text))));
        }
    }

    fn show(&mut self, ui: &mut egui::Ui, path: &Path, text: &str, version: u64) -> Option<f32> {
        if self.version.is_none() {
            ui.weak("Rendering preview…");
            return None;
        }
        if self.blocks.is_empty() {
            return None;
        }
        let width = ui.available_width();
        if self.offsets.is_empty() || (self.width - width).abs() > 2.0 {
            self.width = width;
            let mut total = 0.0;
            self.offsets = std::iter::once(0.0)
                .chain(self.blocks.iter().map(|block| {
                    total += estimate(block, width);
                    total
                }))
                .collect();
        }
        let mut area = egui::ScrollArea::vertical()
            .id_salt(("markdown-preview", self.doc))
            .auto_shrink([false, false]);
        let linked = self.reveal.take().map(|line| {
            let i = self.blocks.partition_point(|b| b.line as f32 <= line).saturating_sub(1);
            let start = self.blocks[i].line as f32;
            let next = self.blocks.get(i + 1).map_or(start + 1.0, |b| b.line as f32);
            let fraction = ((line - start) / (next - start).max(1.0)).clamp(0.0, 1.0);
            egui::lerp(self.offsets[i]..=self.offsets[i + 1], fraction)
        });
        if let Some(offset) = linked {
            area = area.vertical_scroll_offset(offset);
        }
        let selection = ui.ctx().plugin::<egui::text_selection::LabelSelectionState>();
        let has_selection = selection.lock().has_selection();
        let (pressed, dragging, shift, copying, pointer) = ui.input(|i| {
            (
                i.pointer.any_pressed(),
                i.pointer.any_down() || i.pointer.any_released(),
                i.modifiers.shift,
                i.events.iter().any(|e| matches!(e, egui::Event::Copy | egui::Event::Cut)),
                i.pointer.interact_pos(),
            )
        });
        if !has_selection && !dragging {
            self.held = None;
        }
        // The text between the ends is only needed to copy it.
        let copying = copying && has_selection;
        let held = self.held.clone().map_or([0..0, 0..0], |Held { anchor, head }| {
            if copying {
                [anchor.start.min(head.start)..anchor.end.max(head.end), 0..0]
            } else if anchor.start <= head.start {
                [anchor, head]
            } else {
                [head, anchor]
            }
        });
        let result = area.show_viewport(ui, |ui, viewport| {
            let first = self
                .offsets
                .partition_point(|&offset| offset <= viewport.min.y)
                .saturating_sub(1)
                .min(self.blocks.len() - 1);
            let end = self
                .offsets
                .partition_point(|&offset| offset < viewport.max.y + 72.0)
                .clamp(first + 1, self.blocks.len());
            let top = ui.cursor().min.y;
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            let mut done = 0;
            for range in &held {
                let range = range.start.max(done)..range.end.min(first);
                if !range.is_empty() {
                    done = range.end;
                    let mut y = self.offsets[range.start];
                    if copying {
                        // Heights may still be estimates: stay clear of the visible blocks, as egui
                        // puts line breaks in the copied text by position.
                        y -= self.offsets[first] - y + 1000.0;
                    }
                    self.hidden_blocks(ui, range, top + y, path);
                }
            }
            ui.add_space(self.offsets[first]);
            let mut over_text = false;
            let mut delta = 0.0;
            let double_click = ui.input(|i| i.pointer.button_double_clicked(egui::PointerButton::Primary));
            for i in first..end {
                let saved = self.offsets[i + 1] - self.offsets[i];
                let y = ui.cursor().min.y;
                let line = self.blocks[i].line;
                match &mut self.editing {
                    // The rest of the edited block (its images) is in the text box.
                    Some(editing) if editing.lines.contains(&line) && editing.lines.start != line => {}
                    Some(editing) if editing.lines.start == line => {
                        if let Some(change) = edit_ui(ui, editing) {
                            self.change = change;
                            self.editing = None;
                        }
                    }
                    _ => {
                        let mut task = false;
                        let builder = egui::UiBuilder::new().scope_id(block_id(self.doc, i));
                        ui.scope_builder(builder, |ui| {
                            block_ui(ui, &self.blocks[i], path, &mut self.images, &mut task);
                        });
                        let rect = egui::Rect::from_min_max(
                            egui::pos2(ui.min_rect().left(), y),
                            egui::pos2(ui.max_rect().right(), ui.cursor().min.y),
                        );
                        over_text |= !matches!(self.blocks[i].content, Content::Rule | Content::Image { .. })
                            && pointer.is_some_and(|p| rect.y_range().contains(p.y));
                        if task && let Some(toggled) = text.lines().nth(line).and_then(toggle_task) {
                            self.change = Some(Change {
                                lines: line..line + 1,
                                text: toggled,
                                version,
                            });
                        } else if double_click
                            && !matches!(self.blocks[i].content, Content::Image { .. })
                            && ui.rect_contains_pointer(rect)
                            && self.editing.is_none()
                        {
                            let lines = block_lines(&self.blocks, i, text);
                            if let Some(range) = line_bytes(text, lines.clone()) {
                                // Undo the word selection the double-click made.
                                ui.ctx()
                                    .plugin::<egui::text_selection::LabelSelectionState>()
                                    .lock()
                                    .clear_selection();
                                self.editing = Some(Editing {
                                    lines,
                                    text: text[range].to_owned(),
                                    version,
                                    focus: true,
                                });
                            }
                        }
                    }
                }
                let height = (ui.cursor().min.y - y).max(1.0);
                self.offsets[i] += delta;
                delta += height - saved;
            }
            if delta.abs() > f32::EPSILON {
                for offset in &mut self.offsets[end..] {
                    *offset += delta;
                }
            }
            let mut done = end;
            for range in &held {
                let range = range.start.max(done)..range.end.min(self.blocks.len());
                if !range.is_empty() {
                    done = range.end;
                    let y = self.offsets[range.start];
                    self.hidden_blocks(ui, range, top + y, path);
                }
            }
            if dragging {
                let visible = first..end;
                match &mut self.held {
                    Some(held) if !pressed || shift => {
                        held.head = if over_text {
                            visible
                        } else {
                            // Over an image or a gap the end may stay in a block that is scrolled away.
                            held.head.start.min(first)..held.head.end.max(end)
                        };
                    }
                    held => {
                        *held = Some(Held {
                            anchor: visible.clone(),
                            head: visible,
                        });
                    }
                }
            }
            ui.add_space((top + self.offsets.last().copied().unwrap_or_default() - ui.cursor().min.y).max(0.0));
        });
        let scroll = result.state.clamped_offset().y;
        let changed = (scroll - self.last_scroll).abs() > 0.5;
        self.last_scroll = scroll;
        if linked.is_some() || !changed || !ui.input(|input| input.pointer.hover_pos().is_some_and(|p| result.inner_rect.contains(p))) {
            return None;
        }
        let i = self
            .offsets
            .partition_point(|&offset| offset <= scroll)
            .saturating_sub(1)
            .min(self.blocks.len() - 1);
        let fraction = ((scroll - self.offsets[i]) / (self.offsets[i + 1] - self.offsets[i]).max(1.0)).clamp(0.0, 1.0);
        let start = self.blocks[i].line as f32;
        let end = self.blocks.get(i + 1).map_or(start + 1.0, |b| b.line as f32);
        Some(egui::lerp(start..=end, fraction))
    }

    /// Lays out blocks outside the visible part, at `y`, for the text selection only:
    /// nothing is painted, reacts to the mouse or takes space.
    fn hidden_blocks(&mut self, ui: &mut egui::Ui, blocks: Range<usize>, y: f32, path: &Path) {
        let mut rect = ui.max_rect();
        rect.min.y = y;
        rect.max.y = y;
        let mut ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        ui.set_clip_rect(egui::Rect::from_min_size(egui::pos2(-1e6, -1e6), egui::Vec2::ZERO));
        for i in blocks {
            // An image has no text, and showing it would load it.
            if !matches!(self.blocks[i].content, Content::Image { .. }) {
                let builder = egui::UiBuilder::new().scope_id(block_id(self.doc, i));
                ui.scope_builder(builder, |ui| {
                    block_ui(ui, &self.blocks[i], path, &mut self.images, &mut false);
                });
            }
        }
    }
}

/// The same while scrolling, unlike egui's automatic ids, which depend on the blocks laid out
/// before: the text selection refers to widgets by id.
fn block_id(doc: u64, i: usize) -> egui::Id {
    egui::Id::unique(("markdown-preview-block", doc, i))
}

/// Selectable text. Unlike `ui.label`, it stays part of the selection when it is out of view.
fn selectable_label(ui: &mut egui::Ui, text: RichText) {
    let (pos, galley, response) = egui::Label::new(text).wrap().selectable(true).layout_in_ui(ui);
    let color = ui.visuals().text_color();
    egui::text_selection::LabelSelectionState::label_text_selection(ui, &response, pos, galley, color, egui::Stroke::NONE);
}

fn estimate(block: &Block, width: f32) -> f32 {
    let chars_per_line = (width / 7.0).max(20.0);
    match &block.content {
        Content::Text { heading, spans } => {
            let chars = spans.iter().map(|span| span.text.len()).sum::<usize>() as f32;
            let row = if *heading == 0 { 17.0 } else { 26.0 };
            (chars / chars_per_line).ceil().max(1.0) * row + 8.0
        }
        Content::Code { text, .. } => text.lines().count().max(1) as f32 * 15.0 + 24.0,
        Content::Table { .. } => 27.0,
        Content::Rule => 17.0,
        Content::Image { .. } => 200.0,
    }
}

/// The text box of a block edited in place. Returns `Some(change)` when editing ends
/// (`None` inside: cancelled).
fn edit_ui(ui: &mut egui::Ui, editing: &mut Editing) -> Option<Option<Change>> {
    let id = ui.make_persistent_id(("markdown-preview-edit", editing.lines.start));
    let focused = ui.memory(|m| m.has_focus(id));
    let apply = focused && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter));
    let cancel = focused && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
    ui.add_space(4.0);
    let rows = editing.text.lines().count().max(1);
    let response = ui.add(
        egui::TextEdit::multiline(&mut editing.text)
            .id(id)
            .code_editor()
            .desired_rows(rows)
            .desired_width(f32::INFINITY)
            .hint_text("Markdown"),
    );
    ui.weak("Ctrl/Cmd+Enter or click elsewhere: apply  ·  Esc: cancel");
    ui.add_space(7.0);
    if std::mem::take(&mut editing.focus) {
        response.request_focus();
        return None;
    }
    let change = || Change {
        lines: editing.lines.clone(),
        text: editing.text.clone(),
        version: editing.version,
    };
    if cancel {
        Some(None)
    } else if apply || response.lost_focus() {
        Some(Some(change()))
    } else {
        None
    }
}

fn block_ui(ui: &mut egui::Ui, block: &Block, path: &Path, images: &mut Images, task_clicked: &mut bool) {
    let top = ui.cursor().min;
    let mut indent = (block.indent * 19 + block.quotes * 14) as f32;
    indent = indent.min(ui.available_width() / 2.0);
    ui.horizontal_top(|ui| {
        ui.add_space(indent);
        if let Some(marker) = &block.marker {
            // Level with the item's first line: the same top space, centered on its row.
            ui.vertical(|ui| {
                ui.add_space(4.0);
                let text = match marker {
                    Marker::Bullet => {
                        let row = ui.fonts_mut(|f| f.row_height(&egui::FontId::proportional(14.0)));
                        let (rect, _) = ui.allocate_exact_size(egui::vec2(12.0, row), egui::Sense::hover());
                        let (center, color) = (rect.center(), ui.visuals().text_color());
                        // Nested lists: •, ◦, ▪.
                        match block.indent {
                            0 | 1 => {
                                ui.painter().circle_filled(center, 2.5, color);
                            }
                            2 => {
                                ui.painter().circle_stroke(center, 2.5, egui::Stroke::new(1.0, color));
                            }
                            _ => {
                                ui.painter()
                                    .rect_filled(egui::Rect::from_center_size(center, egui::vec2(4.5, 4.5)), 0.0, color);
                            }
                        }
                        return;
                    }
                    Marker::Number(n) => format!("{n}."),
                    Marker::Task(done) => {
                        let icon = if *done { ic::CHECK_SQUARE } else { ic::SQUARE };
                        let r = ui
                            .add(
                                egui::Label::new(RichText::new(icon).size(14.0))
                                    .selectable(false)
                                    .sense(egui::Sense::click()),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(if *done { "Untick" } else { "Tick" });
                        *task_clicked = r.clicked();
                        return;
                    }
                };
                selectable_label(ui, RichText::new(text).size(14.0));
            });
            ui.add_space(3.0);
        }
        ui.vertical(|ui| {
            ui.set_width(ui.available_width());
            ui.add_space(4.0);
            match &block.content {
                Content::Text { heading, spans } => {
                    let size = [14.0, 28.0, 24.0, 20.0, 18.0, 16.0, 14.0][usize::from(*heading)];
                    text_ui(ui, path, spans, size, *heading != 0, egui::Align::LEFT);
                }
                Content::Code { language, text } => {
                    egui::Frame::new()
                        .fill(ui.visuals().faint_bg_color)
                        .inner_margin(8.0)
                        .show(ui, |ui| {
                            if !language.is_empty() {
                                selectable_label(ui, RichText::new(language).weak());
                            }
                            selectable_label(ui, RichText::new(text.trim_end_matches('\n')).monospace());
                        });
                }
                Content::Table { align, header, cells } => {
                    if !cells.is_empty() {
                        let bg = ui.visuals().faint_bg_color;
                        egui::Frame::new()
                            .fill(if *header { bg } else { Color32::TRANSPARENT })
                            .inner_margin(4.0)
                            .show(ui, |ui| {
                                ui.columns(cells.len(), |columns| {
                                    for ((ui, cell), alignment) in columns.iter_mut().zip(cells).zip(align.iter()) {
                                        let alignment = match alignment {
                                            pulldown_cmark::Alignment::Center => egui::Align::Center,
                                            pulldown_cmark::Alignment::Right => egui::Align::RIGHT,
                                            _ => egui::Align::LEFT,
                                        };
                                        text_ui(ui, path, cell, 13.0, *header, alignment);
                                    }
                                });
                            });
                        ui.separator();
                    }
                }
                Content::Rule => {
                    ui.separator();
                }
                Content::Image { url, alt } => image_ui(ui, path, url, alt, images),
            }
            ui.add_space(if block.indent != 0 || matches!(block.content, Content::Table { .. }) {
                2.0
            } else {
                7.0
            });
        });
    });
    for i in 0..block.quotes.min(5) {
        let x = top.x + (i * 14 + 4) as f32;
        ui.painter().vline(
            x,
            top.y..=ui.cursor().min.y,
            egui::Stroke::new(2.0, ui.visuals().widgets.noninteractive.bg_stroke.color),
        );
    }
}

fn image_ui(ui: &mut egui::Ui, doc: &Path, url: &str, alt: &str, images: &mut Images) {
    let label = if alt.is_empty() { url } else { alt };
    let Some(file) = crate::jira::local_path(doc, url) else {
        // Web images aren't downloaded: show a link.
        if ui.link(format!("{} {label}", ic::ARROW_SQUARE_OUT)).on_hover_text(url).clicked() {
            ui.ctx().open_url(egui::OpenUrl::new_tab(url));
        }
        return;
    };
    match images.get(&ui.ctx().clone(), &file) {
        Image::Loading(..) => {
            ui.weak(format!("Loading {label}…"));
        }
        Image::Failed(err, ..) => {
            ui.colored_label(ui.visuals().warn_fg_color, format!("{} {label}: {err}", ic::WARNING))
                .on_hover_text(file.display().to_string());
        }
        Image::Ready(texture) => {
            let size = texture.size_vec2() / ui.ctx().pixels_per_point();
            let size = size * (ui.available_width() / size.x).min(1.0);
            let response = ui
                .add(egui::Image::new((texture.id(), size)).sense(egui::Sense::click()))
                .on_hover_cursor(egui::CursorIcon::Copy)
                .on_hover_text(format!("{label}\nClick to copy the image, right-click for more"));
            if response.clicked() {
                images.action = Some((ImageAction::Copy, file.clone()));
            }
            response.context_menu(|ui| {
                for (action, label, hint) in [
                    (
                        ImageAction::Copy,
                        "Copy image",
                        "The picture itself: pasting it into Jira attaches and shows it",
                    ),
                    (
                        ImageAction::CopyFile,
                        "Copy image file",
                        "The file, to attach it or paste it in a folder",
                    ),
                    (
                        ImageAction::CopyAll,
                        "Copy all images of this note",
                        "Every image file the note shows",
                    ),
                    (ImageAction::Open, "Open image", "In the system's image viewer"),
                ] {
                    if ui.button(label).on_hover_text(hint).clicked() {
                        images.action = Some((action, file.clone()));
                        ui.close();
                    }
                }
            });
        }
    }
}

fn text_ui(ui: &mut egui::Ui, path: &Path, spans: &[Span], size: f32, strong: bool, align: egui::Align) {
    let visuals = ui.visuals();
    let mut layout = LayoutJob::default();
    layout.wrap.max_width = ui.available_width().max(1.0);
    layout.halign = align;
    let mut links = Vec::new();
    let mut end = 0;
    for span in spans {
        let bold = strong || span.style.bold;
        let mut format = egui::TextFormat {
            font_id: if span.style.code {
                egui::FontId::monospace(size)
            } else {
                egui::FontId::proportional(size)
            },
            color: if bold { visuals.strong_text_color() } else { visuals.text_color() },
            italics: span.style.italic,
            background: if span.style.code {
                visuals.code_bg_color
            } else {
                Color32::TRANSPARENT
            },
            ..Default::default()
        };
        if bold {
            format.coords.push(b"wght", 700.0);
        }
        if span.style.strike {
            format.strikethrough = egui::Stroke::new(1.0, format.color);
        }
        if let Some(link) = &span.style.link {
            format.color = visuals.hyperlink_color;
            format.underline = egui::Stroke::new(1.0, visuals.hyperlink_color);
            links.push((end..end + span.text.chars().count(), link));
        }
        end += span.text.chars().count();
        layout.append(&span.text, 0.0, format);
    }
    let galley = ui.painter().layout_job(layout);
    // Click and drag: drag selects the text (across blocks), a click opens a link.
    let sense = egui::Sense::click_and_drag() - egui::Sense::FOCUSABLE;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(ui.available_width(), galley.size().y), sense);
    let pos = egui::pos2(
        align.align_size_within_range(galley.size().x, rect.x_range()).min - galley.rect.min.x,
        rect.top(),
    );
    if let Some(pointer) = response.hover_pos() {
        let cursor = galley.cursor_from_pos(pointer - pos);
        if let Some((_, link)) = links.iter().find(|(range, _)| range.contains(&cursor.index.0)) {
            let clicked = response.clicked();
            response
                .clone()
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(link.as_str());
            if clicked && let Some(url) = preview_link(path, link) {
                ui.ctx().open_url(egui::OpenUrl::new_tab(url));
            }
        }
    }
    let response = if links.is_empty() {
        response.on_hover_cursor(egui::CursorIcon::Text)
    } else {
        response
    };
    egui::text_selection::LabelSelectionState::label_text_selection(
        ui,
        &response,
        pos,
        galley,
        ui.visuals().text_color(),
        egui::Stroke::NONE,
    );
}

fn preview_link(path: &Path, link: &str) -> Option<String> {
    let url = url::Url::parse(link)
        .ok()
        .or_else(|| url::Url::from_file_path(path).ok()?.join(link).ok())?;
    matches!(url.scheme(), "http" | "https" | "mailto" | "file").then(|| url.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_retries_pause_without_focus_and_back_off() {
        let ctx = egui::Context::default();
        let mut images = Images::default();
        let path = Path::new("missing-preview-test.png");
        let delay = Duration::from_secs(1);
        images
            .map
            .insert(path.to_owned(), Image::Failed("missing".into(), Instant::now() - delay, delay));
        for focused in [false, true] {
            let mut raw = egui::RawInput {
                focused,
                ..Default::default()
            };
            raw.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().focused = Some(focused);
            let mut output = ctx.run_ui(raw, |ui| {
                let image = images.get(ui.ctx(), path);
                if focused {
                    assert!(matches!(image, Image::Loading(_, d) | Image::Failed(_, _, d) if *d == delay * 2));
                } else {
                    assert!(matches!(image, Image::Failed(_, _, d) if *d == delay));
                }
            });
            output.textures_delta.clear();
        }
    }

    #[test]
    fn edited_block_source_lines() {
        let text = "# Title\n\nOne\ntwo\n\n- [ ] task\n- done\n";
        let blocks = markdown::parse(text);
        let lines: Vec<_> = (0..blocks.len()).map(|i| block_lines(&blocks, i, text)).collect();
        assert_eq!(lines, [0..1, 2..4, 5..6, 6..7]);
        assert_eq!(&text[line_bytes(text, 2..4).unwrap()], "One\ntwo");
        assert_eq!(&text[line_bytes(text, 6..7).unwrap()], "- done");
        assert_eq!(&"a\nb"[line_bytes("a\nb", 1..2).unwrap()], "b");
        assert_eq!(line_bytes(text, 40..41), None);
    }

    #[test]
    fn task_boxes_toggle() {
        assert_eq!(toggle_task("- [ ] buy [x] milk").as_deref(), Some("- [x] buy [x] milk"));
        assert_eq!(toggle_task("  * [X] done").as_deref(), Some("  * [ ] done"));
        assert_eq!(toggle_task("plain"), None);
    }

    #[test]
    fn right_click_on_an_image_offers_copy() {
        let dir = std::env::temp_dir().join(format!("edittr-preview-menu-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("images")).unwrap();
        let file = dir.join("images/shot.png");
        image::save_buffer(&file, &[255u8; 3000 * 2 * 4], 3000, 2, image::ColorType::Rgba8).unwrap();
        // Copy image takes the whole picture, not the preview's scaled-down copy.
        assert_eq!(clipboard_image(&file).unwrap().width, 3000);

        let ctx = egui::Context::default();
        let texture = ctx.load_texture("shot", egui::ColorImage::filled([200, 100], Color32::RED), Default::default());
        let mut images = Images::default();
        images.map.insert(file.clone(), Image::Ready(texture));
        let doc = dir.join("note.md");
        let mut rect = egui::Rect::NOTHING;
        let frame = |events: Vec<egui::Event>, images: &mut Images, rect: &mut egui::Rect| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 400.0))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    *rect = ui.scope(|ui| image_ui(ui, &doc, "images/shot.png", "shot", images)).response.rect;
                },
            );
            output.textures_delta.clear();
            output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(text) => Some((text.galley.text().to_owned(), text.visual_bounding_rect())),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let click = |pos: egui::Pos2, button: egui::PointerButton| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed: true,
                    modifiers: Default::default(),
                },
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed: false,
                    modifiers: Default::default(),
                },
            ]
        };
        frame(vec![], &mut images, &mut rect);
        // A click copies the image.
        frame(click(rect.center(), egui::PointerButton::Primary), &mut images, &mut rect);
        assert_eq!(images.action.take(), Some((ImageAction::Copy, file.clone())));
        frame(vec![], &mut images, &mut rect);
        frame(click(rect.center(), egui::PointerButton::Secondary), &mut images, &mut rect);
        let texts = frame(vec![], &mut images, &mut rect);
        let (_, button) = texts.iter().find(|(text, _)| text == "Copy image").expect("menu shows Copy image");
        assert!(texts.iter().any(|(text, _)| text == "Copy image file"));
        let at = button.center();
        frame(click(at, egui::PointerButton::Primary), &mut images, &mut rect);
        assert_eq!(images.action, Some((ImageAction::Copy, file)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn renders_visible_blocks_after_a_source_position_jump() {
        let text = (0..500).map(|i| format!("Paragraph {i:03}\n\n")).collect::<String>();
        let position = 400.0;
        let mut preview = Preview {
            version: Some(0),
            blocks: markdown::parse(&text),
            reveal: Some(position),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let mut frame = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(420.0, 260.0))),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    assert!(preview.show(ui, Path::new("sample.md"), &text, 0).is_none());
                });
            },
        );
        let labels: Vec<_> = frame
            .shapes
            .iter()
            .filter_map(|paint| match &paint.shape {
                egui::Shape::Text(text) => Some(text.galley.text()),
                _ => None,
            })
            .collect();
        assert!(labels.contains(&"Paragraph 200"));
        assert!(!labels.contains(&"Paragraph 000"));
        assert!(labels.len() < 40);
        frame.textures_delta.clear();
    }

    #[test]
    fn selection_survives_scrolling() {
        let table = (0..300).map(|i| format!("| name {i:03} | value {i:03} |\n")).collect::<String>();
        let table = format!("| a | b |\n|---|---|\n{table}");
        let code = (0..150).map(|i| format!("```c\nname {i:03}\n```\n\n")).collect::<String>();
        for (text, pages) in [(&table, 20), (&code, 20)] {
            // Down while dragging, then up and down again after the release.
            let mut preview = Preview {
                version: Some(0),
                blocks: markdown::parse(text),
                ..Default::default()
            };
            let ctx = egui::Context::default();
            let mut time = 0.0;
            let mut frame = |events: Vec<egui::Event>| {
                time += 0.1;
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(420.0, 260.0))),
                        time: Some(time),
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        egui::CentralPanel::default().show(ui, |ui| preview.show(ui, Path::new("sample.md"), text, 0));
                    },
                );
                output.textures_delta.clear();
                let texts: Vec<_> = output
                    .shapes
                    .iter()
                    .filter(|clipped| clipped.clip_rect.is_positive())
                    .filter_map(|clipped| match &clipped.shape {
                        egui::Shape::Text(text) => Some((text.galley.text().to_owned(), text.visual_bounding_rect())),
                        _ => None,
                    })
                    .collect();
                let copied = output.platform_output.commands.iter().find_map(|command| match command {
                    egui::OutputCommand::CopyText(text) => Some(text.clone()),
                    _ => None,
                });
                (texts, copied)
            };
            let button = |pos, pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            let wheel = |y| egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, y),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: Default::default(),
            };
            frame(vec![]);
            let (texts, _) = frame(vec![]);
            let start = texts.iter().find(|(text, _)| text == "name 001").unwrap().1.left_center();
            frame(vec![egui::Event::PointerMoved(start)]);
            frame(vec![button(start, true)]);
            let pos = start + egui::vec2(25.0, 60.0);
            frame(vec![egui::Event::PointerMoved(pos)]);
            for _ in 0..pages {
                frame(vec![wheel(-200.0)]);
            }
            for _ in 0..10 {
                frame(vec![]);
            }
            frame(vec![button(pos, false)]);
            let (_, copied) = frame(vec![egui::Event::Copy]);
            let expected = copied.expect("selected while scrolling");
            let names: Vec<usize> = expected
                .lines()
                .filter_map(|line| line.strip_prefix("name ")?.get(..3)?.parse().ok())
                .collect();
            assert!(names.len() > 50, "{expected}");
            assert!(names.iter().copied().eq(1..=names.len()), "{names:?}");
            for direction in [200.0, -200.0] {
                for _ in 0..60 {
                    frame(vec![wheel(direction)]);
                }
                let (texts, copied) = frame(vec![egui::Event::Copy]);
                assert_eq!(copied.as_deref(), Some(expected.as_str()));
                assert!(texts.len() < 80, "{}", texts.len());
            }
            // A click elsewhere ends the selection and what was kept for it.
            frame(vec![button(pos, true)]);
            frame(vec![button(pos, false)]);
            let (_, copied) = frame(vec![egui::Event::Copy]);
            assert_ne!(copied, Some(expected));
        }
    }
}
