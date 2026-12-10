use super::*;
use crate::hex::{self, Matches, Pair, Pattern, ROW_BYTES, Source, Summary};
use std::{fmt::Write as _, io, ops::Range, sync::atomic::AtomicU64};

const ROW_SIZE: u64 = ROW_BYTES as u64;
// A page keeps egui's f32 scroll coordinates precise even for multi-gigabyte files.
const PAGE_ROWS: u64 = 65_536;
const WINDOW_ROWS: u64 = 128;

struct Window {
    rows: Range<u64>,
    left: Vec<u8>,
    right: Vec<u8>,
}

impl Window {
    fn row(&self, row: u64) -> Option<(&[u8], &[u8])> {
        if !self.rows.contains(&row) {
            return None;
        }
        let i = ((row - self.rows.start) * ROW_SIZE) as usize;
        let part = |len: usize| i.min(len)..(i + ROW_BYTES).min(len);
        Some((&self.left[part(self.left.len())], &self.right[part(self.right.len())]))
    }
}

pub(super) struct Viewer {
    pub path: PathBuf,
    pub title: String,
    pair: Pair,
    labels: Option<(String, String)>,
    summary: Option<Summary>,
    summary_rx: Option<Receiver<io::Result<Summary>>>,
    nav_rx: Option<Receiver<io::Result<Option<u64>>>>,
    window_rx: Option<Receiver<io::Result<Window>>>,
    copy_rx: Option<Receiver<io::Result<String>>>,
    cancel: Arc<AtomicBool>,
    window: Option<Window>,
    error: Option<String>,
    page: u64,
    top: u64,
    jump: Option<u64>,
    cursor: Option<u64>,
    selection: Option<(u64, u64, bool)>,
    dragging: bool,
    /// A decoded firmware image (Intel HEX / S-record): addresses of the laid-out bytes.
    map: Option<Arc<crate::firmware::Map>>,
    find: HexFind,
}

/// Ctrl+F in a hex view: hex bytes (spaced or not, `??` = any byte) or text, found on a worker.
#[derive(Default)]
struct HexFind {
    open: bool,
    focus: bool,
    query: String,
    /// Text instead of hex bytes.
    text: bool,
    case_sensitive: bool,
    /// Search the right side of a comparison.
    right: bool,
    /// What `matches` (or the running search) were found for.
    searched: Option<(Pattern, bool)>,
    matches: Option<Matches>,
    error: Option<String>,
    rx: Option<Receiver<io::Result<Matches>>>,
    cancel: Arc<AtomicBool>,
    progress: Arc<AtomicU64>,
    /// Go to the first match after the cursor when the results arrive.
    reveal: bool,
    /// The field had focus last frame (egui drops focus on Escape before the bar sees the key).
    had_focus: bool,
}

impl HexFind {
    fn pattern(&self) -> Result<Pattern, String> {
        if self.text {
            Ok(Pattern::text(&self.query, self.case_sensitive))
        } else {
            Pattern::hex(&self.query)
        }
    }

    /// The match covering `offset` on `side` (all matches have the pattern's length).
    fn covers(&self, offset: u64, side: bool) -> bool {
        let (Some((pattern, right)), Some(matches)) = (&self.searched, &self.matches) else {
            return false;
        };
        if *right != side || self.rx.is_some() {
            return false;
        }
        let i = matches.offsets.partition_point(|&o| o <= offset);
        i > 0 && offset < matches.offsets[i - 1] + pattern.len() as u64
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.find.cancel.store(true, Ordering::Relaxed);
    }
}

impl Viewer {
    pub(super) fn file(path: PathBuf, source: Source) -> Self {
        let title = format!("{} (Hex)", dir_name(&path));
        Self::new(
            path,
            title,
            Pair {
                left: source,
                right: Source::empty(),
            },
            None,
        )
    }

    /// A firmware image decoded from `path`, shown at its real addresses.
    pub(super) fn firmware(path: PathBuf, source: Source, map: crate::firmware::Map) -> Self {
        let title = format!("{} (Memory)", dir_name(&path));
        let mut view = Self::new(
            path,
            title,
            Pair {
                left: source,
                right: Source::empty(),
            },
            None,
        );
        view.map = Some(Arc::new(map));
        view
    }

    pub(super) fn is_firmware_of(&self, path: &Path) -> bool {
        self.map.is_some() && self.path == path
    }

    /// The laid-out offset for a number typed in Go to (an address for a firmware image).
    pub(super) fn offset_for(&self, value: u64) -> Option<u64> {
        match &self.map {
            Some(map) => map.offset_of(value),
            None => (value < self.size()).then_some(value),
        }
    }

    pub(super) fn goto_hint(&self) -> String {
        match &self.map {
            Some(map) => {
                let (first, last) = (map.segments().first(), map.segments().last());
                match (first, last) {
                    (Some(a), Some(b)) => format!("Address (0x{:X}–0x{:X}), decimal or hex", a.address(), b.address() + b.len() - 1),
                    _ => "Address".into(),
                }
            }
            None => format!("Byte offset (0–0x{:X}), decimal or hex", self.size().saturating_sub(1)),
        }
    }

    pub(super) fn comparison(path: PathBuf, title: String, pair: Pair, labels: (String, String), ctx: &egui::Context) -> Self {
        let mut view = Self::new(path, title, pair, Some(labels));
        let (pair, cancel) = (view.pair.clone(), view.cancel.clone());
        view.summary_rx = Some(background(ctx, move || pair.summarize(&cancel)));
        view
    }

    fn new(path: PathBuf, title: String, pair: Pair, labels: Option<(String, String)>) -> Self {
        Self {
            path,
            title,
            pair,
            labels,
            summary: None,
            summary_rx: None,
            nav_rx: None,
            window_rx: None,
            copy_rx: None,
            cancel: Default::default(),
            window: None,
            error: None,
            page: 0,
            top: 0,
            jump: None,
            cursor: None,
            selection: None,
            dragging: false,
            map: None,
            find: HexFind::default(),
        }
    }

    #[cfg(feature = "tour")]
    pub(super) fn loading(&self) -> bool {
        self.summary_rx.is_some() || self.window_rx.is_some()
    }

    pub(super) fn comparing(&self) -> bool {
        self.labels.is_some()
    }

    pub(super) fn is_file(&self, path: &Path) -> bool {
        self.labels.is_none() && self.map.is_none() && self.path == path
    }

    pub(super) fn size(&self) -> u64 {
        self.pair.size()
    }

    pub(super) fn go_to(&mut self, offset: u64) {
        if offset < self.size() {
            self.page = offset / ROW_SIZE / PAGE_ROWS;
            self.jump = Some(offset / ROW_SIZE);
            self.cursor = Some(offset);
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        match receive(&mut self.summary_rx) {
            Some(Ok(summary)) => {
                self.summary = Some(summary);
                if self.cursor.is_none()
                    && let Some(first) = summary.first
                {
                    self.go_to(first);
                }
            }
            Some(Err(err)) => self.error = Some(err.to_string()),
            None => {}
        }
        match receive(&mut self.window_rx) {
            Some(Ok(window)) => self.window = Some(window),
            Some(Err(err)) => self.error = Some(err.to_string()),
            None => {}
        }
        match receive(&mut self.nav_rx) {
            Some(Ok(Some(offset))) => self.go_to(offset),
            Some(Err(err)) => self.error = Some(err.to_string()),
            _ => {}
        }
        match receive(&mut self.copy_rx) {
            Some(Ok(text)) => ctx.copy_text(text),
            Some(Err(err)) => self.error = Some(err.to_string()),
            None => {}
        }
        match receive(&mut self.find.rx) {
            Some(Ok(matches)) => {
                self.find.matches = Some(matches);
                if std::mem::take(&mut self.find.reveal) {
                    self.step_match(false, true);
                }
            }
            Some(Err(err)) => self.find.error = Some(err.to_string()),
            None => {}
        }
    }

    /// Ctrl+F: open the find bar, seeded with the selected bytes when they're loaded (up to 64).
    pub(super) fn open_find(&mut self) {
        self.find.open = true;
        self.find.focus = true;
        if let Some((a, b, right)) = self.selection
            && a.abs_diff(b) < 64
            && let Some(window) = &self.window
        {
            let bytes = if right { &window.right } else { &window.left };
            let start = window.rows.start * ROW_SIZE;
            let (lo, hi) = (a.min(b), a.max(b));
            if lo >= start
                && let Some(bytes) = bytes.get((lo - start) as usize..=(hi - start) as usize)
            {
                self.find.query = hex::hex_string(bytes);
                self.find.text = false;
                self.find.right = right;
            }
        }
    }

    /// Search again when the query, mode or side changed (cancelling a running search).
    fn refresh_find(&mut self, ctx: &egui::Context) {
        let pattern = match self.find.pattern() {
            Ok(pattern) => pattern,
            Err(err) => {
                self.find.cancel.store(true, Ordering::Relaxed);
                (self.find.rx, self.find.matches, self.find.searched) = (None, None, None);
                self.find.error = Some(err);
                return;
            }
        };
        let right = self.find.right && self.comparing();
        if self.find.searched.as_ref() == Some(&(pattern.clone(), right)) {
            return;
        }
        self.find.cancel.store(true, Ordering::Relaxed);
        self.find.error = None;
        self.find.matches = None;
        self.find.rx = None;
        self.find.searched = Some((pattern.clone(), right));
        if pattern.is_empty() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicU64::new(0));
        (self.find.cancel, self.find.progress) = (cancel.clone(), progress.clone());
        self.find.reveal = true;
        let source = if right { &self.pair.right } else { &self.pair.left }.clone();
        let map = self.map.clone();
        let len = pattern.len() as u64;
        self.find.rx = Some(background(ctx, move || {
            // A firmware image's gaps between blocks are padding, not data.
            let keep = |offset: u64| map.as_ref().is_none_or(|map| (offset..offset + len).all(|o| map.present(o)));
            source.find_all(&pattern, keep, &cancel, &progress)
        }));
    }

    /// Select the next (or previous) match from the cursor, wrapping around. `at_cursor`
    /// accepts a match starting at the cursor (the first reveal).
    fn step_match(&mut self, backwards: bool, at_cursor: bool) {
        let (Some(matches), Some((pattern, right))) = (&self.find.matches, &self.find.searched) else {
            return;
        };
        let offsets = &matches.offsets;
        if offsets.is_empty() {
            return;
        }
        let from = self.cursor.unwrap_or(self.top.saturating_mul(ROW_SIZE));
        let i = if backwards {
            offsets.partition_point(|&o| o < from).checked_sub(1).unwrap_or(offsets.len() - 1)
        } else {
            let i = offsets.partition_point(|&o| if at_cursor { o < from } else { o <= from });
            if i == offsets.len() { 0 } else { i }
        };
        let (offset, last, right) = (offsets[i], offsets[i] + pattern.len() as u64 - 1, *right);
        self.go_to(offset);
        self.selection = Some((offset, last, right));
    }

    /// The match number (1-based) at the cursor, if the cursor is on a match start.
    fn current_match(&self) -> Option<usize> {
        let offsets = &self.find.matches.as_ref()?.offsets;
        let cursor = self.cursor?;
        offsets.binary_search(&cursor).ok().map(|i| i + 1)
    }

    fn find_bar(&mut self, ui: &mut egui::Ui) {
        let id = ui.make_persistent_id(("hex-find", &self.path, &self.title));
        let focused = ui.memory(|m| m.has_focus(id));
        let (mut step, mut close) = (None, false);
        ui.input_mut(|i| {
            if i.consume_key(Modifiers::SHIFT, Key::F3) || (focused && i.consume_key(Modifiers::SHIFT, Key::Enter)) {
                step = Some(true);
            } else if i.consume_key(Modifiers::NONE, Key::F3) || (focused && i.consume_key(Modifiers::NONE, Key::Enter)) {
                step = Some(false);
            }
            close = (focused || self.find.had_focus) && i.consume_key(Modifiers::NONE, Key::Escape);
        });
        ui.horizontal_wrapped(|ui| {
            let hint = if self.find.text {
                "Find text"
            } else {
                "Find hex: DE AD BE EF, DEADBEEF or DEADB (? = any digit)"
            };
            let field = ui.add(
                egui::TextEdit::singleline(&mut self.find.query)
                    .id(id)
                    .font(egui::TextStyle::Monospace)
                    .desired_width(300.0)
                    .hint_text(hint),
            );
            if std::mem::take(&mut self.find.focus) {
                super::tab_field::focus_all(ui.ctx(), id, &self.find.query);
            }
            self.find.had_focus = field.has_focus();
            if ui
                .selectable_label(!self.find.text, "Hex")
                .on_hover_text("Find bytes written in hex, with or without spaces; an odd last digit matches the high digit of the next byte, ? any digit")
                .clicked()
            {
                self.find.text = false;
            }
            if ui
                .selectable_label(self.find.text, "Text")
                .on_hover_text("Find text (UTF-8)")
                .clicked()
            {
                self.find.text = true;
            }
            if self.find.text {
                toggle(ui, &mut self.find.case_sensitive, "Aa", "Match case");
            }
            if let Some((left, right)) = &self.labels {
                ui.separator();
                ui.selectable_value(&mut self.find.right, false, left.as_str())
                    .on_hover_text("Find in the left file");
                ui.selectable_value(&mut self.find.right, true, right.as_str())
                    .on_hover_text("Find in the right file");
            }
            self.refresh_find(ui.ctx());
            let ready = self.find.matches.as_ref().is_some_and(|m| !m.offsets.is_empty());
            for (back, icon, tip) in [
                (true, ic::ARROW_UP, "Previous match (Shift+Enter / Shift+F3)"),
                (false, ic::ARROW_DOWN, "Next match (Enter / F3)"),
            ] {
                if ui.add_enabled(ready, egui::Button::new(icon).small()).on_hover_text(tip).clicked() {
                    step = Some(back);
                }
            }
            if let Some(err) = &self.find.error {
                ui.colored_label(ui.visuals().error_fg_color, err);
            } else if self.find.rx.is_some() {
                let done = self.find.progress.load(Ordering::Relaxed) as f64;
                let size = if self.find.right {
                    self.pair.right.size
                } else {
                    self.pair.left.size
                }
                .max(1) as f64;
                ui.weak(format!("Finding… {:.0}%", done / size * 100.0));
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
            } else if let Some(matches) = &self.find.matches {
                let more = if matches.truncated { "+" } else { "" };
                match (matches.offsets.len(), self.current_match()) {
                    (0, _) => ui.weak("No matches"),
                    (n, Some(i)) => ui.weak(format!("{i} of {n}{more}")),
                    (n, None) => ui.weak(format!("{n}{more} matches")),
                };
            }
            close |= ui.small_button(ic::X).on_hover_text("Close find (Esc)").clicked();
        });
        if let Some(back) = step {
            self.step_match(back, false);
            if focused {
                ui.memory_mut(|m| m.request_focus(id));
            }
        }
        if close {
            self.find.open = false;
            self.find.cancel.store(true, Ordering::Relaxed);
            (self.find.rx, self.find.matches, self.find.searched) = (None, None, None);
        }
    }

    fn request(&mut self, rows: Range<u64>, ctx: &egui::Context) {
        if rows.is_empty()
            || self.error.is_some()
            || self.window_rx.is_some()
            || self
                .window
                .as_ref()
                .is_some_and(|w| w.rows.start <= rows.start && w.rows.end >= rows.end)
        {
            return;
        }
        let rows = rows.start.saturating_sub(WINDOW_ROWS)..(rows.end + WINDOW_ROWS).min(self.size().div_ceil(ROW_SIZE));
        let pair = self.pair.clone();
        self.window_rx = Some(background(ctx, move || {
            let range = rows.start * ROW_SIZE..rows.end.saturating_mul(ROW_SIZE);
            Ok(Window {
                rows,
                left: pair.left.read(range.clone())?,
                right: pair.right.read(range)?,
            })
        }));
    }

    fn navigate(&mut self, backwards: bool, ctx: &egui::Context) {
        let Some(summary) = self.summary else { return };
        let from = self.cursor.unwrap_or(self.top.saturating_mul(ROW_SIZE));
        if !backwards && let Some(offset) = summary.first.filter(|&first| from < first) {
            self.go_to(offset);
            return;
        }
        let (pair, cancel) = (self.pair.clone(), self.cancel.clone());
        self.nav_rx = Some(background(ctx, move || pair.navigate(from, backwards, &cancel)));
    }

    fn copy(&mut self, hex: bool, ctx: &egui::Context) {
        let Some((a, b, right)) = self.selection else { return };
        let source = if right { &self.pair.right } else { &self.pair.left }.clone();
        self.copy_rx = Some(background(ctx, move || {
            let bytes = source.read(a.min(b)..a.max(b).saturating_add(1))?;
            Ok(if hex {
                hex::hex_string(&bytes)
            } else {
                String::from_utf8_lossy(&bytes).into_owned()
            })
        }));
    }

    fn page_by(&mut self, direction: i64) {
        self.page = self.page.saturating_add_signed(direction);
        self.jump = Some(self.page * PAGE_ROWS);
        self.cursor = None;
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui) {
        let total_rows = self.size().div_ceil(ROW_SIZE);
        let pages = total_rows.div_ceil(PAGE_ROWS);
        ui.horizontal_wrapped(|ui| {
            if self.labels.is_some() {
                match self.summary {
                    Some(Summary {
                        count, first: Some(first), ..
                    }) => ui.label(format!("{count} bytes differ, first difference at 0x{first:X}")),
                    Some(_) => ui.label("0 bytes differ"),
                    None => ui.weak("Scanning byte differences…"),
                };
                let from = self.cursor.unwrap_or(self.top.saturating_mul(ROW_SIZE));
                let enabled = self.nav_rx.is_none();
                let prev = enabled && self.summary.and_then(|s| s.first).is_some_and(|i| i < from);
                let next = enabled && self.summary.and_then(|s| s.last).is_some_and(|i| i > from);
                if ui
                    .add_enabled(prev, egui::Button::new(ic::ARROW_UP))
                    .on_hover_text("Previous difference")
                    .clicked()
                {
                    self.navigate(true, ui.ctx());
                }
                if ui
                    .add_enabled(next, egui::Button::new(ic::ARROW_DOWN))
                    .on_hover_text("Next difference")
                    .clicked()
                {
                    self.navigate(false, ui.ctx());
                }
            } else if let Some(map) = self.map.clone() {
                let segments = map.segments();
                let mut text = format!(
                    "{} · {} data bytes in {} block{}",
                    map.format.name(),
                    map.data_bytes(),
                    segments.len(),
                    if segments.len() == 1 { "" } else { "s" }
                );
                if let Some(start) = map.start {
                    let _ = write!(text, " · entry 0x{start:X}");
                }
                ui.label(text);
                let from = self.cursor.unwrap_or(self.top.saturating_mul(ROW_SIZE));
                let current = segments.partition_point(|s| s.offset <= from).saturating_sub(1);
                let describe =
                    |s: &crate::firmware::Segment| format!("0x{:08X}–0x{:08X} ({} bytes)", s.address(), s.address() + s.len() - 1, s.len());
                if let Some(selected) = segments.get(current) {
                    let mut jump = None;
                    egui::ComboBox::from_id_salt(("firmware-block", &self.path))
                        .selected_text(describe(selected))
                        .show_ui(ui, |ui| {
                            for (i, segment) in segments.iter().enumerate() {
                                if ui.selectable_label(i == current, describe(segment)).clicked() {
                                    jump = Some(segment.data.start);
                                }
                            }
                        })
                        .response
                        .on_hover_text("Data blocks: pick one to go to it");
                    if let Some(offset) = jump {
                        self.go_to(offset);
                    }
                }
            } else {
                ui.label(format!("{} bytes", self.size()));
            }
            ui.weak(if self.map.is_some() {
                "Ctrl+G to go to address"
            } else {
                "Ctrl+G to go to offset"
            });
            if pages > 1 {
                ui.separator();
                if ui
                    .add_enabled(self.page > 0, egui::Button::new(ic::CARET_LEFT))
                    .on_hover_text("Previous page")
                    .clicked()
                {
                    self.page_by(-1);
                }
                ui.label(format!("Page {} / {pages}", self.page + 1));
                if ui
                    .add_enabled(self.page + 1 < pages, egui::Button::new(ic::CARET_RIGHT))
                    .on_hover_text("Next page")
                    .clicked()
                {
                    self.page_by(1);
                }
            }
        });
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        if self.find.open {
            self.find_bar(ui);
        }
        if let Some((a, b, _)) = self.selection {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("{} bytes selected", a.abs_diff(b) + 1));
                let ready = self.copy_rx.is_none();
                if ui.add_enabled(ready, egui::Button::new("Copy as hex")).clicked() {
                    self.copy(true, ui.ctx());
                }
                if ui.add_enabled(ready, egui::Button::new("Copy as text")).clicked() {
                    self.copy(false, ui.ctx());
                }
            });
        }
        ui.separator();

        let page_start = self.page * PAGE_ROWS;
        let row_count = total_rows.saturating_sub(page_start).min(PAGE_ROWS) as usize;
        let height = 18.0;
        let header = self.labels.as_ref().map(|_| {
            ui.allocate_exact_size(egui::vec2(ui.available_width(), height), egui::Sense::hover())
                .0
        });
        let mut area = egui::ScrollArea::both()
            .id_salt(("hex", &self.path, &self.title))
            .auto_shrink([false, false]);
        if let Some(row) = self.jump.take() {
            area = area.vertical_scroll_offset(row.saturating_sub(page_start) as f32 * (height + ui.spacing().item_spacing.y));
        }
        let font = egui::FontId::monospace(12.0);
        let char_width = ui.fonts_mut(|fonts| fonts.glyph_width(&font, '0'));
        let gap = if self.labels.is_some() { SIDE_GAP } else { 0 };
        let side_width = (OFFSET_WIDTH + ROW_BYTES * 4 + 3 + gap) as f32 * char_width;
        let width = side_width * if self.labels.is_some() { 2.0 } else { 1.0 };
        let (dragging, pos) = ui.input(|i| (i.pointer.primary_down(), i.pointer.interact_pos()));
        if !dragging {
            self.dragging = false;
        }
        let output = area.show_rows(ui, height, row_count, |ui, range| {
            let rows = page_start + range.start as u64..page_start + range.end as u64;
            for row in rows.clone() {
                let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click_and_drag());
                let Some((left, right)) = self.window.as_ref().and_then(|w| w.row(row)) else {
                    ui.painter().text(
                        rect.left_center(),
                        egui::Align2::LEFT_CENTER,
                        format!("{:0OFFSET_WIDTH$X}", self.shown_address(row * ROW_SIZE)),
                        font.clone(),
                        ui.visuals().weak_text_color(),
                    );
                    continue;
                };
                let offset = row * ROW_SIZE;
                let compare = self.labels.is_some();
                let mut job = egui::text::LayoutJob::default();
                let mut diff = [false; ROW_BYTES];
                if compare {
                    for range in hex::diff_ranges(left, right) {
                        diff[range].fill(true);
                    }
                }
                for (right_side, bytes) in [(false, left), (true, right)].into_iter().take(if compare { 2 } else { 1 }) {
                    self.append_row(ui, &mut job, &font, offset, right_side, bytes, &diff);
                    if compare && !right_side {
                        job.append(
                            &" ".repeat(SIDE_GAP),
                            0.0,
                            egui::TextFormat::simple(font.clone(), Color32::TRANSPARENT),
                        );
                    }
                }
                if self.map.as_ref().is_some_and(|map| map.starts_segment(offset)) {
                    let y = rect.top() - ui.spacing().item_spacing.y / 2.0;
                    ui.painter().hline(
                        rect.x_range(),
                        y,
                        egui::Stroke::new(1.0, ui.visuals().warn_fg_color.gamma_multiply(0.6)),
                    );
                }
                let galley = ui.painter().layout_job(job);
                ui.painter().galley(
                    egui::pos2(rect.left(), rect.center().y - galley.size().y / 2.0),
                    galley,
                    ui.visuals().text_color(),
                );
                let can_track = response.clicked() || response.drag_started() || self.dragging && dragging;
                if can_track && let Some(pos) = pos.filter(|p| rect.contains(*p) && ui.clip_rect().contains(*p)) {
                    let x = pos.x - rect.left();
                    let right_side = compare && x >= side_width;
                    let x = if right_side { x - side_width } else { x };
                    let col = (x / char_width) as usize;
                    let ascii_start = OFFSET_WIDTH + ROW_BYTES * 3 + 3;
                    let byte = if col >= ascii_start {
                        Some(col - ascii_start)
                    } else if col >= OFFSET_WIDTH + 2 {
                        Some((col - OFFSET_WIDTH - 2) / 3)
                    } else {
                        None
                    };
                    let len = if right_side { right.len() } else { left.len() };
                    if let Some(i) = byte.filter(|&i| i < len) {
                        let byte = offset + i as u64;
                        let extend = self.dragging || ui.input(|i| i.modifiers.shift);
                        let anchor = match self.selection {
                            Some((anchor, _, side)) if extend && side == right_side => anchor,
                            _ => byte,
                        };
                        let selection = Some((anchor, byte, right_side));
                        if self.selection != selection {
                            self.selection = selection;
                            ui.ctx().request_repaint();
                        }
                        self.cursor = Some(byte);
                        self.dragging |= response.drag_started();
                    }
                }
                response.context_menu(|ui| {
                    if self.selection.is_some() && ui.button("Copy as hex").clicked() {
                        self.copy(true, ui.ctx());
                        ui.close();
                    }
                    if self.selection.is_some() && ui.button("Copy as text").clicked() {
                        self.copy(false, ui.ctx());
                        ui.close();
                    }
                });
            }
            rows
        });
        if let (Some(header), Some((left, right))) = (header, &self.labels) {
            let left_x = output.inner_rect.left() - output.state.clamped_offset().x;
            let painter = ui.painter_at(header);
            for (i, (name, size)) in [(left, self.pair.left.size), (right, self.pair.right.size)].into_iter().enumerate() {
                painter.text(
                    egui::pos2(left_x + i as f32 * side_width, header.center().y),
                    egui::Align2::LEFT_CENTER,
                    format!("{name} ({size} bytes)"),
                    font.clone(),
                    ui.visuals().strong_text_color(),
                );
            }
        }
        self.top = output.inner.start;
        self.request(output.inner, ui.ctx());
    }

    #[allow(clippy::too_many_arguments)]
    fn append_row(
        &self,
        ui: &egui::Ui,
        job: &mut egui::text::LayoutJob,
        font: &egui::FontId,
        offset: u64,
        side: bool,
        bytes: &[u8],
        diff: &[bool; ROW_BYTES],
    ) {
        let visuals = ui.visuals();
        let format = |color, background| egui::TextFormat {
            font_id: font.clone(),
            color,
            background,
            ..Default::default()
        };
        let normal = format(visuals.text_color(), Color32::TRANSPARENT);
        let weak = format(visuals.weak_text_color(), Color32::TRANSPARENT);
        job.append(&format!("{:0OFFSET_WIDTH$X}  ", self.shown_address(offset)), 0.0, weak.clone());
        let mut styles = Vec::with_capacity(ROW_BYTES);
        let ascii = hex::ascii(bytes);
        for (i, different) in diff.iter().copied().enumerate() {
            let at = offset + i as u64;
            let selected = self
                .selection
                .is_some_and(|(a, b, right)| side == right && (a.min(b)..=a.max(b)).contains(&at));
            let focused = self.cursor == Some(at);
            let style = if selected || focused {
                format(visuals.selection.stroke.color, visuals.selection.bg_fill)
            } else if self.find.open && self.find.covers(at, side) {
                format(visuals.text_color(), visuals.selection.bg_fill.gamma_multiply(0.45))
            } else if different {
                format(visuals.text_color(), visuals.warn_fg_color.gamma_multiply(0.29))
            } else {
                normal.clone()
            };
            let absent = self.map.as_ref().is_some_and(|map| !map.present(at));
            if absent && i < bytes.len() {
                // Not in the image (outside its blocks): no value.
                job.append("··", 0.0, if selected || focused { style.clone() } else { weak.clone() });
            } else if let Some(byte) = bytes.get(i) {
                let mut value = String::new();
                let _ = write!(value, "{byte:02X}");
                job.append(&value, 0.0, style.clone());
            } else {
                job.append("  ", 0.0, style.clone());
            }
            job.append(" ", 0.0, weak.clone());
            styles.push(style);
        }
        job.append(" ", 0.0, weak.clone());
        for (i, style) in styles.into_iter().enumerate() {
            let absent = self.map.as_ref().is_some_and(|map| !map.present(offset + i as u64));
            job.append(if absent { " " } else { ascii.get(i..i + 1).unwrap_or(" ") }, 0.0, style);
        }
    }

    /// The address shown for a byte offset: the firmware address, or the offset itself.
    fn shown_address(&self, offset: u64) -> u64 {
        self.map.as_ref().map_or(offset, |map| map.address(offset))
    }
}

/// Hex digits of the offset column (10: files up to 1 TB line up).
const OFFSET_WIDTH: usize = 10;
/// Blank columns between the two sides of a comparison.
const SIDE_GAP: usize = 4;

pub(super) fn binary_patch(patch: &str) -> bool {
    patch.lines().any(|line| {
        (line.starts_with("Binary files ") && line.ends_with(" differ"))
            || line == "GIT binary patch"
            || line.starts_with("Cannot display: file marked as a binary type")
    })
}

pub(super) fn vcs_comparison(
    path: PathBuf,
    title: String,
    vcs: Vcs,
    repo: &Path,
    change: &FileChange,
    staged: bool,
    ctx: &egui::Context,
) -> Result<(Tab, bool), String> {
    let pair = vcs.binary_sides(repo, change, staged)?;
    let (left, right) = match (vcs, staged) {
        (Vcs::Git, true) => ("HEAD", "Index"),
        (Vcs::Git, false) => ("Index", "Working tree"),
        (Vcs::Svn, _) => ("BASE", "Working copy"),
    };
    // Images are compared as pictures.
    Ok((
        super::image_view::comparison_tab(path, title, pair, (left.into(), right.into()), ctx),
        false,
    ))
}

pub(super) type DecodedFirmware = Result<(PathBuf, Source, crate::firmware::Map), String>;

/// Above a firmware image's text (Intel HEX / S-record): what it is, and a button to see it
/// as memory. Returns whether the button was clicked.
pub(super) fn firmware_bar(ui: &mut egui::Ui, doc: &Doc) -> bool {
    if !crate::firmware::is_image_extension(&doc.lang) {
        return false;
    }
    let head = &doc.text[..doc.text.floor_char_boundary(512)];
    let Some(format) = crate::firmware::detect(head) else {
        return false;
    };
    let mut clicked = false;
    ui.horizontal(|ui| {
        ui.weak(format!("{} firmware image", format.name()));
        clicked = ui
            .small_button(format!("{} View as memory", ic::EYE))
            .on_hover_text("Decode the records and show the bytes at their addresses (hex view)")
            .clicked();
    });
    clicked
}

impl App {
    /// Decodes the firmware image in tab `i` (its current text, unsaved edits too) for the memory view.
    pub(super) fn view_firmware(&mut self, i: usize) {
        let Some(Tab::File(doc)) = self.tabs.get(i) else { return };
        let (path, text) = (doc.path.clone(), doc.text.clone());
        self.message = format!("Decoding {}…", doc.name());
        self.firmware_rx = Some(background(&self.ctx, move || {
            let image = crate::firmware::parse(&text).map_err(|e| format!("{}: {e}", dir_name(&path)))?;
            let (bytes, map) = crate::firmware::layout(image, ROW_SIZE);
            let source = Source::from_bytes(&bytes).map_err(|e| e.to_string())?;
            Ok((path, source, map))
        }));
    }

    pub(super) fn poll_hex_tabs(&mut self, ctx: &egui::Context) {
        for tab in &mut self.tabs {
            if let Tab::Hex(viewer) = tab {
                viewer.poll(ctx);
            }
        }
        match receive(&mut self.firmware_rx) {
            Some(Ok((path, source, map))) => {
                self.message.clear();
                let viewer = Viewer::firmware(path.clone(), source, map);
                // Decoding again (after edits) replaces the open memory view.
                if let Some(i) = self.tabs.iter().position(|t| matches!(t, Tab::Hex(v) if v.is_firmware_of(&path))) {
                    self.tabs[i] = Tab::Hex(Box::new(viewer));
                    self.activate_tab(i);
                } else {
                    self.tabs.push(Tab::Hex(Box::new(viewer)));
                    self.activate_tab(self.tabs.len() - 1);
                }
            }
            Some(Err(error)) => self.message = error,
            None => {}
        }
    }

    pub(super) fn poll_loaded_diff(&mut self) {
        let Some(result) = receive(&mut self.diff_rx) else { return };
        let (tab, refresh) = match result {
            Ok(value) => value,
            Err(error) => {
                self.message = format!("Could not load comparison: {error}");
                return;
            }
        };
        let Tab::Diff(mut tab) = tab else {
            self.show_tab(tab);
            return;
        };
        let current = self.tabs.iter_mut().find_map(|t| match t {
            Tab::Diff(d) => Some(d),
            _ => None,
        });
        if refresh && current.is_none() {
            return;
        }
        if refresh
            && current
                .as_ref()
                .is_some_and(|current| current.path != tab.path || current.title != tab.title)
        {
            return;
        }
        if tab.ignore_eol != self.settings.diff_ignore_eol && !matches!(tab.source, DiffSource::Commit) {
            self.load_diff(tab.title, tab.path, tab.source, refresh);
        } else {
            tab.set_changes_only(self.settings.diff_changes_only);
            if let Some(current) = current {
                tab.inline = current.inline;
                if refresh {
                    let editable = current.live.as_ref().is_some_and(|live| live.editable());
                    if current.hunks_stale || !editable {
                        if let (Some(next), Some(previous)) = (&mut tab.live, &current.live) {
                            next.keep_scroll_from(previous);
                        }
                    } else {
                        tab.live = current.live.take();
                    }
                    *current = tab;
                    return;
                }
            }
            self.show_tab(Tab::Diff(tab));
        }
    }

    pub(super) fn select_for_compare(&mut self, path: PathBuf) {
        self.message = format!("Selected {} for comparison", dir_name(&path));
        self.compare_path = Some(path);
    }

    pub(super) fn compare_with_selected(&mut self, right: PathBuf) {
        let Some(left) = self.compare_path.clone() else {
            self.message = "Select a file for comparison first".into();
            return;
        };
        self.compare_files(left, right);
    }

    pub(super) fn compare_files(&mut self, left: PathBuf, right: PathBuf) {
        let left = workspace::plain_path(&left);
        let right = workspace::plain_path(&right);
        let ctx = self.ctx.clone();
        let ignore_eol = self.settings.diff_ignore_eol;
        self.diff_rx = Some(background(&self.ctx, move || {
            let load = |p: &Path| Source::open(p).map_err(|err| format!("{}: {err}", p.display()));
            let pair = Pair {
                left: load(&left)?,
                right: load(&right)?,
            };
            let left_name = dir_name(&left);
            let right_name = dir_name(&right);
            let title = format!("{left_name} / {right_name}");
            if pair.left.is_binary().map_err(|err| err.to_string())? || pair.right.is_binary().map_err(|err| err.to_string())? {
                let hex = Viewer::comparison(right, title, pair, (left_name, right_name), &ctx);
                Ok((Tab::Hex(Box::new(hex)), false))
            } else {
                let read = |source: &Source| source.read(0..source.size).map_err(|err| err.to_string());
                let (a, b) = (read(&pair.left)?, read(&pair.right)?);
                let (a, b) = (String::from_utf8_lossy(&a), String::from_utf8_lossy(&b));
                let context = a.lines().count().max(b.lines().count());
                let hunks = crate::diff::unified_hunks(&a, &b, ignore_eol, context, str::to_owned);
                let only_eol = hunks.is_empty() && a != b;
                let patch = if hunks.is_empty() {
                    hunks
                } else {
                    format!("--- {left_name}\n+++ {right_name}\n{hunks}")
                };
                let diff = DiffTab::new(title, right, &patch, DiffSource::Commit, ignore_eol, only_eol);
                Ok((Tab::Diff(Box::new(diff)), false))
            }
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Waits for the running search and applies its result like a frame would.
    fn finish(view: &mut Viewer, ctx: &egui::Context) {
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while view.find.rx.is_some() {
            assert!(Instant::now() < deadline, "search did not finish");
            view.poll(ctx);
        }
    }

    fn search(view: &mut Viewer, ctx: &egui::Context, query: &str, text: bool) {
        view.find.query = query.into();
        view.find.text = text;
        view.refresh_find(ctx);
        finish(view, ctx);
    }

    #[test]
    fn finds_hex_with_or_without_spaces_and_text_then_steps_and_wraps() {
        let ctx = egui::Context::default();
        let mut bytes = vec![0u8; 100];
        bytes[10..14].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        bytes[70..74].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        bytes[40..45].copy_from_slice(b"Hello");
        let mut view = Viewer::file("a.bin".into(), Source::fixture(&bytes).unwrap());
        view.open_find();
        assert!(view.find.open && view.find.focus);

        for query in ["DE AD BE EF", "deadbeef", "DEAD BEEF", "0xDE 0xAD 0xBE 0xEF", "de ?? be ef"] {
            search(&mut view, &ctx, query, false);
            assert_eq!(view.find.matches.as_ref().unwrap().offsets, [10, 70], "{query}");
            // The first match is revealed and selected.
            assert_eq!((view.cursor, view.selection), (Some(10), Some((10, 13, false))), "{query}");
        }
        assert_eq!(view.current_match(), Some(1));
        assert!(view.find.covers(13, false) && !view.find.covers(14, false));
        view.step_match(false, false);
        assert_eq!((view.cursor, view.current_match()), (Some(70), Some(2)));
        view.step_match(false, false);
        assert_eq!(view.cursor, Some(10), "wraps to the first");
        view.step_match(true, false);
        assert_eq!(view.cursor, Some(70), "wraps back to the last");

        search(&mut view, &ctx, "hello", true);
        assert_eq!(view.find.matches.as_ref().unwrap().offsets, [40]);
        view.find.case_sensitive = true;
        view.refresh_find(&ctx);
        finish(&mut view, &ctx);
        assert!(view.find.matches.as_ref().unwrap().offsets.is_empty());

        search(&mut view, &ctx, "DE AD G", false);
        assert!(view.find.error.is_some() && view.find.matches.is_none());

        // A partial byte: DE AD B finds DE AD BE…, highlighting the half-matched byte too.
        search(&mut view, &ctx, "DE AD B", false);
        assert_eq!(view.find.matches.as_ref().unwrap().offsets, [10, 70]);
        assert!(view.find.covers(12, false) && !view.find.covers(13, false));
        search(&mut view, &ctx, "DEADB", false);
        assert_eq!(view.find.matches.as_ref().unwrap().offsets, [10, 70]);

        // Draw frames with the bar and highlighted matches (debug builds check egui's asserts);
        // Enter in the focused field steps to the next match, Escape closes the bar.
        search(&mut view, &ctx, "DEADBEEF", false);
        let frame = |view: &mut Viewer, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| view.show(ui));
            output.textures_delta.clear();
        };
        for _ in 0..3 {
            frame(&mut view, vec![]);
            view.poll(&ctx);
        }
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        // Revealed from the cursor (left at the text match, 40).
        assert_eq!(view.cursor, Some(70));
        frame(&mut view, vec![key(Key::Enter)]);
        assert_eq!(view.cursor, Some(10));
        frame(&mut view, vec![key(Key::Escape)]);
        assert!(!view.find.open && view.find.matches.is_none());

        // Ctrl+F again with nothing selected: the last query, all of it selected, found again.
        view.selection = None;
        view.open_find();
        frame(&mut view, vec![]);
        frame(&mut view, vec![]);
        let id = ctx.memory(|m| m.focused()).expect("the find field has focus");
        let range = egui::TextEdit::load_state(&ctx, id).and_then(|s| s.cursor.char_range()).unwrap();
        assert_eq!(view.find.query, "DEADBEEF");
        assert_eq!(
            (
                range.primary.index.0.min(range.secondary.index.0),
                range.primary.index.0.max(range.secondary.index.0)
            ),
            (0, 8)
        );
        finish(&mut view, &ctx);
        assert_eq!(view.find.matches.as_ref().unwrap().offsets, [10, 70]);
    }

    #[test]
    fn finds_in_the_chosen_side_of_a_comparison_and_seeds_from_the_selection() {
        let ctx = egui::Context::default();
        let pair = Pair {
            left: Source::fixture(&[1, 2, 3, 4]).unwrap(),
            right: Source::fixture(&[9, 1, 2, 3, 4, 1, 2]).unwrap(),
        };
        let mut view = Viewer::comparison("b.bin".into(), "a / b".into(), pair, ("a".into(), "b".into()), &ctx);
        view.window = Some(Window {
            rows: 0..1,
            left: vec![1, 2, 3, 4],
            right: vec![9, 1, 2, 3, 4, 1, 2],
        });
        view.selection = Some((6, 5, true));
        view.open_find();
        assert_eq!((view.find.query.as_str(), view.find.right), ("01 02", true));
        view.cursor = None;
        view.refresh_find(&ctx);
        finish(&mut view, &ctx);
        assert_eq!(view.find.matches.as_ref().unwrap().offsets, [1, 5]);
        assert!(view.find.covers(2, true) && !view.find.covers(1, false));
        view.find.right = false;
        view.refresh_find(&ctx);
        finish(&mut view, &ctx);
        assert_eq!(view.find.matches.as_ref().unwrap().offsets, [0]);
    }

    #[test]
    fn skips_the_gaps_of_a_firmware_image() {
        let ctx = egui::Context::default();
        // Two 2-byte blocks far apart: the padding between them is zeros but isn't data.
        let image = crate::firmware::parse(":020000000000FE\n:020100000000FD\n:00000001FF\n").unwrap();
        let (bytes, map) = crate::firmware::layout(image, ROW_SIZE);
        let mut view = Viewer::firmware("f.hex".into(), Source::from_bytes(&bytes).unwrap(), map);
        search(&mut view, &ctx, "0000", false);
        let offsets = view.find.matches.as_ref().unwrap().offsets.clone();
        assert_eq!(offsets.len(), 2, "{offsets:?}");
        assert!(offsets.iter().all(|&o| view.map.as_ref().unwrap().present(o)));
    }
}
