//! Side-by-side comparisons, shown with the editor widget so both sides select, copy,
//! search (Ctrl+F) and go to definitions (Ctrl/Cmd+click) like any file.
//!
//! The left pane is the old version (git index / svn BASE / a commit's parent...), read-only.
//! The right pane is either read-only too, or, for a working-copy change, the real editor of
//! the file (the same document as its tab, so editing, undo and saving work as usual; its
//! changes are recomputed as you type). The panes scroll together, lined up through the diff.
//! The inline view shows the patch in a read-only editor.

use super::{
    App, Color32, DiffSource, DiffTab, DiskText, Doc, EditorOut, LiveDiffMarks, Tab, background, changes_only_switch, diff_colors, editor,
    file_name, find::Find, gutter, icon_button, read_doc_text, receive,
};
use crate::commands::{Command, Setting};
use crate::diff::{Hunk, Op, with_editor_eol, without_cr_at_eol};
use crate::editor::highlights::Highlight;
use crate::git::BufferBase;
use crate::settings::Settings;
use crate::vcs::Vcs;
use crate::{editor as ed, icons as ic};
use eframe::egui;
use similar::{Algorithm, DiffTag};
use std::borrow::Cow;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc::Receiver};
use std::time::Duration;

pub(super) struct LiveDiff {
    /// The left side, read-only.
    left: Box<Doc>,
    /// The left side as compared, line endings kept (editable view: diffing, staging, reverting).
    base: String,
    /// The right side when read-only; None: the file's own document, editable. (Taken out
    /// while it is drawn, so `read_only` tells which kind this is.)
    right: Option<Box<Doc>>,
    read_only: bool,
    initial_disk: Option<DiskText>,
    disk_rx: Option<Receiver<std::io::Result<Option<DiskText>>>>,
    working_eol: Option<(u64, u64, Arc<str>)>,
    /// (right document id, version, dark, ignore EOL, changes only) the tints below were computed for.
    key: Option<(u64, u64, bool, bool, bool)>,
    /// Unchanged lines hidden in "Changes only" (left, right).
    skip: (Vec<Range<usize>>, Vec<Range<usize>>),
    /// Unchanged stretches and changes; read-only comparisons keep the patch's.
    ops: Vec<Op>,
    left_bg: Vec<(usize, Color32)>,
    right_bg: Vec<(usize, Color32)>,
    /// The changed part of changed lines (byte ranges, sorted).
    left_chars: Vec<(Range<usize>, Color32)>,
    right_chars: Vec<(Range<usize>, Color32)>,
    change_marks: Vec<(usize, Color32, bool)>,
    added: usize,
    removed: usize,
    only_line_endings: bool,
    /// Top lines (left, right) as last shown, to tell which pane the user scrolled.
    tops: (f32, f32),
    /// Put the caret on the first change when the view is first drawn.
    pub(super) first_change: bool,
    /// The pane told to follow the other one last frame (true = left). It lands where it
    /// can (clamped at the end of a shorter side), which is not the user scrolling it.
    following: Option<bool>,
    /// The left pane had the focus last: Ctrl+F and the selected-lines commands act on it.
    focus_left: bool,
}

impl LiveDiff {
    /// A working-copy change: `base` on the left, the file's document (editable) on the right.
    pub(super) fn new(path: &Path, base: String, initial_disk: Option<DiskText>) -> Self {
        let mut live = Self::with(Doc::snapshot(path, &base), base, None, Vec::new());
        live.initial_disk = initial_disk;
        live.first_change = false;
        live
    }

    /// A read-only comparison of two texts, with the patch's unchanged stretches and changes.
    pub(super) fn fixed(path: &Path, left: &str, right: &str, ops: Vec<Op>) -> Self {
        Self::with(
            Doc::snapshot(path, left),
            String::new(),
            Some(Box::new(Doc::snapshot(path, right))),
            ops,
        )
    }

    fn with(left: Doc, base: String, right: Option<Box<Doc>>, ops: Vec<Op>) -> Self {
        Self {
            left: Box::new(left),
            base,
            read_only: right.is_some(),
            right,
            initial_disk: None,
            disk_rx: None,
            working_eol: None,
            key: None,
            skip: Default::default(),
            ops,
            left_bg: Vec::new(),
            right_bg: Vec::new(),
            left_chars: Vec::new(),
            right_chars: Vec::new(),
            change_marks: Vec::new(),
            added: 0,
            removed: 0,
            only_line_endings: false,
            tops: (0.0, 0.0),
            first_change: true,
            following: None,
            focus_left: false,
        }
    }

    /// The right side is the file's own document (the working copy), editable.
    pub(super) fn editable(&self) -> bool {
        !self.read_only
    }

    pub(super) fn has_changes(&self) -> bool {
        self.ops.iter().any(|(tag, ..)| *tag != DiffTag::Equal)
    }

    /// The read-only pane Ctrl+F searches (None: the working copy has the focus).
    pub(super) fn find_target(&mut self) -> Option<&mut Doc> {
        if self.focus_left {
            Some(&mut *self.left)
        } else {
            self.right.as_deref_mut()
        }
    }

    pub(super) fn has_find_target(&self) -> bool {
        self.focus_left || self.right.is_some()
    }

    fn update(&mut self, right: &Doc, dark: bool, ignore_eol: bool, changes_only: bool) {
        let key = (right.id, right.version, dark, ignore_eol, changes_only);
        if self.key == Some(key) {
            return;
        }
        self.key = Some(key);
        if self.editable() {
            let raw = self
                .working_eol
                .as_ref()
                .and_then(|(id, version, raw)| (*id == right.id && *version == right.version).then(|| Arc::clone(raw)));
            let editor = match raw.as_deref() {
                Some(text) => Cow::Borrowed(text),
                None => with_editor_eol(&right.text, right.crlf),
            };
            self.update_ops(&editor, ignore_eol);
        }
        let (add, del) = diff_colors(dark);
        let (add_bg, del_bg) = (add.gamma_multiply(0.16), del.gamma_multiply(0.16));
        let (add_hl, del_hl) = (add.gamma_multiply(0.4), del.gamma_multiply(0.4));
        self.left_bg.clear();
        self.right_bg.clear();
        self.left_chars.clear();
        self.right_chars.clear();
        self.change_marks.clear();
        let (left_starts, right_starts) = (line_starts(&self.left.text), line_starts(&right.text));
        let line = |text: &'_ str, starts: &[usize], l: usize| -> (usize, String) {
            let start = starts.get(l).copied().unwrap_or(text.len());
            let end = starts.get(l + 1).map_or(text.len(), |e| e - 1);
            (start, text.get(start..end.max(start)).unwrap_or("").to_owned())
        };
        let mut paired = 0;
        for (tag, old, new) in &self.ops {
            if *tag == DiffTag::Equal {
                continue;
            }
            self.left_bg.extend(old.clone().map(|l| (l, del_bg)));
            self.right_bg.extend(new.clone().map(|l| (l, add_bg)));
            let change = match tag {
                DiffTag::Delete => gutter::Change::Deleted,
                DiffTag::Insert => gutter::Change::Added,
                _ => gutter::Change::Modified,
            };
            self.change_marks.push((new.start, gutter::color(change, dark), new.is_empty()));
            // The changed part of lines changed in place (bounded: a huge rewrite is all tint).
            for (l, r) in old.clone().zip(new.clone()).take(2000usize.saturating_sub(paired)) {
                paired += 1;
                let ((ls, a), (rs, b)) = (line(&self.left.text, &left_starts, l), line(&right.text, &right_starts, r));
                let (ca, cb) = crate::diff::changed_ranges(&a, &b);
                if !ca.is_empty() {
                    self.left_chars.push((ls + byte_of(&a, ca.start)..ls + byte_of(&a, ca.end), del_hl));
                }
                if !cb.is_empty() {
                    self.right_chars
                        .push((rs + byte_of(&b, cb.start)..rs + byte_of(&b, cb.end), add_hl));
                }
            }
        }
        self.removed = self.left_bg.len();
        self.added = self.right_bg.len();
        self.skip = Default::default();
        if changes_only {
            let n = self.ops.len();
            for (i, (tag, old, new)) in self.ops.iter().enumerate() {
                if *tag == DiffTag::Equal
                    && let Some(r) = crate::diff::hidden_unchanged(old.len(), i == 0, i + 1 == n, crate::diff::CONTEXT)
                {
                    // At the end, also the editor's empty line after a final newline.
                    let extra = usize::from(i + 1 == n);
                    self.skip.0.push(old.start + r.start..old.start + r.end + extra);
                    self.skip.1.push(new.start + r.start..new.start + r.end + extra);
                }
            }
        }
    }

    fn update_ops(&mut self, editor: &str, ignore_eol: bool) {
        let old = without_cr_at_eol(&self.base, ignore_eol);
        let new = without_cr_at_eol(editor, ignore_eol);
        self.only_line_endings = old == new && self.base != editor;
        // Bounded: a huge rewrite falls back to a coarser diff instead of stalling a frame.
        let diff = similar::TextDiff::configure()
            .algorithm(Algorithm::Myers)
            .timeout(Duration::from_millis(30))
            .diff_slices(
                &old.split_inclusive('\n').collect::<Vec<_>>(),
                &new.split_inclusive('\n').collect::<Vec<_>>(),
            );
        self.ops = diff.ops().iter().map(|op| op.as_tag_tuple()).collect();
    }

    /// First right-side line of each change.
    fn blocks(&self) -> Vec<usize> {
        self.ops
            .iter()
            .filter(|(t, ..)| *t != DiffTag::Equal)
            .map(|(_, _, new)| new.start)
            .collect()
    }

    fn hunks(&self) -> impl Iterator<Item = Hunk> + '_ {
        self.ops
            .iter()
            .filter(|(tag, ..)| *tag != DiffTag::Equal)
            .map(|(_, old, new)| Hunk {
                old: old.clone(),
                new: new.clone(),
            })
    }

    pub(super) fn keep_scroll_from(&mut self, previous: &Self) {
        self.tops = previous.tops;
        self.left.ed.scroll_to_line(self.tops.0);
        if let Some(right) = &mut self.right {
            right.ed.scroll_to_line(self.tops.1);
        }
        self.following = Some(true);
        self.focus_left = previous.focus_left;
        self.first_change = false;
    }

    /// Keeps the panes lined up, given their top lines this frame: whichever one the user
    /// scrolled leads. Returns the pane to scroll (true = left) and the line to put at its top.
    fn sync(&mut self, left_top: f32, right_top: f32) -> Option<(bool, f32)> {
        // A pane that followed last frame may stop short of the line it was sent to (the
        // other side runs out of lines); taking that as a user scroll would pull the leading
        // pane back, so the scroll got stuck.
        match self.following.take() {
            Some(true) => self.tops.0 = left_top,
            Some(false) => self.tops.1 = right_top,
            None => {}
        }
        if (right_top - self.tops.1).abs() > 0.01 {
            let line = self.map(right_top, true);
            self.tops = (line, right_top);
            self.following = Some(true);
            Some((true, line))
        } else if (left_top - self.tops.0).abs() > 0.01 {
            let line = self.map(left_top, false);
            self.tops = (left_top, line);
            self.following = Some(false);
            Some((false, line))
        } else {
            None
        }
    }

    /// The line on the other side matching `line` (fractional) on this side.
    fn map(&self, line: f32, from_right: bool) -> f32 {
        let whole = line.floor() as usize;
        for (tag, old, new) in &self.ops {
            let (from, to) = if from_right { (new, old) } else { (old, new) };
            if whole < from.end {
                return if *tag == DiffTag::Equal {
                    (to.start + (whole - from.start)) as f32 + line.fract()
                } else {
                    (to.start + (whole - from.start).min(to.len().saturating_sub(1))) as f32
                };
            }
        }
        self.ops
            .last()
            .map_or(line, |(_, old, new)| if from_right { old.end } else { new.end } as f32)
    }

    /// The right-side line showing left line `line` unchanged, if it is unchanged.
    fn unchanged_on_right(&self, line: usize) -> Option<usize> {
        self.ops
            .iter()
            .find(|(tag, old, _)| *tag == DiffTag::Equal && old.contains(&line))
            .map(|(_, old, new)| new.start + (line - old.start))
    }
}

/// Byte offset of each line start.
fn line_starts(text: &str) -> Vec<usize> {
    std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).collect()
}

/// Byte offset of char `c` in `s`.
fn byte_of(s: &str, c: usize) -> usize {
    s.char_indices().nth(c).map_or(s.len(), |(i, _)| i)
}

/// (line, char column) of char index `idx`.
fn line_col(text: &str, idx: usize) -> (usize, usize) {
    let mut line_start = 0;
    let mut line = 0;
    for (i, c) in text.chars().enumerate().take(idx) {
        if c == '\n' {
            line += 1;
            line_start = i + 1;
        }
    }
    (line, idx - line_start)
}

/// Char index of (line, char column), clamped to the line.
fn char_at(text: &str, line: usize, col: usize) -> usize {
    let mut idx = 0;
    for (l, s) in text.split('\n').enumerate() {
        if l == line {
            return idx + col.min(s.chars().count());
        }
        idx += s.chars().count() + 1;
    }
    idx
}

/// The hunk (or the part of one) the selection covers, in the pane it was made in: on the
/// left, selected lines are old-side lines.
fn selected_hunk(hunks: &[Hunk], doc: &mut Doc, left: bool) -> Option<Hunk> {
    let selection = doc.ed.primary();
    let ix = doc.ed.index(&doc.text, doc.version);
    if left {
        let reversed: Vec<Hunk> = hunks.iter().cloned().map(Hunk::reversed).collect();
        gutter::selected_hunk(&reversed, ix, selection).map(|(_, hunk)| hunk.reversed())
    } else {
        gutter::selected_hunk(hunks, ix, selection).map(|(_, hunk)| hunk)
    }
}

/// What the panes need from their host.
pub(super) struct PaneCx<'a> {
    pub(super) settings: &'a Settings,
    pub(super) highlights: &'a [Highlight],
    pub(super) find: &'a mut Find,
    pub(super) dialog_open: bool,
}

/// Ctrl/Cmd+click on a symbol in a comparison.
pub(super) enum Goto {
    /// In the working copy (the file's document), at this char index.
    WorkingCopy(usize),
    /// In read-only text, another version of the compared file: (text, char index).
    Text(String, usize),
}

#[derive(Default)]
pub(super) struct PanesOut {
    pub(super) goto: Option<Goto>,
    /// The gutter button of this change (index into the hunks) was clicked.
    pub(super) hunk: Option<usize>,
}

/// Draws the two panes of `live` (`right`: its right side, read-only or the working copy),
/// with the find bar of the focused one above them. `live` must be up to date (`update`).
fn panes(
    ui: &mut egui::Ui,
    live: &mut LiveDiff,
    right: &mut Doc,
    path: &Path,
    button: Option<(&'static str, &'static str)>,
    cx: &mut PaneCx,
) -> PanesOut {
    if std::mem::take(&mut live.first_change)
        && let Some(&first) = live.blocks().first()
    {
        gutter::goto(right, first);
    }
    // Ctrl+F finds in the pane that has the focus.
    let left_focus = live.focus_left;
    if left_focus {
        cx.find.bar(ui, &mut live.left, cx.dialog_open);
    } else {
        cx.find.bar(ui, right, cx.dialog_open);
    }
    let left_marks = cx.find.byte_matches(&live.left);
    let right_marks = cx.find.byte_matches(right);
    let name = file_name(&path.to_string_lossy());
    let (left_label, right_label) = if live.editable() {
        (format!("{name} (base)"), format!("{name} (working copy)"))
    } else {
        (format!("{name} (before)"), format!("{name} (after)"))
    };

    // The two panes, split where the user left the divider.
    let area = ui.available_rect_before_wrap();
    let gap = 2.0 * super::SPLIT_GRAB;
    let left_w = ((area.width() - gap) * super::diff_split(ui)).round();
    let left_rect = egui::Rect::from_min_max(area.min, egui::pos2(area.left() + left_w, area.bottom()));
    let right_rect = egui::Rect::from_min_max(egui::pos2(left_rect.right() + gap, area.top()), area.max);
    let pane = |rect| {
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::top_down(egui::Align::Min))
    };
    let (mut left_ui, mut right_ui) = (ui.new_child(pane(left_rect)), ui.new_child(pane(right_rect)));
    left_ui.weak(left_label);
    let left: EditorOut = editor(
        &mut left_ui,
        &mut live.left,
        cx.settings,
        None,
        &[],
        left_marks.as_deref().map_or(&[], Vec::as_slice),
        3,
        Some(LiveDiffMarks {
            line_bg: &live.left_bg,
            gutter: &[],
            button: None,
            skip: &live.skip.0,
            char_bg: &live.left_chars,
        }),
        &[],
        cx.highlights,
    );
    right_ui.weak(right_label);
    let right_out: EditorOut = editor(
        &mut right_ui,
        right,
        cx.settings,
        None,
        &[],
        right_marks.as_deref().map_or(&[], Vec::as_slice),
        3,
        Some(LiveDiffMarks {
            line_bg: &live.right_bg,
            gutter: if button.is_some() { &live.change_marks } else { &[] },
            button,
            skip: &live.skip.1,
            char_bg: &live.right_chars,
        }),
        &[],
        cx.highlights,
    );
    ui.allocate_rect(area, egui::Sense::hover());
    let divider = left_rect.right() + gap / 2.0;
    if super::split_handle(ui, ("panes", right.id), divider, area.y_range(), area.x_range()) {
        let color = ui.visuals().widgets.hovered.bg_stroke.color;
        ui.painter().vline(divider, area.y_range(), egui::Stroke::new(2.0, color));
    }
    if left.focused {
        live.focus_left = true;
    } else if right_out.focused {
        live.focus_left = false;
    }
    if live.focus_left {
        cx.find.after_editor(ui, &live.left);
    } else {
        cx.find.after_editor(ui, right);
    }

    let mut out = PanesOut::default();
    if let Some((line, deleted, _, _)) = right_out.gutter_click {
        out.hunk = live
            .change_marks
            .iter()
            .position(|&(start, _, empty)| start == line && empty == deleted);
    }
    // Keep the panes lined up: whichever one the user scrolled leads.
    let (left_top, right_top) = (left.top_line, right_out.top_line);
    match live.sync(left_top, right_top) {
        Some((true, line)) => live.left.ed.scroll_to_line(line),
        Some((false, line)) => right.ed.scroll_to_line(line),
        None => {}
    }
    if live.tops.0 != left_top || live.tops.1 != right_top {
        ui.ctx().request_repaint();
    }
    // Ctrl/Cmd+click. An unchanged line of the base is also in the working copy: look the
    // symbol up there, where the language server knows the file.
    out.goto = if let Some(idx) = right_out.goto {
        Some(if live.editable() {
            Goto::WorkingCopy(idx)
        } else {
            Goto::Text(right.text.clone(), idx)
        })
    } else if let Some(idx) = left.goto {
        let (line, col) = line_col(&live.left.text, idx);
        match live.unchanged_on_right(line).filter(|_| live.editable()) {
            Some(line) => Some(Goto::WorkingCopy(char_at(&right.text, line, col))),
            None => Some(Goto::Text(live.left.text.clone(), idx)),
        }
    } else {
        None
    };
    out
}

/// The inline view: the patch in a read-only editor, its lines tinted. Returns a
/// Ctrl/Cmd+click (char index in the patch).
fn inline_view(ui: &mut egui::Ui, d: &mut DiffTab, cx: &mut PaneCx) -> Option<usize> {
    let dark = ui.visuals().dark_mode;
    if d.inline_doc.is_none() {
        d.inline_doc = Some(Box::new(Doc::snapshot(&d.path, &(d.lines.join("\n") + "\n"))));
        d.inline_bg.clear();
    }
    if d.inline_dark != dark {
        d.inline_dark = dark;
        d.inline_bg.clear();
    }
    if d.inline_bg.is_empty() {
        let (add, del) = diff_colors(dark);
        let (add, del, hunk) = (add.gamma_multiply(0.16), del.gamma_multiply(0.16), ui.visuals().faint_bg_color);
        for (i, line) in d.lines.iter().enumerate() {
            let color = if line.starts_with("+++") || line.starts_with("---") || line.starts_with("@@") {
                Some(hunk)
            } else if line.starts_with('+') {
                Some(add)
            } else if line.starts_with('-') {
                Some(del)
            } else {
                None
            };
            d.inline_bg.extend(color.map(|c| (i, c)));
        }
    }
    let doc = d.inline_doc.as_deref_mut()?;
    cx.find.bar(ui, doc, cx.dialog_open);
    let marks = cx.find.byte_matches(doc);
    let out = editor(
        ui,
        doc,
        cx.settings,
        None,
        &[],
        marks.as_deref().map_or(&[], Vec::as_slice),
        3,
        Some(LiveDiffMarks {
            line_bg: &d.inline_bg,
            gutter: &[],
            button: None,
            skip: &[],
            char_bg: &[],
        }),
        &[],
        cx.highlights,
    );
    cx.find.after_editor(ui, doc);
    out.goto
}

/// The body of a comparison below its toolbar: a note, the inline patch or the panes.
/// `working`: the file's document when the right side is the editable working copy.
pub(super) fn comparison(
    ui: &mut egui::Ui,
    d: &mut DiffTab,
    working: Option<&mut Doc>,
    button: Option<(&'static str, &'static str)>,
    cx: &mut PaneCx,
) -> PanesOut {
    if d.only_line_endings || d.live.as_ref().is_some_and(|live| live.only_line_endings) {
        ui.add_space(20.0);
        ui.vertical_centered(|ui| ui.weak("Only line endings differ"));
        return PanesOut::default();
    }
    if d.inline || (d.live.is_none() && d.note.is_none()) {
        let goto = inline_view(ui, d, cx).and_then(|idx| Some(Goto::Text(d.inline_doc.as_ref()?.text.clone(), idx)));
        return PanesOut { goto, hunk: None };
    }
    if let Some(note) = &d.note {
        ui.add_space(20.0);
        ui.vertical_centered(|ui| ui.weak(note));
        return PanesOut::default();
    }
    let path = d.path.clone();
    let live = d.live.as_mut().unwrap();
    match working {
        Some(doc) => panes(ui, live, doc, &path, button, cx),
        None => {
            let Some(mut right) = live.right.take() else {
                return PanesOut::default();
            };
            let out = panes(ui, live, &mut right, &path, button, cx);
            live.right = Some(right);
            out
        }
    }
}

/// Previous / next change buttons and "change i of n", for the caret in `right`.
fn change_navigation(ui: &mut egui::Ui, live: &LiveDiff, right: &Doc) -> Option<gutter::Action> {
    let blocks = live.blocks();
    if blocks.is_empty() {
        return None;
    }
    let mut navigate = None;
    ui.separator();
    let caret = right.line_col().0;
    let current = blocks.partition_point(|&b| b <= caret).saturating_sub(1);
    if icon_button(ui, ic::ARROW_UP).on_hover_text("Previous change").clicked() {
        navigate = Some(gutter::Action::Previous);
    }
    if icon_button(ui, ic::ARROW_DOWN).on_hover_text("Next change").clicked() {
        navigate = Some(gutter::Action::Next);
    }
    ui.weak(format!("change {} of {}", current + 1, blocks.len()));
    navigate
}

fn counts(ui: &mut egui::Ui, added: usize, removed: usize) {
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        let (add, del) = diff_colors(ui.visuals().dark_mode);
        ui.colored_label(del, format!("−{removed}"));
        ui.colored_label(add, format!("+{added}"));
    });
}

/// A read-only comparison with its toolbar, for views outside the tabs (commit details,
/// stashes): side by side / inline, changes only, change navigation.
pub(super) fn read_only_comparison(ui: &mut egui::Ui, d: &mut DiffTab, changes_only: &mut bool, cx: &mut PaneCx) -> Option<Goto> {
    let dark = ui.visuals().dark_mode;
    d.set_changes_only(*changes_only);
    let mut navigate = None;
    ui.horizontal(|ui| {
        ui.selectable_value(&mut d.inline, false, format!("{} Side by side", ic::COLUMNS));
        ui.selectable_value(&mut d.inline, true, format!("{} Inline", ic::ROWS));
        changes_only_switch(ui, changes_only);
        ui.add(egui::Label::new(d.title.replace(['\n', '\r'], " ")).truncate())
            .on_hover_text(&d.title);
        if let Some(live) = d.live.as_mut()
            && let Some(mut right) = live.right.take()
        {
            live.update(&right, dark, cx.settings.diff_ignore_eol, *changes_only);
            if !d.inline {
                navigate = change_navigation(ui, live, &right);
            }
            counts(ui, live.added, live.removed);
            if let Some(action) = navigate {
                step_change(live, &mut right, action);
            }
            live.right = Some(right);
        }
    });
    comparison(ui, d, None, None, cx).goto
}

/// Moves the caret of `right` to the previous / next change.
fn step_change(live: &LiveDiff, right: &mut Doc, action: gutter::Action) {
    let hunks: Vec<Hunk> = live.hunks().collect();
    if hunks.is_empty() {
        return;
    }
    let head = right.ed.primary().head;
    let ix = right.ed.index(&right.text, right.version);
    let line = ix.line_of_byte(head);
    let last = ix.lines() - 1;
    let current = hunks.iter().position(|h| h.at(line, last));
    let target = gutter::step(&hunks, current, line, last, matches!(action, gutter::Action::Next));
    gutter::goto(right, hunks[target].new.start);
}

/// Mutable access to two different tabs.
fn two_tabs(tabs: &mut [Tab], a: usize, b: usize) -> (&mut Tab, &mut Tab) {
    assert_ne!(a, b);
    if a < b {
        let (x, y) = tabs.split_at_mut(b);
        (&mut x[a], &mut y[0])
    } else {
        let (x, y) = tabs.split_at_mut(a);
        (&mut y[0], &mut x[b])
    }
}

/// What a hunk command does once the tabs are no longer borrowed.
enum HunkThen {
    Nothing,
    Message(&'static str),
    /// Stage a hunk of the working copy (from the editor's text).
    StageBuffer((PathBuf, Vcs), String, String, String, bool, Hunk),
    /// Stage / unstage a hunk of a read-only git comparison (from its patch).
    Apply(Hunk),
}

impl App {
    pub(super) fn hunk_command(&mut self, cmd: Command) {
        let active = self.active;
        let action = match cmd {
            Command::NextChange => gutter::Action::Next,
            Command::PreviousChange => gutter::Action::Previous,
            Command::StageHunk | Command::StageSelectedLines => gutter::Action::Stage,
            _ => gutter::Action::Revert,
        };
        let unstage = matches!(cmd, Command::UnstageHunk | Command::UnstageSelectedLines);
        let selected = matches!(
            cmd,
            Command::StageSelectedLines | Command::UnstageSelectedLines | Command::RevertSelectedLines
        );
        if matches!(self.tabs.get(active), Some(Tab::File(_))) && !unstage {
            self.gutter_action(active, action, selected, None);
            return;
        }
        let Some(Tab::Diff(d)) = self.tabs.get(active) else { return };
        if d.inline || d.hunks_stale || !d.has_changes() {
            return;
        }
        if self.is_live_diff(active) {
            if !unstage {
                self.hunk_action(active, action, selected, None);
            }
            return;
        }
        // A read-only comparison: navigate, or stage / unstage its git hunks.
        match cmd {
            Command::NextChange | Command::PreviousChange => self.hunk_action(active, action, false, None),
            Command::StageHunk | Command::UnstageHunk | Command::StageSelectedLines | Command::UnstageSelectedLines
                if d.source.git_hunks().is_some_and(|(_, staged)| staged == unstage) =>
            {
                self.hunk_action(active, gutter::Action::Stage, selected, None);
            }
            _ => {}
        }
    }

    /// Applies `action` to the change at the caret (or `picked`, or the selected lines) of the
    /// comparison in tab `active`.
    fn hunk_action(&mut self, active: usize, action: gutter::Action, selected: bool, picked: Option<usize>) {
        let file = self.live_diff_doc(active);
        let dark = self.ctx.theme() == egui::Theme::Dark;
        let (ignore_eol, changes_only) = (self.settings.diff_ignore_eol, self.settings.diff_changes_only);
        let busy = self.bg_task.is_some();
        let then = {
            let (d, working) = match file {
                Some(file) => match two_tabs(&mut self.tabs, active, file) {
                    (Tab::Diff(d), Tab::File(doc)) => (d, Some(doc)),
                    _ => return,
                },
                None => match self.tabs.get_mut(active) {
                    Some(Tab::Diff(d)) => (d, None),
                    _ => return,
                },
            };
            if d.hunks_stale {
                return;
            }
            let source = d.source.clone();
            let Some(live) = d.live.as_mut() else { return };
            let mut taken = if working.is_none() { live.right.take() } else { None };
            let Some(right) = working.or(taken.as_deref_mut()) else { return };
            live.update(right, dark, ignore_eol, changes_only);
            let hunks: Vec<Hunk> = live.hunks().collect();
            let editable = live.editable();
            let then = if hunks.is_empty() {
                HunkThen::Nothing
            } else {
                let head = right.ed.primary().head;
                let ix = right.ed.index(&right.text, right.version);
                let line = ix.line_of_byte(head);
                let last = ix.lines() - 1;
                let current = picked.or_else(|| hunks.iter().position(|h| h.at(line, last)));
                if matches!(action, gutter::Action::Next | gutter::Action::Previous) {
                    step_change(live, right, action);
                    HunkThen::Nothing
                } else {
                    let hunk = if selected {
                        if live.focus_left {
                            selected_hunk(&hunks, &mut live.left, true)
                        } else {
                            selected_hunk(&hunks, right, false)
                        }
                    } else {
                        current.and_then(|i| hunks.get(i).cloned())
                    };
                    match (hunk, action) {
                        (None, _) => HunkThen::Message("Place the caret on a changed line or select lines within one hunk"),
                        (Some(hunk), gutter::Action::Stage) if !editable => HunkThen::Apply(hunk),
                        (Some(hunk), gutter::Action::Stage) if !busy => match (&source, source.git_hunks()) {
                            (DiffSource::Vcs { repo, vcs, .. }, Some((change, false))) => HunkThen::StageBuffer(
                                (repo.clone(), *vcs),
                                change.path.clone(),
                                live.base.clone(),
                                right.text.clone(),
                                right.crlf,
                                hunk,
                            ),
                            _ => HunkThen::Nothing,
                        },
                        (Some(hunk), gutter::Action::Revert) if editable => {
                            let base = without_cr_at_eol(&live.base, true);
                            let index = ed::buffer::LineIndex::new(&base);
                            gutter::revert(right, &base, &index, hunk);
                            HunkThen::Message("Reverted hunk in the editor")
                        }
                        _ => HunkThen::Nothing,
                    }
                }
            };
            if let Some(right) = taken.take() {
                live.right = Some(right);
            }
            then
        };
        match then {
            HunkThen::Nothing => {}
            HunkThen::Message(message) => self.message = message.into(),
            HunkThen::StageBuffer(repository, path, base, text, crlf, hunk) => {
                self.stage_buffer_hunk(repository, path, BufferBase::Index(base), text, crlf, hunk);
            }
            HunkThen::Apply(hunk) => self.apply_diff_hunk(active, hunk),
        }
    }

    /// The file tab edited by the live diff in tab `i`, if it is one.
    pub(super) fn live_diff_doc(&self, i: usize) -> Option<usize> {
        let Some(Tab::Diff(d)) = self.tabs.get(i) else { return None };
        if !d.live.as_ref()?.editable() {
            return None;
        }
        self.tabs.iter().position(|t| matches!(t, Tab::File(doc) if doc.path == d.path))
    }

    /// Tab `i` shows a working-copy change side by side, editable.
    pub(super) fn is_live_diff(&self, i: usize) -> bool {
        matches!(self.tabs.get(i), Some(Tab::Diff(d)) if d.live.as_ref().is_some_and(|live| live.editable()) && !d.inline)
    }

    fn stage_review_file(&mut self, repo: PathBuf, reviewed: crate::git::FileChange, next: Option<crate::git::FileChange>) {
        // Git interprets bare paths as pathspecs. Review actions must affect only the named file.
        let stage_path = format!(":(literal){}", reviewed.path);
        self.spawn_vcs_in(
            (repo.clone(), Vcs::Git),
            super::VcsOperation::ReviewStage { repo, reviewed, next },
            move |vcs, repo| vcs.stage(repo, Some(&stage_path), true),
        );
    }

    /// Draws the comparison in tab `active`, with its toolbar; returns a path to open, if any.
    pub(super) fn diff_tab_ui(&mut self, ui: &mut egui::Ui, active: usize) -> Option<PathBuf> {
        let live_diff = self.is_live_diff(active);
        let Tab::Diff(d) = &self.tabs[active] else { return None };
        let review = match &d.source {
            DiffSource::Vcs {
                repo,
                vcs: Vcs::Git,
                change,
                staged,
            } if self.repository().is_some_and(|(r, v)| r == *repo && v == Vcs::Git) => {
                let changes = if *staged { &self.status.staged } else { &self.status.unstaged };
                let (previous, next) = review_neighbors(changes, &change.path);
                let dirty = self
                    .tabs
                    .iter()
                    .any(|tab| matches!(tab, Tab::File(doc) if doc.path == d.path && (doc.dirty() || doc.disk.is_some())));
                let blocked = dirty
                    || self.document_action_pending(|path| path == d.path)
                    || self.search_replace.is_writing(&d.path)
                    || !changes.iter().any(|file| file.path == change.path);
                Some((repo.clone(), change.clone(), *staged, previous, next, blocked))
            }
            _ => None,
        };
        let mut review_step = None;
        let mut review_stage = false;
        let immutable = matches!(d.source, DiffSource::Commit);
        // A reload is on its way (refresh_diff) when the patch is stale or was made with the
        // other line-ending option.
        if d.hunks_stale || (!immutable && d.ignore_eol != self.settings.diff_ignore_eol && !live_diff) {
            ui.weak("Loading diff…");
            return None;
        }
        let path = d.path.clone();
        // The working copy edits the file's own document, using the worker's snapshot if unopened.
        let file = if live_diff {
            let open_doc = self.live_diff_doc(active);
            let Tab::Diff(d) = &mut self.tabs[active] else { return None };
            let live = d.live.as_mut()?;
            let mut disk = live.initial_disk.take();
            let file = match open_doc {
                Some(i) => i,
                None => {
                    if disk.is_none() {
                        let source = path.clone();
                        let rx = &mut live.disk_rx;
                        if rx.is_none() {
                            *rx = Some(background(&self.ctx, move || read_doc_text(&source)));
                        }
                        disk = match receive(rx) {
                            Some(Ok(Some(disk))) => Some(disk),
                            _ if rx.is_some() => {
                                ui.weak("Loading diff…");
                                return None;
                            }
                            _ => {
                                d.live = None;
                                ui.ctx().request_repaint();
                                return None;
                            }
                        };
                    }
                    let disk = disk.as_mut().unwrap();
                    self.add_file_tab(&path, std::mem::take(&mut disk.text), disk.crlf, disk.encoding);
                    self.record_tab_recent(self.tabs.len() - 1);
                    self.tabs.len() - 1
                }
            };
            Some((file, open_doc.is_some(), disk))
        } else {
            None
        };

        let settings = &self.settings;
        let dark = ui.visuals().dark_mode;
        let dialog_open = self.confirm.is_some();
        let (d, working) = match file {
            Some((file, _, _)) => match two_tabs(&mut self.tabs, active, file) {
                (Tab::Diff(d), Tab::File(doc)) => (d, Some(doc)),
                _ => return None,
            },
            None => match &mut self.tabs[active] {
                Tab::Diff(d) => (d, None),
                _ => return None,
            },
        };
        let mut working = working;
        // The file changed on disk: with nothing unsaved, show it right away (the file tab
        // would otherwise hold it back until the user picks Reload there).
        let mut disk_action = None;
        if let Some(doc) = working.as_deref_mut() {
            if doc.disk.is_some() {
                if doc.dirty() {
                    disk_action = super::disk_changed_bar(ui, doc);
                } else {
                    disk_action = Some(super::DiskAction::Reload);
                }
            }
            if disk_action == Some(super::DiskAction::Reload)
                && let Some(new) = doc.disk.take()
            {
                doc.reload(new);
                // Keep the caret where it was (clamped), without jumping the view to it.
                if let Some((a, b)) = doc.goto.take() {
                    let ix = doc.ed.index(&doc.text, doc.version);
                    let (a, b) = (ix.char_to_byte(&doc.text, a), ix.char_to_byte(&doc.text, b));
                    doc.ed.select_in_place(a..b);
                }
                disk_action = None;
            }
            if let (Some((_, open, Some(disk))), Some(live)) = (&file, d.live.as_mut())
                && (!open || (disk.crlf == doc.crlf && disk.text == doc.text))
            {
                live.working_eol = disk.raw_crlf.clone().map(|raw| (doc.id, doc.version, raw));
            }
        }

        let mut ignore_eol = if immutable { d.ignore_eol } else { settings.diff_ignore_eol };
        let mut changes_only = settings.diff_changes_only;
        d.set_changes_only(changes_only);
        let button = match &d.source {
            _ if self.bg_task.is_some() => None,
            DiffSource::Vcs { vcs: Vcs::Svn, .. } if working.is_some() => {
                Some((gutter::Action::Revert, (ic::ARROW_U_UP_LEFT, "Revert hunk")))
            }
            source => match source.git_hunks() {
                Some((_, false)) if working.is_some() => Some((gutter::Action::Stage, (ic::PLUS, "Stage hunk"))),
                Some((_, staged)) if d.hunk_snapshot.is_some() => Some((
                    gutter::Action::Stage,
                    if staged {
                        (ic::MINUS, "Unstage hunk")
                    } else {
                        (ic::PLUS, "Stage hunk")
                    },
                )),
                _ => None,
            },
        };
        let mut open_path = None;
        let mut navigate = None;
        let status = match &working {
            Some(doc) if doc.dirty() => "· editing (unsaved)",
            Some(_) => "· editable",
            None => "· read-only",
        };
        if let Some((_, _, staged, previous, next, blocked)) = &review {
            ui.horizontal_wrapped(|ui| {
                ui.strong(if *staged { "Staged" } else { "Working tree" });
                if ui.add_enabled(previous.is_some(), egui::Button::new("Previous file")).clicked() {
                    review_step = previous.clone();
                }
                if ui.add_enabled(next.is_some(), egui::Button::new("Next file")).clicked() {
                    review_step = next.clone();
                }
                if !staged {
                    let enabled = self.bg_task.is_none() && self.diff_rx.is_none() && !blocked;
                    let label = if next.is_some() { "Stage file and next" } else { "Stage file" };
                    review_stage = ui
                        .add_enabled(enabled, egui::Button::new(label))
                        .on_disabled_hover_text("Save or reload pending changes and wait for file operations to finish.")
                        .on_hover_text("Stage the entire file on disk")
                        .clicked();
                }
            });
        }
        ui.horizontal_wrapped(|ui| {
            if ui.button(format!("{} Open file", ic::ARROW_SQUARE_OUT)).clicked() {
                open_path = Some(path.clone());
            }
            ui.separator();
            if ui.selectable_label(!d.inline, format!("{} Side by side", ic::COLUMNS)).clicked() {
                d.inline = false;
            }
            if ui.selectable_label(d.inline, format!("{} Inline", ic::ROWS)).clicked() {
                d.inline = true;
            }
            changes_only_switch(ui, &mut changes_only);
            if !immutable {
                ui.checkbox(&mut ignore_eol, "Ignore line endings");
            }
            let Some(live) = d.live.as_mut() else { return };
            let mut taken = if working.is_none() { live.right.take() } else { None };
            if let Some(right) = working.as_deref_mut().or(taken.as_deref_mut()) {
                live.update(right, dark, settings.diff_ignore_eol, changes_only);
                if !d.inline {
                    navigate = change_navigation(ui, live, right);
                }
                ui.weak(status);
                counts(ui, live.added, live.removed);
            }
            if let Some(right) = taken {
                live.right = Some(right);
            }
        });

        let mut cx = PaneCx {
            settings,
            highlights: &self.highlights,
            find: &mut self.find,
            dialog_open,
        };
        let out = comparison(ui, d, working, button.map(|(_, b)| b), &mut cx);

        // Settings switched in the toolbar.
        if ignore_eol != self.settings.diff_ignore_eol && !immutable {
            self.run_command(Command::ToggleSetting(Setting::DiffIgnoreEol));
        }
        if changes_only != self.settings.diff_changes_only {
            self.run_command(Command::ToggleSetting(Setting::DiffChangesOnly));
        }
        let file = file.map(|(file, ..)| file);
        if let (Some(action), Some(file)) = (disk_action, file) {
            self.disk_changed(file, action);
        }
        match out.goto {
            // Ctrl/Cmd+click in the working copy: go to the definition, from the file's own
            // tab (the jump and Go back work as in the normal editor).
            Some(Goto::WorkingCopy(idx)) => {
                if let Some(file) = file {
                    self.activate_tab(file);
                    self.go_to_definition(idx, &ui.ctx().clone());
                }
            }
            Some(Goto::Text(text, idx)) => self.go_to_definition_in(&path, &text, idx, &ui.ctx().clone()),
            None => {}
        }
        if let (Some(hunk), Some((action, _))) = (out.hunk, button) {
            self.hunk_action(active, action, false, Some(hunk));
        } else if let Some(action) = navigate {
            self.hunk_action(active, action, false, None);
            ui.ctx().request_repaint();
        }
        if let Some((repo, reviewed, staged, _, next, _)) = review {
            if let Some(change) = review_step {
                self.open_diff(&change, staged);
            } else if review_stage {
                self.stage_review_file(repo, reviewed, next);
            }
        }
        open_path
    }
}

fn review_neighbors(changes: &[crate::git::FileChange], path: &str) -> (Option<crate::git::FileChange>, Option<crate::git::FileChange>) {
    let index = changes.iter().position(|change| change.path == path);
    (
        index.and_then(|i| i.checked_sub(1)).and_then(|i| changes.get(i)).cloned(),
        index.and_then(|i| changes.get(i + 1)).cloned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_and_advance_only_stages_the_reviewed_path() {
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
        let dir = std::env::temp_dir().join(format!("edittr-review-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        crate::vcs::init_git(&dir).unwrap();
        for name in ["a[1].txt", "a1.txt"] {
            std::fs::write(dir.join(name), "modified").unwrap();
        }
        app.repo = Some(dir.clone());
        app.vcs = Some(Vcs::Git);
        let change = |name: &str| crate::git::FileChange {
            path: name.into(),
            code: '?',
        };
        let path = "a[1].txt";
        let source = DiffSource::Vcs {
            repo: dir.clone(),
            vcs: Vcs::Git,
            change: change(path),
            staged: false,
        };
        app.show_tab(Tab::Diff(Box::new(DiffTab::new(
            path.into(),
            dir.join(path),
            "",
            source,
            false,
            false,
        ))));
        app.stage_review_file(dir.clone(), change(path), Some(change("a1.txt")));
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        while app.bg_task.is_some() || app.diff_rx.is_some() {
            app.poll_vcs(&ctx);
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        let status = Vcs::Git.status(&dir).unwrap();
        assert_eq!(status.staged.len(), 1);
        assert_eq!(status.staged[0].path, path);
        assert!(matches!(&app.tabs[app.active], Tab::Diff(d) if d.path == dir.join("a1.txt")));
        drop(app);
        worker.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn review_neighbors_stop_at_ends_and_ignore_missing_files() {
        let changes: Vec<_> = ["a", "b", "c"]
            .into_iter()
            .map(|path| crate::git::FileChange {
                path: path.into(),
                code: 'M',
            })
            .collect();
        let names = |(a, b): (Option<crate::git::FileChange>, Option<crate::git::FileChange>)| (a.map(|c| c.path), b.map(|c| c.path));
        assert_eq!(names(review_neighbors(&changes, "a")), (None, Some("b".into())));
        assert_eq!(names(review_neighbors(&changes, "b")), (Some("a".into()), Some("c".into())));
        assert_eq!(names(review_neighbors(&changes, "c")), (Some("b".into()), None));
        assert_eq!(names(review_neighbors(&changes, "missing")), (None, None));
    }

    fn live(base: &str) -> LiveDiff {
        LiveDiff::new(Path::new("a.txt"), base.into(), None)
    }

    #[test]
    fn ignores_only_cr_before_lf() {
        let mut live = live("a\r\nb\r\n");
        live.update_ops("a\nb\n", true);
        assert!(live.blocks().is_empty());
        assert!(live.only_line_endings);
        live.update_ops("a\nb\n", false);
        assert_eq!(live.blocks(), [0]);
        assert!(!live.only_line_endings);
        live.update_ops("a \nb", true);
        assert_eq!(live.blocks(), [0]);
        assert!(!live.only_line_endings);
        live.update_ops("a\nb", true);
        assert_eq!(live.blocks(), [1]);
    }

    #[test]
    fn maps_lines_through_the_diff() {
        let mut live = live("a\nb\nc\nd\ne\n");
        let new = "a\nX\nY\nc\nd\nZ\ne\n";
        let diff = similar::TextDiff::from_lines(live.base.as_str(), new);
        live.ops = diff.ops().iter().map(|op| op.as_tag_tuple()).collect();
        // Right "c" (line 3) is left line 2; right "e" (6) is left 4.
        assert_eq!(live.map(3.0, true), 2.0);
        assert_eq!(live.map(6.0, true), 4.0);
        assert_eq!(live.map(3.5, true), 2.5);
        // Inside a change: the start of the other side's block.
        assert_eq!(live.map(2.0, true), 1.0);
        assert_eq!(live.map(5.0, true), 4.0);
        // And back.
        assert_eq!(live.map(2.0, false), 3.0);
        assert_eq!(live.map(4.0, false), 6.0);
        assert_eq!(live.blocks(), vec![1, 5]);
        // Unchanged lines of the base are found in the working copy; changed ones aren't.
        assert_eq!(live.unchanged_on_right(2), Some(3));
        assert_eq!(live.unchanged_on_right(1), None);
    }

    #[test]
    fn follower_stopping_short_does_not_pull_the_leader_back() {
        // 50 lines added at the end: the base pane can't scroll as far as the working copy.
        let base: String = (0..100).map(|i| format!("{i}\n")).collect();
        let mut live = live(&base);
        live.update_ops(&(base + &"new\n".repeat(50)), false);
        // The user scrolls the right pane to line 120; the left is sent to line 100.
        assert_eq!(live.sync(0.0, 120.0), Some((true, 100.0)));
        // The left stops at 80 (its end): the right stays where the user put it.
        assert_eq!(live.sync(80.0, 120.0), None);
        // And keeps scrolling.
        assert_eq!(live.sync(80.0, 125.0), Some((true, 100.0)));
        // A real scroll of the left pane still leads.
        assert_eq!(live.sync(80.0, 125.0), None);
        assert_eq!(live.sync(40.0, 125.0), Some((false, 40.0)));
    }

    #[test]
    fn read_only_comparison_tints_changes_and_their_changed_part() {
        let mut tab = DiffTab::new(
            "test".into(),
            "file.txt".into(),
            "@@ -1,3 +1,3 @@\n one\n-two\n+twu\n three\n",
            DiffSource::Commit,
            false,
            false,
        );
        let live = tab.live.as_mut().unwrap();
        assert!(!live.editable());
        let right = live.right.take().unwrap();
        live.update(&right, true, true, false);
        assert_eq!((live.added, live.removed), (1, 1));
        assert_eq!(live.left.text, "one\ntwo\nthree\n");
        assert_eq!(right.text, "one\ntwu\nthree\n");
        // "o" -> "u" at byte 4 + 2 on both sides.
        let ranges = |chars: &[(Range<usize>, Color32)]| chars.iter().map(|(r, _)| (r.start, r.end)).collect::<Vec<_>>();
        assert_eq!(ranges(&live.left_chars), [(6, 7)]);
        assert_eq!(ranges(&live.right_chars), [(6, 7)]);
    }

    #[test]
    fn selected_lines_map_to_hunks_from_either_side() {
        let mut tab = DiffTab::new(
            "test".into(),
            "file.txt".into(),
            "@@ -1,3 +1 @@\n-one\n-two\n same\n",
            DiffSource::Commit,
            false,
            false,
        );
        let live = tab.live.as_mut().unwrap();
        let hunks: Vec<Hunk> = live.hunks().collect();
        assert_eq!(hunks, [Hunk { old: 0..2, new: 0..0 }]);
        // "two" selected on the left (old side): only that line of the deletion.
        let left = &mut live.left;
        left.ed.select(4..8);
        assert_eq!(selected_hunk(&hunks, left, true), Some(Hunk { old: 1..2, new: 0..0 }));
        left.ed.select(0..8);
        assert_eq!(selected_hunk(&hunks, left, true), Some(Hunk { old: 0..2, new: 0..0 }));
    }

    #[test]
    fn line_and_column_round_trip() {
        let text = "ab\ncdé\n\nx";
        assert_eq!(line_col(text, 5), (1, 2));
        assert_eq!(char_at(text, 1, 2), 5);
        assert_eq!(char_at(text, 2, 9), 7);
        assert_eq!(line_col(text, 8), (3, 0));
    }
}
