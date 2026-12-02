//! Turns a unified diff into aligned side-by-side rows.

use std::{borrow::Cow, fmt::Write as _, ops::Range};

pub struct FileDiff {
    pub text: String,
    pub only_line_endings: bool,
}

impl FileDiff {
    pub fn new(text: String, unfiltered: Option<&str>) -> Self {
        let only_line_endings = text.is_empty() && unfiltered.is_some_and(|patch| patch.lines().any(|line| line.starts_with("@@ ")));
        Self { text, only_line_endings }
    }
}

const NO_NEWLINE: &str = "\\ No newline at end of file";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    pub old: Range<usize>,
    pub new: Range<usize>,
}

impl Hunk {
    pub fn reversed(self) -> Self {
        Self {
            old: self.new,
            new: self.old,
        }
    }

    pub fn intersects(&self, lines: &Range<usize>) -> bool {
        !self.new.is_empty() && self.new.start < lines.end && self.new.end > lines.start
    }

    pub fn at(&self, line: usize, last_line: usize) -> bool {
        if self.new.is_empty() {
            self.new.start.min(last_line) == line
        } else {
            self.new.contains(&line)
        }
    }

    /// Slice additions and one-for-one replacements on line boundaries.
    pub fn selected(&self, lines: &Range<usize>) -> Option<Self> {
        let start = self.new.start.max(lines.start);
        let end = self.new.end.min(lines.end);
        if start >= end {
            return None;
        }
        if start == self.new.start && end == self.new.end {
            return Some(self.clone());
        }
        let old = if self.old.is_empty() {
            self.old.clone()
        } else if self.old.len() == self.new.len() {
            self.old.start + (start - self.new.start)..self.old.start + (end - self.new.start)
        } else {
            return None;
        };
        Some(Self { old, new: start..end })
    }
}

pub fn changed_blocks(old: &str, new: &str) -> Vec<Hunk> {
    similar::TextDiff::configure()
        .algorithm(similar::Algorithm::Myers)
        .timeout(std::time::Duration::from_millis(500))
        .diff_slices(
            &old.split_inclusive('\n').collect::<Vec<_>>(),
            &new.split_inclusive('\n').collect::<Vec<_>>(),
        )
        .ops()
        .iter()
        .filter(|op| op.tag() != similar::DiffTag::Equal)
        .map(|op| Hunk {
            old: op.old_range(),
            new: op.new_range(),
        })
        .collect()
}

/// A single change, with up to three lines of exact preimage context.
pub fn patch_block(old: &[&str], start: usize, end: usize, insert: &[&str]) -> String {
    let before = start.saturating_sub(3);
    let after = end.saturating_add(3).min(old.len());
    let old_count = after - before;
    let new_count = old_count - (end - start) + insert.len();
    let mut patch = format!(
        "@@ -{},{} +{},{} @@\n",
        before + usize::from(old_count != 0),
        old_count,
        before + usize::from(new_count != 0),
        new_count,
    );
    for (tag, lines) in [
        (' ', &old[before..start]),
        ('-', &old[start..end]),
        ('+', insert),
        (' ', &old[end..after]),
    ] {
        for line in lines {
            patch.push(tag);
            patch.push_str(line);
            if !line.ends_with('\n') {
                let _ = writeln!(patch, "\n{NO_NEWLINE}");
            }
        }
    }
    patch
}

/// The editor stores LF internally and writes its configured line endings on save.
pub fn with_editor_eol(text: &str, crlf: bool) -> Cow<'_, str> {
    if crlf {
        Cow::Owned(text.replace('\n', "\r\n"))
    } else {
        Cow::Borrowed(text)
    }
}

pub fn without_cr_at_eol(text: &str, ignore_eol: bool) -> Cow<'_, str> {
    if ignore_eol && text.as_bytes().windows(2).any(|pair| pair == b"\r\n") {
        Cow::Owned(text.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(text)
    }
}

/// Generate hunks using normalized comparison keys and the original text for display.
pub fn unified_hunks(old: &str, new: &str, ignore_eol: bool, context: usize, mut header: impl FnMut(&str) -> String) -> String {
    let old_lines: Vec<_> = old.split_inclusive('\n').collect();
    let new_lines: Vec<_> = new.split_inclusive('\n').collect();
    let old = without_cr_at_eol(old, ignore_eol);
    let new = without_cr_at_eol(new, ignore_eol);
    let diff = similar::TextDiff::from_slices(
        &old.split_inclusive('\n').collect::<Vec<_>>(),
        &new.split_inclusive('\n').collect::<Vec<_>>(),
    );
    let mut out = String::new();
    for hunk in diff.unified_diff().context_radius(context).iter_hunks() {
        let _ = writeln!(out, "{}", header(&hunk.header().to_string()));
        for change in hunk.iter_changes() {
            let line = match change.old_index() {
                Some(i) => old_lines[i],
                None => new_lines[change.new_index().unwrap()],
            };
            let _ = write!(out, "{}{line}", change.tag());
            if !line.ends_with('\n') {
                let _ = writeln!(out, "\n{NO_NEWLINE}");
            }
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Same,
    /// Line differs between the two sides (removed on the left, added on the right).
    Changed,
    /// Only on the left.
    Removed,
    /// Only on the right.
    Added,
    /// Gap between hunks: `n` unchanged lines not shown.
    Gap(usize),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Side {
    pub line: usize, // 1-based
    pub text: String,
    /// Char range that actually changed within the line (for Changed rows).
    pub hl: Option<Range<usize>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub kind: Kind,
    pub left: Option<Side>,
    pub right: Option<Side>,
}

pub struct SideBySide {
    pub rows: Vec<Row>,
    /// Set for binary files, renames without content, etc.
    pub note: Option<String>,
}

pub fn side_by_side(unified: &str) -> SideBySide {
    let mut rows = Vec::new();
    let mut note = None;
    let (mut dels, mut adds): (Vec<Side>, Vec<Side>) = (Vec::new(), Vec::new());
    let (mut ln, mut rn) = (0usize, 0usize);
    let mut in_hunk = false;
    let mut last_old_end = 0usize;
    for line in unified.lines() {
        if let Some(h) = line.strip_prefix("@@ ") {
            flush(&mut rows, &mut dels, &mut adds);
            let (old_start, new_start) = parse_hunk_header(h);
            if old_start > last_old_end + 1 && !rows.is_empty() {
                rows.push(Row {
                    kind: Kind::Gap(old_start - last_old_end - 1),
                    left: None,
                    right: None,
                });
            } else if rows.is_empty() && old_start > 1 {
                rows.push(Row {
                    kind: Kind::Gap(old_start - 1),
                    left: None,
                    right: None,
                });
            }
            ln = old_start;
            rn = new_start;
            // Lines before the hunk count as seen, even if it only adds lines.
            last_old_end = old_start - 1;
            in_hunk = true;
            continue;
        }
        if !in_hunk {
            if line.starts_with("Binary files") {
                note = Some("Binary file changed".into());
            }
            continue;
        }
        match line.as_bytes().first() {
            Some(b' ') => {
                flush(&mut rows, &mut dels, &mut adds);
                let text = line[1..].to_string();
                rows.push(Row {
                    kind: Kind::Same,
                    left: Some(Side {
                        line: ln,
                        text: text.clone(),
                        hl: None,
                    }),
                    right: Some(Side { line: rn, text, hl: None }),
                });
                ln += 1;
                rn += 1;
                last_old_end = ln - 1;
            }
            Some(b'-') => {
                dels.push(Side {
                    line: ln,
                    text: line[1..].to_string(),
                    hl: None,
                });
                ln += 1;
                last_old_end = ln - 1;
            }
            Some(b'+') => {
                adds.push(Side {
                    line: rn,
                    text: line[1..].to_string(),
                    hl: None,
                });
                rn += 1;
            }
            Some(b'\\') => {} // "\ No newline at end of file"
            None => {
                // Some tools strip the leading space of empty context lines.
                flush(&mut rows, &mut dels, &mut adds);
                rows.push(Row {
                    kind: Kind::Same,
                    left: Some(Side {
                        line: ln,
                        text: String::new(),
                        hl: None,
                    }),
                    right: Some(Side {
                        line: rn,
                        text: String::new(),
                        hl: None,
                    }),
                });
                ln += 1;
                rn += 1;
            }
            _ => {
                flush(&mut rows, &mut dels, &mut adds);
                in_hunk = false; // next file header in a multi-file diff
            }
        }
    }
    flush(&mut rows, &mut dels, &mut adds);
    if rows.is_empty() && note.is_none() {
        note = Some(if unified.trim().is_empty() {
            "No changes".into()
        } else {
            "No text changes (mode or rename only)".into()
        });
    }
    SideBySide { rows, note }
}

/// Pair up a block of removed and added lines row by row.
fn flush(rows: &mut Vec<Row>, dels: &mut Vec<Side>, adds: &mut Vec<Side>) {
    let n = dels.len().max(adds.len());
    let mut d = dels.drain(..);
    let mut a = adds.drain(..);
    for _ in 0..n {
        let (mut l, mut r) = (d.next(), a.next());
        let kind = match (&l, &r) {
            (Some(_), Some(_)) => Kind::Changed,
            (Some(_), None) => Kind::Removed,
            _ => Kind::Added,
        };
        if let (Some(ls), Some(rs)) = (&mut l, &mut r) {
            let (lh, rh) = changed_ranges(&ls.text, &rs.text);
            ls.hl = Some(lh);
            rs.hl = Some(rh);
        }
        rows.push(Row { kind, left: l, right: r });
    }
}

/// Unchanged lines shown around each change in the "Changes only" views.
pub const CONTEXT: usize = 3;

/// Line ranges (0-based: old, new) of an unchanged stretch or a change.
pub type Op = (similar::DiffTag, Range<usize>, Range<usize>);

/// The two texts compared by side-by-side rows, and their unchanged stretches and changes
/// (the blocks of the patch the rows came from). Lines a hunk-only patch leaves out are
/// blank lines, so line numbers stay right.
pub fn sides(rows: &[Row]) -> (String, String, Vec<Op>) {
    use similar::DiffTag;
    let (mut left, mut right) = (String::new(), String::new());
    let mut ops: Vec<Op> = Vec::new();
    let (mut ln, mut rn) = (0usize, 0usize);
    let push = |ops: &mut Vec<Op>, tag: DiffTag, l: usize, r: usize, ln: usize, rn: usize| {
        let same_kind = |t: DiffTag| (t == DiffTag::Equal) == (tag == DiffTag::Equal);
        match ops.last_mut() {
            Some((t, old, new)) if same_kind(*t) && old.end == ln && new.end == rn => {
                old.end += l;
                new.end += r;
                if *t != DiffTag::Equal {
                    *t = match (old.start == old.end, new.start == new.end) {
                        (false, false) => DiffTag::Replace,
                        (false, true) => DiffTag::Delete,
                        _ => DiffTag::Insert,
                    };
                }
            }
            _ => ops.push((tag, ln..ln + l, rn..rn + r)),
        }
    };
    for row in rows {
        match row.kind {
            Kind::Gap(n) => {
                for _ in 0..n {
                    left.push('\n');
                    right.push('\n');
                }
                push(&mut ops, DiffTag::Equal, n, n, ln, rn);
                ln += n;
                rn += n;
            }
            kind => {
                let (l, r) = (usize::from(row.left.is_some()), usize::from(row.right.is_some()));
                if let Some(side) = &row.left {
                    left.push_str(&side.text);
                    left.push('\n');
                }
                if let Some(side) = &row.right {
                    right.push_str(&side.text);
                    right.push('\n');
                }
                let tag = match kind {
                    Kind::Same => DiffTag::Equal,
                    Kind::Removed => DiffTag::Delete,
                    Kind::Added => DiffTag::Insert,
                    _ => DiffTag::Replace,
                };
                push(&mut ops, tag, l, r, ln, rn);
                ln += l;
                rn += r;
            }
        }
    }
    (left, right, ops)
}

/// A unified diff (usually with the whole file as context) cut down to `context` unchanged
/// lines around each change, with a hunk header per remaining stretch.
pub fn collapse_unified(lines: &[String], context: usize) -> Vec<String> {
    let changed = |l: &str| l.starts_with(['-', '+']);
    let mut out = Vec::new();
    let mut i = 0;
    let mut in_hunk = false;
    while i < lines.len() {
        let line = &lines[i];
        let Some(header) = line.strip_prefix("@@ ") else {
            if in_hunk && !line.starts_with([' ', '-', '+', '\\']) && !line.is_empty() {
                in_hunk = false; // next file's header
            }
            out.push(line.clone());
            i += 1;
            continue;
        };
        in_hunk = true;
        let (mut old, mut new) = parse_hunk_header(header);
        i += 1;
        let start = i;
        while i < lines.len() && (lines[i].is_empty() || lines[i].starts_with([' ', '-', '+', '\\'])) {
            i += 1;
        }
        let body = &lines[start..i];
        if !body.iter().any(|l| changed(l)) {
            out.push(line.clone());
            out.extend(body.iter().cloned());
            continue;
        }
        // Lines (old, new) numbers of each body line and whether it is kept.
        let mut near = vec![usize::MAX; body.len()];
        let mut last = None;
        for (j, l) in body.iter().enumerate() {
            if changed(l) {
                last = Some(j);
            }
            near[j] = last.map_or(usize::MAX, |c| j - c);
        }
        last = None;
        for (j, l) in body.iter().enumerate().rev() {
            if changed(l) {
                last = Some(j);
            }
            if let Some(c) = last {
                near[j] = near[j].min(c - j);
            }
        }
        let mut keep: Vec<bool> = body.iter().enumerate().map(|(j, l)| changed(l) || near[j] <= context).collect();
        for j in 1..body.len() {
            if body[j].starts_with('\\') {
                keep[j] = keep[j - 1];
            }
        }
        // Emit each kept stretch under its own header.
        let mut j = 0;
        while j < body.len() {
            if !keep[j] {
                if !body[j].starts_with('\\') {
                    if !body[j].starts_with('+') {
                        old += 1;
                    }
                    if !body[j].starts_with('-') {
                        new += 1;
                    }
                }
                j += 1;
                continue;
            }
            let (old_start, new_start) = (old, new);
            let first = j;
            while j < body.len() && keep[j] {
                if !body[j].starts_with('\\') {
                    if !body[j].starts_with('+') {
                        old += 1;
                    }
                    if !body[j].starts_with('-') {
                        new += 1;
                    }
                }
                j += 1;
            }
            let (old_n, new_n) = (old - old_start, new - new_start);
            // An empty side names the line before it, as git does.
            let at = |start: usize, n: usize| if n == 0 { start - 1 } else { start };
            out.push(format!("@@ -{},{old_n} +{},{new_n} @@", at(old_start, old_n), at(new_start, new_n)));
            out.extend(body[first..j].iter().cloned());
        }
    }
    out
}

/// The lines of an unchanged stretch `len` lines long that the "Changes only" view hides,
/// keeping `context` lines next to the changes before (`!first`) and after (`!last`) it.
pub fn hidden_unchanged(len: usize, first: bool, last: bool, context: usize) -> Option<Range<usize>> {
    if first && last {
        return None; // no changes at all
    }
    let start = if first { 0 } else { context };
    let end = if last { len } else { len.saturating_sub(context) };
    (end > start + 1).then_some(start..end)
}

/// "-12,5 +12,7 @@ fn foo" -> (12, 12)
fn parse_hunk_header(h: &str) -> (usize, usize) {
    let mut it = h.split_whitespace();
    let num = |s: Option<&str>, sign: char| {
        let s = s.and_then(|s| s.strip_prefix(sign)).unwrap_or("");
        let (start, count) = s.split_once(',').unwrap_or((s, "1"));
        let start = start.parse::<usize>().unwrap_or(1);
        if count == "0" { start.saturating_add(1) } else { start.max(1) }
    };
    (num(it.next(), '-'), num(it.next(), '+'))
}

/// Char ranges of the differing middle part of two lines (common prefix/suffix removed).
pub fn changed_ranges(a: &str, b: &str) -> (Range<usize>, Range<usize>) {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let prefix = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let max_suffix = a.len().min(b.len()) - prefix;
    let suffix = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take(max_suffix)
        .take_while(|(x, y)| x == y)
        .count();
    (prefix..a.len() - suffix, prefix..b.len() - suffix)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(s: &SideBySide) -> Vec<String> {
        s.rows
            .iter()
            .map(|r| {
                let side = |x: &Option<Side>| x.as_ref().map(|s| format!("{}:{}", s.line, s.text)).unwrap_or("-".into());
                match r.kind {
                    Kind::Gap(n) => format!("... {n}"),
                    k => format!("{k:?} {} | {}", side(&r.left), side(&r.right)),
                }
            })
            .collect()
    }

    #[test]
    fn aligns_changes() {
        let diff = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -3,5 +3,6 @@ ctx\n a\n-b\n-c\n+B\n+C\n+D\n d\n-e\n f\n";
        assert_eq!(
            show(&side_by_side(diff)),
            [
                "... 2",
                "Same 3:a | 3:a",
                "Changed 4:b | 4:B",
                "Changed 5:c | 5:C",
                "Added - | 6:D",
                "Same 6:d | 7:d",
                "Removed 7:e | -",
                "Same 8:f | 8:f",
            ]
        );
    }

    #[test]
    fn gaps_between_hunks_and_new_files() {
        let diff = "@@ -1,2 +1,2 @@\n-a\n+A\n b\n@@ -10,1 +10,1 @@\n-x\n+X\n";
        let rows = show(&side_by_side(diff));
        assert_eq!(rows[2], "... 7");
        let new_file = "--- /dev/null\n+++ b/n\n@@ -0,0 +1,2 @@\n+one\n+two\n";
        assert_eq!(show(&side_by_side(new_file)), ["Added - | 1:one", "Added - | 2:two"]);
        assert_eq!(
            side_by_side("Binary files a/x and b/x differ\n").note.as_deref(),
            Some("Binary file changed")
        );
    }

    #[test]
    fn side_by_side_tracks_change_ranges_with_empty_sides() {
        let diff = "@@ -2,0 +3,1 @@\n+added\n@@ -6,1 +6,0 @@\n-removed\n";
        use similar::DiffTag::*;
        let (_, _, ops) = sides(&side_by_side(diff).rows);
        assert_eq!(
            ops,
            [(Equal, 0..2, 0..2), (Insert, 2..2, 2..3), (Equal, 2..5, 3..6), (Delete, 5..6, 6..6)]
        );
    }

    #[test]
    fn highlights_only_the_changed_part() {
        assert_eq!(changed_ranges("let x = 1;", "let x = 42;"), (8..9, 8..10));
        assert_eq!(changed_ranges("abc", "abc"), (3..3, 3..3));
        assert_eq!(changed_ranges("aXa", "aa"), (1..2, 1..1)); // suffix can't overlap prefix
        assert_eq!(changed_ranges("héllo", "hallo"), (1..2, 1..2));
    }

    /// A whole-file unified diff of 20 lines with line 10 changed.
    fn whole_file() -> String {
        let mut diff = String::from("@@ -1,20 +1,20 @@\n");
        for i in 1..=20 {
            if i == 10 {
                diff.push_str("-old 10\n+new 10\n");
            } else {
                diff.push_str(&format!(" line {i}\n"));
            }
        }
        diff
    }

    #[test]
    fn sides_rebuild_both_texts_and_the_changes() {
        use similar::DiffTag;
        let sbs = side_by_side(&whole_file());
        let (left, right, ops) = sides(&sbs.rows);
        assert_eq!(left.lines().nth(9), Some("old 10"));
        assert_eq!(right.lines().nth(9), Some("new 10"));
        assert_eq!((left.lines().count(), right.lines().count()), (20, 20));
        assert_eq!(
            ops,
            [
                (DiffTag::Equal, 0..9, 0..9),
                (DiffTag::Replace, 9..10, 9..10),
                (DiffTag::Equal, 10..20, 10..20)
            ]
        );
        // A hunk-only patch: the lines it leaves out are blank, so numbers stay right.
        let (left, right, ops) = sides(&side_by_side("@@ -3,2 +3,1 @@\n a\n-b\n").rows);
        assert_eq!((left.as_str(), right.as_str()), ("\n\na\nb\n", "\n\na\n"));
        assert_eq!(ops, [(DiffTag::Equal, 0..3, 0..3), (DiffTag::Delete, 3..4, 3..3)]);
    }

    #[test]
    fn collapses_unified_with_new_hunk_headers() {
        let lines: Vec<String> = whole_file().lines().map(str::to_string).collect();
        let out = collapse_unified(&lines, 3);
        assert_eq!(out[0], "@@ -7,7 +7,7 @@");
        assert_eq!(out.len(), 1 + 3 + 2 + 3);
        assert_eq!(out[4], "-old 10");
        // A change at the very end, with no trailing newline.
        let lines: Vec<String> = [
            "@@ -1,6 +1,6 @@",
            " a",
            " b",
            " c",
            " d",
            " e",
            "-f",
            "\\ No newline at end of file",
            "+g",
        ]
        .map(str::to_string)
        .to_vec();
        let out = collapse_unified(&lines, 2);
        assert_eq!(out, ["@@ -4,3 +4,3 @@", " d", " e", "-f", "\\ No newline at end of file", "+g"]);
        // A pure insertion keeps git's "line before" numbering for the empty side.
        let lines: Vec<String> = ["@@ -1,4 +1,5 @@", " a", " b", " c", " d", "+e"].map(str::to_string).to_vec();
        assert_eq!(collapse_unified(&lines, 0), ["@@ -4,0 +5,1 @@", "+e"]);
    }

    #[test]
    fn hidden_unchanged_keeps_context_next_to_changes() {
        assert_eq!(hidden_unchanged(10, true, false, 3), Some(0..7));
        assert_eq!(hidden_unchanged(10, false, true, 3), Some(3..10));
        assert_eq!(hidden_unchanged(10, false, false, 3), Some(3..7));
        assert_eq!(hidden_unchanged(7, false, false, 3), None);
        assert_eq!(hidden_unchanged(10, true, true, 3), None);
    }
}
