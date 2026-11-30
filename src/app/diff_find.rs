//! Find in a read-only comparison (side by side or inline): Ctrl+F opens a bar, matches of both
//! sides are highlighted, Enter / Shift+Enter (or F3) go through them.

use super::ic;
use eframe::egui::{self, Key, Modifiers};
use std::ops::Range;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Hit {
    pub row: usize,
    /// Left side (base) of a side-by-side row; false for the right side and inline lines.
    pub left: bool,
    /// Char range in the row's text.
    pub chars: Range<usize>,
}

#[derive(Default)]
pub(super) struct DiffFind {
    pub query: String,
    pub focus: bool,
    pub current: usize,
    pub hits: Vec<Hit>,
    /// (query, inline) the hits were found for.
    found_for: Option<(String, bool)>,
}

/// Case-insensitive matches of `needle` in `text`, as char ranges.
fn find_chars(text: &str, needle: &str) -> Vec<Range<usize>> {
    let lower = text.to_lowercase();
    // Lowercasing can change byte lengths outside ASCII: fall back to the text as is then.
    let (hay, needle) = if lower.len() == text.len() {
        (lower, needle.to_lowercase())
    } else {
        (text.to_owned(), needle.to_owned())
    };
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(at) = hay[from..].find(&needle) {
        let start = from + at;
        let end = start + needle.len();
        let c0 = text[..start].chars().count();
        out.push(c0..c0 + text[start..end].chars().count());
        from = end;
    }
    out
}

impl DiffFind {
    pub(super) fn open() -> Self {
        Self {
            focus: true,
            ..Default::default()
        }
    }

    /// Recomputes the hits when the query or the view changed. `rows` gives each row's
    /// (left text, right text).
    pub(super) fn update<'a>(&mut self, inline: bool, rows: impl Iterator<Item = (Option<&'a str>, Option<&'a str>)>) -> bool {
        let key = (self.query.clone(), inline);
        if self.found_for.as_ref() == Some(&key) {
            return false;
        }
        self.hits.clear();
        if !self.query.is_empty() {
            for (row, (left, right)) in rows.enumerate() {
                for (text, is_left) in [(left, true), (right, false)] {
                    if let Some(text) = text {
                        self.hits.extend(
                            find_chars(text, &self.query)
                                .into_iter()
                                .map(|chars| Hit { row, left: is_left, chars }),
                        );
                    }
                }
            }
        }
        self.found_for = Some(key);
        self.current = 0;
        true
    }

    /// Hits on one row and side, with whether each is the current one.
    pub(super) fn on(&self, row: usize, left: bool) -> impl Iterator<Item = (Range<usize>, bool)> + '_ {
        let start = self.hits.partition_point(|h| h.row < row);
        self.hits[start..]
            .iter()
            .enumerate()
            .take_while(move |(_, h)| h.row == row)
            .filter(move |(_, h)| h.left == left)
            .map(move |(i, h)| (h.chars.clone(), start + i == self.current))
    }

    /// The bar. Returns (close, row to show).
    pub(super) fn bar(&mut self, ui: &mut egui::Ui, first_visible_row: usize) -> (bool, Option<usize>) {
        let id = ui.make_persistent_id("diff-find");
        let focused = ui.memory(|m| m.has_focus(id));
        let mut step = None;
        if focused || self.hits.is_empty() {
            ui.input_mut(|i| {
                if i.consume_key(Modifiers::SHIFT, Key::Enter) || i.consume_key(Modifiers::SHIFT, Key::F3) {
                    step = Some(true);
                } else if i.consume_key(Modifiers::NONE, Key::Enter) || i.consume_key(Modifiers::NONE, Key::F3) {
                    step = Some(false);
                }
            });
        } else {
            ui.input_mut(|i| {
                if i.consume_key(Modifiers::SHIFT, Key::F3) {
                    step = Some(true);
                } else if i.consume_key(Modifiers::NONE, Key::F3) {
                    step = Some(false);
                }
            });
        }
        let mut close = ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
        let mut changed = false;
        ui.horizontal(|ui| {
            let r = ui.add(
                egui::TextEdit::singleline(&mut self.query)
                    .id(id)
                    .hint_text("Find in comparison")
                    .desired_width(220.0),
            );
            if std::mem::take(&mut self.focus) {
                r.request_focus();
            }
            changed = r.changed();
            let ready = !self.hits.is_empty();
            if ui
                .add_enabled(ready, egui::Button::new(ic::ARROW_UP).small())
                .on_hover_text("Previous match (Shift+Enter / Shift+F3)")
                .clicked()
            {
                step = Some(true);
            }
            if ui
                .add_enabled(ready, egui::Button::new(ic::ARROW_DOWN).small())
                .on_hover_text("Next match (Enter / F3)")
                .clicked()
            {
                step = Some(false);
            }
            match (self.query.is_empty(), self.hits.len()) {
                (true, _) => {}
                (false, 0) => {
                    ui.weak("No matches");
                }
                (false, n) => {
                    ui.weak(format!("{} of {n}", self.current.min(n - 1) + 1));
                }
            }
            close |= ui.small_button(ic::X).on_hover_text("Close find (Esc)").clicked();
        });
        if close || self.hits.is_empty() {
            return (close, None);
        }
        let n = self.hits.len();
        if changed {
            // From where the user is looking.
            self.current = self.hits.iter().position(|h| h.row >= first_visible_row).unwrap_or(0);
            return (false, Some(self.hits[self.current].row));
        }
        match step {
            Some(back) => {
                self.current = if back { (self.current + n - 1) % n } else { (self.current + 1) % n };
                (false, Some(self.hits[self.current].row))
            }
            None => (false, None),
        }
    }
}

/// Paints find hits over a laid-out line (`origin`: where the galley is drawn).
pub(super) fn paint_hits(
    painter: &egui::Painter,
    galley: &egui::Galley,
    origin: egui::Pos2,
    y: egui::Rangef,
    hits: impl Iterator<Item = (Range<usize>, bool)>,
) {
    use egui::text::CCursor;
    for (chars, current) in hits {
        let x0 = galley.pos_from_cursor(CCursor::new(chars.start)).min.x;
        let x1 = galley.pos_from_cursor(CCursor::new(chars.end)).min.x;
        let color = if current {
            egui::Color32::from_rgba_unmultiplied(255, 150, 30, 150)
        } else {
            egui::Color32::from_rgba_unmultiplied(230, 200, 60, 80)
        };
        painter.rect_filled(egui::Rect::from_x_y_ranges(origin.x + x0..=origin.x + x1, y), 2.0, color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_on_both_sides_in_row_order() {
        let rows = [
            (Some("let Foo = 1;"), Some("let foo = 2;")),
            (None, Some("bar")),
            (Some("é foo"), None),
        ];
        let mut find = DiffFind {
            query: "FOO".into(),
            ..Default::default()
        };
        assert!(find.update(false, rows.iter().copied()));
        let found: Vec<(usize, bool, Range<usize>)> = find.hits.iter().map(|h| (h.row, h.left, h.chars.clone())).collect();
        assert_eq!(found, [(0, true, 4..7), (0, false, 4..7), (2, true, 2..5)]);
        assert!(!find.update(false, rows.iter().copied()), "same query: kept");
        assert_eq!(find.on(0, false).collect::<Vec<_>>(), [(4..7, false)]);
        assert_eq!(find.on(0, true).collect::<Vec<_>>(), [(4..7, true)]);
    }
}
