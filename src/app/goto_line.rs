//! Go to line (Ctrl+G): a small box at the top of the editor, `line` or `line:column`.

use super::{App, Tab};
use eframe::egui::{self, Key, Modifiers};
use regex::Regex;
use std::sync::LazyLock;

#[derive(Default)]
pub(super) struct GotoLine {
    text: String,
    focus: bool,
}

/// `"12"` or `"12:5"` (1-based) to a 0-based (line, column).
fn parse(text: &str) -> Option<(usize, usize)> {
    let mut parts = text.trim().splitn(2, [':', ',']);
    let line = parts.next()?.trim().parse::<usize>().ok()?;
    let col = match parts.next().map(str::trim) {
        Some("") | None => 1,
        Some(col) => col.parse::<usize>().ok()?,
    };
    Some((line.max(1) - 1, col.max(1) - 1))
}

/// A line (and column, or line range) at the end of a Go to file query, 0-based:
/// `file.c:183`, `file.c:183:5`, `file.c:183-190` (also `–` and `—`), or as in repository
/// links: `file.c#L183`, `file.c#L183C5`, `file.c#L183-L190`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct LineTarget {
    pub(super) line: usize,
    pub(super) col: usize,
    /// Last line of a range (inclusive).
    pub(super) end: Option<usize>,
}

/// The `#L…` end of a query, also while it is still being typed (`#L`, `#L183-L`), so the
/// matches stay in the list.
static FRAGMENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)#L(?:(\d+)(?:C(\d*))?(?:\s*[-\u{2013}\u{2014}]\s*(?:L?(\d*)(?:C\d*)?)?)?)?$").unwrap());

/// Split `query` into the file-name part and an optional line target. Only a suffix
/// after the last `:` that is all line syntax counts, so `C:\x` stays a name.
pub(super) fn split_line_target(query: &str) -> (&str, Option<LineTarget>) {
    let query = query.trim();
    let number = |s: &str| s.trim().parse::<usize>().ok().map(|n| n.max(1) - 1);
    if let Some(m) = FRAGMENT.captures(query) {
        let part = |i: usize| m.get(i).and_then(|n| number(n.as_str()));
        let target = part(1).map(|line| LineTarget {
            line,
            col: part(2).unwrap_or(0),
            end: part(3).filter(|&e| e > line),
        });
        return (&query[..m.get(0).map_or(query.len(), |m| m.start())], target);
    }
    let Some(colon) = query.rfind(':') else { return (query, None) };
    // `file:183:5`: the column comes after a second colon.
    let (name, rest) = match query[..colon].rfind(':') {
        Some(first) if query[first + 1..colon].trim().parse::<usize>().is_ok() => (&query[..first], &query[first + 1..]),
        _ => (&query[..colon], &query[colon + 1..]),
    };
    let rest = rest.trim();
    if rest.is_empty() {
        return (name, None);
    }
    let (head, end) = match rest.split_once(['-', '\u{2013}', '\u{2014}']) {
        Some((head, end)) => match number(end) {
            Some(end) => (head, Some(end)),
            None => return (query, None),
        },
        None => (rest, None),
    };
    let (line, col) = match head.split_once(':') {
        Some((line, col)) => (number(line), number(col)),
        None => (number(head), Some(0)),
    };
    match (line, col) {
        (Some(line), Some(col)) => (
            name,
            Some(LineTarget {
                line,
                col,
                end: end.filter(|&e| e > line),
            }),
        ),
        _ => (query, None),
    }
}

/// Select `target` in `doc`: a caret at line:col, or whole lines for a range.
/// Past the end: the last line; past a line's end: its end.
pub(super) fn select_target(doc: &mut super::Doc, target: LineTarget) {
    let lines = doc.text.split('\n').count();
    let last = lines.saturating_sub(1);
    let line = target.line.min(last);
    let len_of = |l: usize| doc.text.split('\n').nth(l).map_or(0, |s| s.trim_end_matches('\r').chars().count());
    let at = |l: usize, c: usize| crate::symbols::selection(&doc.text, l, (c..c).into()).0;
    doc.goto = Some(match target.end {
        Some(end) => {
            let end = end.min(last);
            (at(line, 0), at(end, len_of(end)))
        }
        None => {
            let c = at(line, target.col.min(len_of(line)));
            (c, c)
        }
    });
}

impl App {
    /// The text Ctrl+G moves in when the active tab isn't a file: a comparison's focused pane
    /// (the working copy of an editable one is its file's document), or the shown change of a
    /// commit or a stash.
    fn goto_doc(&mut self) -> Option<&mut super::Doc> {
        if let Some(Tab::Diff(d)) = self.tabs.get(self.active)
            && !d.has_find_target()
        {
            let working = self.live_diff_doc(self.active)?;
            return match self.tabs.get_mut(working)? {
                Tab::File(doc) => Some(doc),
                _ => None,
            };
        }
        match self.tabs.get_mut(self.active)? {
            Tab::Diff(d) => d.find_target(),
            Tab::Graph => self.graph_detail.focused_doc(),
            Tab::Stash(view) => view.detail.focused_doc(),
            _ => None,
        }
    }

    pub(super) fn open_goto_line(&mut self) {
        if (self.split.is_some() && self.split_focused)
            || matches!(self.tabs.get(self.active), Some(Tab::File(_) | Tab::Large(_) | Tab::Hex(_)))
            || self.goto_doc().is_some()
        {
            self.goto_line = Some(GotoLine {
                text: String::new(),
                focus: true,
            });
        }
    }

    pub(super) fn goto_line_dialog(&mut self, ctx: &egui::Context) {
        if self.goto_line.is_none() {
            return;
        }
        let index = self.split.filter(|_| self.split_focused).unwrap_or(self.active);
        let same = self.split_focused && self.split == Some(self.active);
        if same && let Some(Tab::File(doc)) = self.tabs.get_mut(index) {
            doc.swap_view();
        }
        self.show_goto_line(ctx, index);
        if same && let Some(Tab::File(doc)) = self.tabs.get_mut(index) {
            doc.swap_view();
        }
    }

    fn show_goto_line(&mut self, ctx: &egui::Context, index: usize) {
        let doc_hint = |doc: &super::Doc| line_hint(doc.line_col().0 + 1, doc.text.lines().count().max(1));
        let (hint, hex_size) = match self.tabs.get(index) {
            Some(Tab::File(doc)) => (doc_hint(doc), None),
            Some(Tab::Large(v)) => (line_hint(v.window.0 + 1, v.index.lines()), None),
            Some(Tab::Hex(v)) if v.size() != 0 => (v.goto_hint(), Some(v.size())),
            _ => match self.goto_doc() {
                Some(doc) => (doc_hint(doc), None),
                None => {
                    self.goto_line = None;
                    return;
                }
            },
        };
        let Some(state) = &mut self.goto_line else { return };
        let mut close = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
        let mut go = None;
        let mut offset = None;
        let hex_view = match self.tabs.get(index) {
            Some(Tab::Hex(v)) => Some(&**v),
            _ => None,
        };
        egui::Window::new(if hex_size.is_some() { "Go to offset" } else { "Go to line" })
            .id(egui::Id::unique("goto_line"))
            .title_bar(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_TOP, [0.0, 60.0])
            .fixed_size([340.0, 0.0])
            .show(ctx, |ui| {
                let r = ui.add(
                    egui::TextEdit::singleline(&mut state.text)
                        .hint_text(hint)
                        .desired_width(f32::INFINITY),
                );
                if std::mem::take(&mut state.focus) {
                    r.request_focus();
                }
                let submit = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                if let (Some(_), Some(view)) = (hex_size, hex_view) {
                    let target = crate::hex::parse_offset(&state.text).and_then(|value| view.offset_for(value));
                    if !state.text.trim().is_empty() && target.is_none() {
                        ui.colored_label(ui.visuals().error_fg_color, "Enter an in-range value, e.g. 255 or 0xFF");
                    }
                    if submit {
                        offset = target;
                        if target.is_none() {
                            r.request_focus();
                        }
                    }
                } else {
                    let target = parse(&state.text);
                    if !state.text.trim().is_empty() && target.is_none() {
                        ui.colored_label(ui.visuals().error_fg_color, "Type a line number, e.g. 120 or 120:8");
                    }
                    if submit {
                        go = target;
                        close |= target.is_none();
                    }
                }
            });
        if let Some((line, col)) = go {
            match self.tabs.get_mut(index) {
                Some(Tab::File(doc)) => select_target(doc, LineTarget { line, col, end: None }),
                Some(Tab::Large(v)) => v.scroll_to = Some(line.min(v.index.lines().saturating_sub(1))),
                _ => {
                    if let Some(doc) = self.goto_doc() {
                        select_target(doc, LineTarget { line, col, end: None });
                    }
                }
            }
            close = true;
        }
        if let Some(offset) = offset
            && let Some(Tab::Hex(viewer)) = self.tabs.get_mut(index)
        {
            viewer.go_to(offset);
            close = true;
        }
        if close {
            self.goto_line = None;
        }
    }
}

fn line_hint(current: usize, total: usize) -> String {
    format!("Line (1-{total}), or line:column. Now on line {current}")
}

#[cfg(test)]
mod tests {
    use super::super::{App, DiffSource, DiffTab, SettingsWriter, Startup, Tab};
    use super::{LineTarget, parse, split_line_target};
    use eframe::egui;

    #[test]
    fn goes_to_lines_in_read_only_comparisons() {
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
        let patch = "@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n";
        let diff = DiffTab::new("t".into(), "x.txt".into(), patch, DiffSource::Commit, false, false);
        app.tabs.push(Tab::Diff(Box::new(diff)));
        app.active = app.tabs.len() - 1;
        app.open_goto_line();
        assert!(app.goto_line.is_some());
        // The "after" pane has the focus by default.
        let doc = app.goto_doc().expect("a pane to go to a line in");
        assert_eq!(doc.text, "a\nB\nc\n");
        super::select_target(
            doc,
            LineTarget {
                line: 2,
                col: 0,
                end: None,
            },
        );
        assert_eq!(doc.goto, Some((4, 4)));
        drop(app);
        worker.join().unwrap();
    }

    #[test]
    fn splits_line_targets_off_file_queries() {
        let t = |line, col, end| Some(LineTarget { line, col, end });
        assert_eq!(split_line_target("main.c"), ("main.c", None));
        assert_eq!(split_line_target("main.c:183"), ("main.c", t(182, 0, None)));
        assert_eq!(split_line_target("main.c:183:5"), ("main.c", t(182, 4, None)));
        assert_eq!(split_line_target("main.c:183-190"), ("main.c", t(182, 0, Some(189))));
        assert_eq!(split_line_target("main.c:183\u{2013}190"), ("main.c", t(182, 0, Some(189))));
        assert_eq!(split_line_target("main.c:183\u{2014}190"), ("main.c", t(182, 0, Some(189))));
        assert_eq!(split_line_target("main.c:183 - 190"), ("main.c", t(182, 0, Some(189))));
        assert_eq!(split_line_target("src/ui/main.c:7"), ("src/ui/main.c", t(6, 0, None)));
        assert_eq!(split_line_target(":42"), ("", t(41, 0, None)));
        // Not line syntax: the whole query is a name.
        assert_eq!(split_line_target(r"C:\proj\main.c"), (r"C:\proj\main.c", None));
        assert_eq!(split_line_target("main.c:abc"), ("main.c:abc", None));
        assert_eq!(split_line_target("main.c:"), ("main.c", None));
        // A range ending before it starts is just its first line.
        assert_eq!(split_line_target("a.c:10-3"), ("a.c", t(9, 0, None)));
    }

    #[test]
    fn splits_lines_written_as_in_repository_links_off_file_queries() {
        let t = |line, col, end| Some(LineTarget { line, col, end });
        assert_eq!(split_line_target("file.c#L124"), ("file.c", t(123, 0, None)));
        assert_eq!(split_line_target(" src/file.c#l124 "), ("src/file.c", t(123, 0, None)));
        assert_eq!(split_line_target(r"C:\p\file.c#L124"), (r"C:\p\file.c", t(123, 0, None)));
        assert_eq!(split_line_target("file.c#L12C5"), ("file.c", t(11, 4, None)));
        assert_eq!(split_line_target("file.c#L12-L20"), ("file.c", t(11, 0, Some(19))));
        assert_eq!(split_line_target("file.c#L12-20"), ("file.c", t(11, 0, Some(19))));
        assert_eq!(split_line_target("file.c#L12C5-L20C3"), ("file.c", t(11, 4, Some(19))));
        assert_eq!(split_line_target("file.c#L20-L12"), ("file.c", t(19, 0, None)));
        assert_eq!(split_line_target("#L42"), ("", t(41, 0, None)));
        // Still being typed.
        assert_eq!(split_line_target("file.c#L"), ("file.c", None));
        assert_eq!(split_line_target("file.c#L12-L"), ("file.c", t(11, 0, None)));
        // A `#` in a name.
        assert_eq!(split_line_target("C#"), ("C#", None));
        assert_eq!(split_line_target("C#/Lib.cs"), ("C#/Lib.cs", None));
        assert_eq!(split_line_target("C#/Lib.cs:7"), ("C#/Lib.cs", t(6, 0, None)));
    }

    #[test]
    fn parses_line_and_column() {
        assert_eq!(parse("12"), Some((11, 0)));
        assert_eq!(parse(" 12:5 "), Some((11, 4)));
        assert_eq!(parse("12,5"), Some((11, 4)));
        assert_eq!(parse("12:"), Some((11, 0)));
        assert_eq!(parse("0"), Some((0, 0)));
        assert_eq!(parse("x"), None);
        assert_eq!(parse("3:y"), None);
    }
}
