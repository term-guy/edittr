//! Find ranges for the editor and build replacements from an immutable text snapshot.

use crate::comments;
use crate::search::{self, Options};
use regex::{Captures, Regex};
use std::ops::Range;

const LARGE_FILE_BYTES: usize = 2 * 1024 * 1024;

pub fn needs_background(text: &str) -> bool {
    text.len() > LARGE_FILE_BYTES
}

/// Character offsets drive selection and navigation. Byte offsets drive painting.
/// Both lists come from the same ordered, non-overlapping regex matches.
#[derive(Default)]
pub struct Matches {
    pub chars: Vec<Range<usize>>,
    pub bytes: std::sync::Arc<Vec<Range<usize>>>,
}

pub fn find(text: &str, opts: &Options, lang: &str) -> Result<Matches, String> {
    if opts.query.is_empty() {
        return Ok(Matches::default());
    }
    let re = search::build_regex(opts)?;
    let skip = search::skipped(opts, lang, text);
    let (mut byte, mut chars) = (0, 0);
    let (chars, bytes) = re
        .find_iter(text)
        .filter(|m| !comments::contains(&skip, m.start()))
        .map(|m| {
            let start = chars + text[byte..m.start()].chars().count();
            byte = m.end();
            chars = start + m.as_str().chars().count();
            (start..chars, m.start()..m.end())
        })
        .unzip();
    Ok(Matches {
        chars,
        bytes: std::sync::Arc::new(bytes),
    })
}

pub struct Edit {
    pub text: String,
    pub count: usize,
    pub char_len: usize,
    /// Character position to start looking for the next match after replacing one.
    pub next: Option<usize>,
}

pub fn document_edit(text: &str, opts: &Options, replacement: &str, index: Option<usize>, lang: &str) -> Result<Option<Edit>, String> {
    if opts.query.is_empty() {
        return Ok(None);
    }
    let re = search::build_regex(opts)?;
    let skip = search::skipped(opts, lang, text);
    let kept = |caps: &Captures<'_>| !comments::contains(&skip, caps.get_match().start());
    let mut edit = Builder::new(text, replacement, opts.regex);
    if let Some(index) = index {
        if let Some(caps) = re.captures_iter(text).filter(kept).nth(index) {
            let m = caps.get_match();
            let start = text[..m.start()].chars().count();
            edit.add(&caps, 0);
            let inserted = edit.output[m.start()..].chars().count();
            return Ok(edit.finish(Some(start + inserted + usize::from(m.is_empty()))));
        }
    } else {
        for caps in re.captures_iter(text).filter(kept) {
            edit.add(&caps, 0);
        }
    }
    Ok(edit.finish(None))
}

/// Use the same line boundaries and nonempty matches as the Search panel.
pub fn project_edit(text: &str, re: &Regex, opts: &Options, replacement: &str, lang: &str) -> Option<Edit> {
    plan_project_edit(text, re, opts, replacement, lang, None)
}

/// Generate excerpts from the actual expanded replacement, without a second regex scan.
/// The original line number stays accurate even when an earlier replacement adds lines.
pub fn plan_project_edit(
    text: &str,
    re: &Regex,
    opts: &Options,
    replacement: &str,
    lang: &str,
    mut preview: Option<&mut Vec<String>>,
) -> Option<Edit> {
    if !opts.regex && !re.is_match(text) {
        return None;
    }
    let skip = search::skipped(opts, lang, text);
    let mut edit = Builder::new(text, replacement, opts.regex);
    let mut offset = 0;
    for (line_no, full) in text.split_inclusive('\n').enumerate() {
        let line = search::line_body(full);
        let mut first = None;
        for caps in re.captures_iter(line) {
            let m = caps.get_match();
            if !m.is_empty() && !comments::contains(&skip, offset + m.start()) {
                first.get_or_insert_with(|| (m.start(), edit.output.len() + (offset - edit.copied)));
                edit.add(&caps, offset);
            }
        }
        if let (Some(lines), Some((at, output_start))) = (preview.as_deref_mut(), first) {
            if lines.len() < 20 {
                let before = excerpt(line, "", at);
                let after = excerpt(&edit.output[output_start..], &line[edit.copied - offset..], at);
                lines.push(format!("Line {}\n− {before}\n+ {after}", line_no + 1));
            } else if lines.len() == 20 {
                lines.push("Showing the first 20 matching lines. All matches in this file are included.".into());
            }
        }
        offset += full.len();
    }
    edit.finish(None)
}

fn excerpt(text: &str, tail: &str, at: usize) -> String {
    let start = text.floor_char_boundary(at.saturating_sub(40));
    let mut chars = text[start..].chars().chain(tail.chars());
    let mut out: String = chars.by_ref().take(160).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    if start > 0 {
        out.insert(0, '…');
    }
    out
}

/// Regex replacements understand `\t`, `\n` and `\\` (a tab, a line break, a backslash);
/// other backslashes stay as typed.
fn unescape(replacement: &str) -> String {
    let mut out = String::with_capacity(replacement.len());
    let mut chars = replacement.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

struct Builder<'a> {
    original: &'a str,
    replacement: std::borrow::Cow<'a, str>,
    expand: bool,
    output: String,
    copied: usize,
    count: usize,
}

impl<'a> Builder<'a> {
    fn new(original: &'a str, replacement: &'a str, expand: bool) -> Self {
        Self {
            original,
            replacement: if expand { unescape(replacement).into() } else { replacement.into() },
            expand,
            output: String::new(),
            copied: 0,
            count: 0,
        }
    }

    fn add(&mut self, caps: &Captures<'_>, offset: usize) {
        let m = caps.get_match();
        if self.count == 0 {
            self.output.reserve(self.original.len());
        }
        self.output.push_str(&self.original[self.copied..offset + m.start()]);
        if self.expand {
            caps.expand(&self.replacement, &mut self.output);
        } else {
            self.output.push_str(&self.replacement);
        }
        self.copied = offset + m.end();
        self.count += 1;
    }

    fn finish(mut self, next: Option<usize>) -> Option<Edit> {
        if self.count == 0 {
            return None;
        }
        self.output.push_str(&self.original[self.copied..]);
        Some(Edit {
            char_len: self.output.chars().count(),
            text: self.output,
            count: self.count,
            next,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(query: &str) -> Options {
        Options {
            query: query.into(),
            ..Default::default()
        }
    }

    #[test]
    fn tabs_find_and_replace() {
        // A literal tab in the query and the replacement (typed with Ctrl+Tab).
        let edit = document_edit("a\tb\tc", &opts("\t"), "  ", None, "").unwrap().unwrap();
        assert_eq!(edit.text, "a  b  c");
        let edit = document_edit("a    b", &opts("    "), "\t", None, "").unwrap().unwrap();
        assert_eq!(edit.text, "a\tb");
        // Regex: \t finds tabs, and \t / \n / \\ in the replacement are a tab, a line break, a backslash.
        let mut o = opts(r"^( +)(\w)");
        o.regex = true;
        let edit = document_edit("    x\n  y", &o, r"\t$2", None, "").unwrap().unwrap();
        assert_eq!(edit.text, "\tx\n\ty");
        let mut o = opts(r"\t");
        o.regex = true;
        assert_eq!(document_edit("a\tb", &o, r"\n\\\q", None, "").unwrap().unwrap().text, "a\n\\\\qb");
        // Without regex the replacement is literal.
        assert_eq!(document_edit("a\tb", &opts("\t"), r"\t", None, "").unwrap().unwrap().text, r"a\tb");
    }

    #[test]
    fn expands_groups_from_the_current_match() {
        let mut o = opts(r"\b(\w+)-(\w+)\b");
        o.regex = true;
        let edit = document_edit("é-猫 foo-bar", &o, "$2/$1", Some(0), "").unwrap().unwrap();
        assert_eq!(edit.text, "猫/é foo-bar");
        assert_eq!(edit.next, Some(3));
        let edit = document_edit("é-猫 foo-bar", &o, "$2/$1", None, "").unwrap().unwrap();
        assert_eq!(edit.text, "猫/é bar/foo");
        assert_eq!(edit.count, 2);
    }

    #[test]
    fn treats_pattern_and_replacement_literally() {
        let edit = document_edit("a.b axb", &opts("a.b"), r"$1\n", None, "").unwrap().unwrap();
        assert_eq!(edit.text, r"$1\n axb");
    }

    #[test]
    fn honors_word_boundaries_and_case_with_unicode_offsets() {
        let mut o = opts("café");
        o.whole_word = true;
        o.match_case = true;
        assert_eq!(find("猫 café cafés CAFÉ\r\ncafé", &o, "").unwrap().chars, [2..6, 19..23]);
    }

    #[test]
    fn preserves_mixed_line_endings_and_project_match_boundaries() {
        let mut o = opts(r"^(world)$");
        o.regex = true;
        let text = "world\r\nworld\nhello world\r\nworld";
        let edit = project_edit(text, &search::build_regex(&o).unwrap(), &o, "<$1>", "").unwrap();
        assert_eq!(edit.text, "<world>\r\n<world>\nhello world\r\n<world>");
        assert_eq!(edit.count, 3);
    }

    #[test]
    fn advances_past_zero_width_matches() {
        let mut o = opts("^");
        o.regex = true;
        assert_eq!(find("a\nb", &o, "").unwrap().chars, [0..0, 2..2]);
        let edit = document_edit("a\nb", &o, "猫", Some(0), "").unwrap().unwrap();
        assert_eq!(edit.text, "猫a\nb");
        assert_eq!(edit.next, Some(2));
        assert!(project_edit("a\nb", &search::build_regex(&o).unwrap(), &o, "猫", "").is_none());
    }

    #[test]
    fn skips_matches_in_comments() {
        let text = "x = 1; // x\n/* x\nx */ x\n";
        let mut o = opts("x");
        o.skip_comments = true;
        assert_eq!(find(text, &o, "c").unwrap().chars, [0..1, 22..23]);
        assert_eq!(find(text, &o, "txt").unwrap().chars.len(), 5);
        assert_eq!(
            project_edit(text, &search::build_regex(&o).unwrap(), &o, "x", "c").unwrap().count,
            2
        );
        let edit = document_edit(text, &o, "y", None, "c").unwrap().unwrap();
        assert_eq!(edit.text, "y = 1; // x\n/* x\nx */ y\n");
        let edit = document_edit(text, &o, "y", Some(1), "c").unwrap().unwrap();
        assert_eq!(edit.text, "x = 1; // x\n/* x\nx */ y\n");
        let edit = project_edit(text, &search::build_regex(&o).unwrap(), &o, "y", "c").unwrap();
        assert_eq!(edit.text, "y = 1; // x\n/* x\nx */ y\n");
    }
}
