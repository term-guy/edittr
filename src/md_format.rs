//! Markdown formatting for the editor's toolbar and shortcuts (bold, lists, tables, ...),
//! plus Jira wiki constructs that "Copy for Jira" passes through. Each action is one
//! replacement of the text, and the selection to show afterwards.

use std::ops::Range;

/// Text colors offered for Jira's `{color}`.
pub(crate) const JIRA_COLORS: &[&str] = &["red", "green", "blue", "orange", "purple", "grey"];

/// Jira emoticons: (markup, description).
pub(crate) const JIRA_EMOTICONS: &[(&str, &str)] = &[
    ("(/)", "check mark"),
    ("(x)", "cross"),
    ("(!)", "warning"),
    ("(?)", "question"),
    ("(i)", "information"),
    ("(y)", "thumbs up"),
    ("(n)", "thumbs down"),
    ("(on)", "light bulb on"),
    ("(off)", "light bulb off"),
    ("(*)", "star"),
    (":)", "smile"),
    (":(", "sad"),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Action {
    Bold,
    Italic,
    Strikethrough,
    InlineCode,
    Link,
    /// 1–6; 0 makes the lines plain text again.
    Heading(u8),
    BulletList,
    NumberedList,
    TaskList,
    Quote,
    CodeBlock,
    Rule,
    /// A new table, or the selected lines (tab / comma separated) as a table.
    Table {
        columns: u8,
        rows: u8,
    },
    JiraMention,
    /// Index into [`JIRA_COLORS`].
    JiraColor(u8),
    JiraPanel,
    JiraNoformat,
    /// Index into [`JIRA_EMOTICONS`].
    JiraEmoticon(u8),
}

/// Replace `range` with `insert`, then select `select` (byte offsets in the new text).
#[derive(Debug, PartialEq)]
pub(crate) struct Edit {
    pub range: Range<usize>,
    pub insert: String,
    pub select: Range<usize>,
}

pub(crate) fn apply(text: &str, sel: Range<usize>, action: Action) -> Edit {
    let sel = sel.start.min(text.len())..sel.end.min(text.len());
    match action {
        Action::Bold => wrap(text, sel, "**", "**"),
        Action::Italic => wrap(text, sel, "_", "_"),
        Action::Strikethrough => wrap(text, sel, "~~", "~~"),
        Action::InlineCode => wrap(text, sel, "`", "`"),
        Action::Link => link(text, sel),
        Action::Heading(level) => lines(text, sel, |line, _| {
            let (indent, rest) = split_indent(line);
            let hashes = rest.chars().take_while(|&c| c == '#').count();
            let (old, body) = if (1..=6).contains(&hashes) && rest[hashes..].starts_with([' ', '\t']) {
                (hashes, rest[hashes..].trim_start())
            } else if (1..=6).contains(&hashes) && rest.len() == hashes {
                (hashes, "")
            } else {
                (0, rest)
            };
            if level == 0 || old == usize::from(level) {
                format!("{indent}{body}")
            } else {
                format!("{indent}{} {body}", "#".repeat(usize::from(level.min(6))))
            }
        }),
        Action::BulletList => list(text, sel, List::Bullet),
        Action::NumberedList => list(text, sel, List::Numbered),
        Action::TaskList => list(text, sel, List::Task),
        Action::Quote => {
            let quoted = selected_lines(text, &sel).all(|line| line.trim().is_empty() || line.trim_start().starts_with('>'));
            lines(text, sel, |line, _| {
                if quoted {
                    let (indent, rest) = split_indent(line);
                    let rest = rest.strip_prefix('>').map_or(rest, |r| r.strip_prefix(' ').unwrap_or(r));
                    format!("{indent}{rest}")
                } else if line.is_empty() {
                    ">".into()
                } else {
                    format!("> {line}")
                }
            })
        }
        Action::CodeBlock => fence(text, sel, "```", "```"),
        Action::JiraNoformat => fence(text, sel, "{noformat}", "{noformat}"),
        Action::JiraPanel => {
            let mut edit = fence(text, sel.clone(), "{panel:title=Title}", "{panel}");
            // Select the title to type over it.
            let title = edit.range.start + edit.insert.find("Title").unwrap_or(0);
            edit.select = title..title + "Title".len();
            edit
        }
        Action::Rule => block(text, sel, "---".into(), 3..3),
        Action::Table { columns, rows } => table(text, sel, usize::from(columns.max(1)), usize::from(rows.max(1))),
        Action::JiraMention => insert_selecting(sel, "[~", "username", "]", text),
        Action::JiraColor(i) => {
            let color = JIRA_COLORS.get(usize::from(i)).unwrap_or(&"red");
            wrap(text, sel, &format!("{{color:{color}}}"), "{color}")
        }
        Action::JiraEmoticon(i) => {
            let markup = JIRA_EMOTICONS.get(usize::from(i)).map_or("(/)", |e| e.0);
            // Emoticons need a space (or the line start) before them.
            let space = if sel.start > 0 && !text[..sel.start].ends_with([' ', '\n', '\t']) {
                " "
            } else {
                ""
            };
            let insert = format!("{space}{markup} ");
            let end = sel.start + insert.len();
            Edit {
                range: sel,
                insert,
                select: end..end,
            }
        }
    }
}

/// `prefix` + `middle` + `suffix` over the selection, with `middle` selected.
fn insert_selecting(sel: Range<usize>, prefix: &str, middle: &str, suffix: &str, text: &str) -> Edit {
    let middle = if sel.is_empty() { middle } else { &text[sel.clone()] };
    let start = sel.start + prefix.len();
    Edit {
        insert: format!("{prefix}{middle}{suffix}"),
        range: sel,
        select: start..start + middle.len(),
    }
}

/// Toggle `open`/`close` around the selection (or insert the pair at the caret).
fn wrap(text: &str, sel: Range<usize>, open: &str, close: &str) -> Edit {
    // Keep the spaces of a double-clicked word outside the markers.
    let inner = &text[sel.clone()];
    let start = sel.start + (inner.len() - inner.trim_start().len());
    let end = (sel.end - (inner.len() - inner.trim_end().len())).max(start);
    let selected = &text[start..end];
    // Already wrapped, markers selected too: unwrap.
    if selected.len() >= open.len() + close.len() && selected.starts_with(open) && selected.ends_with(close) {
        let body = &selected[open.len()..selected.len() - close.len()];
        return Edit {
            range: start..end,
            insert: body.to_owned(),
            select: start..start + body.len(),
        };
    }
    // Markers just outside the selection: unwrap.
    if start >= open.len() && text[..start].ends_with(open) && text[end..].starts_with(close) {
        let from = start - open.len();
        return Edit {
            range: from..end + close.len(),
            insert: selected.to_owned(),
            select: from..from + selected.len(),
        };
    }
    let open_end = start + open.len();
    Edit {
        range: start..end,
        insert: format!("{open}{selected}{close}"),
        select: open_end..open_end + selected.len(),
    }
}

fn link(text: &str, sel: Range<usize>) -> Edit {
    let selected = text[sel.clone()].trim();
    if selected.starts_with("http://") || selected.starts_with("https://") || selected.starts_with("mailto:") {
        // A selected address: type the link text.
        return Edit {
            insert: format!("[]({selected})"),
            range: sel.clone(),
            select: sel.start + 1..sel.start + 1,
        };
    }
    if sel.is_empty() {
        return insert_selecting(sel, "[", "text", "](https://)", text);
    }
    let insert = format!("[{selected}](https://)");
    let url = sel.start + selected.len() + 3;
    Edit {
        insert,
        range: sel,
        select: url..url + "https://".len(),
    }
}

/// Byte range of the whole lines the selection touches (a selection ending at a line
/// start doesn't take that line).
fn line_range(text: &str, sel: &Range<usize>) -> Range<usize> {
    let start = text[..sel.start].rfind('\n').map_or(0, |i| i + 1);
    let mut end = sel.end;
    if end > sel.start && end > start && text[..end].ends_with('\n') {
        end -= 1;
    }
    let end = text[end..].find('\n').map_or(text.len(), |i| end + i);
    start..end.max(start)
}

fn selected_lines<'a>(text: &'a str, sel: &Range<usize>) -> std::str::Split<'a, char> {
    text[line_range(text, sel)].split('\n')
}

fn split_indent(line: &str) -> (&str, &str) {
    let body = line.trim_start_matches([' ', '\t']);
    (&line[..line.len() - body.len()], body)
}

/// Rewrite each selected line; the caret keeps its place in its line's text, a selection
/// covers the new lines.
fn lines(text: &str, sel: Range<usize>, mut change: impl FnMut(&str, usize) -> String) -> Edit {
    let range = line_range(text, &sel);
    let old: Vec<&str> = text[range.clone()].split('\n').collect();
    let new: Vec<String> = old.iter().enumerate().map(|(i, line)| change(line, i)).collect();
    let insert = new.join("\n");
    let select = if sel.is_empty() {
        // Same distance from the end of the (first) line.
        let from_end = old[0].len().saturating_sub(sel.start - range.start);
        let caret = range.start + new[0].len().saturating_sub(from_end);
        caret..caret
    } else {
        range.start..range.start + insert.len()
    };
    Edit { range, insert, select }
}

#[derive(Clone, Copy, PartialEq)]
enum List {
    Bullet,
    Numbered,
    Task,
}

/// The kind of list item a line is, and the length of its marker (with the space after it).
fn list_marker(body: &str) -> Option<(List, usize)> {
    let bytes = body.as_bytes();
    if bytes.len() >= 2 && matches!(bytes[0], b'-' | b'*' | b'+') && bytes[1] == b' ' {
        let rest = &body[2..];
        if rest.len() >= 4 && rest.starts_with('[') && matches!(&rest[1..2], " " | "x" | "X") && rest[2..].starts_with("] ") {
            return Some((List::Task, 6));
        }
        return Some((List::Bullet, 2));
    }
    let digits = body.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 && body[digits..].starts_with(". ") {
        return Some((List::Numbered, digits + 2));
    }
    None
}

fn list(text: &str, sel: Range<usize>, kind: List) -> Edit {
    let all = selected_lines(text, &sel)
        .filter(|line| !line.trim().is_empty())
        .all(|line| list_marker(split_indent(line).1).is_some_and(|(k, _)| k == kind));
    let mut number = 0;
    lines(text, sel, |line, _| {
        let (indent, body) = split_indent(line);
        let body = list_marker(body).map_or(body, |(_, len)| &body[len..]);
        if all {
            return format!("{indent}{body}");
        }
        if line.trim().is_empty() {
            return line.to_owned();
        }
        number += 1;
        match kind {
            List::Bullet => format!("{indent}- {body}"),
            List::Numbered => format!("{indent}{number}. {body}"),
            List::Task => format!("{indent}- [ ] {body}"),
        }
    })
}

/// Put `block` on lines of its own after the caret's line (with blank lines around it);
/// `select` is relative to the block.
fn block(text: &str, sel: Range<usize>, block: String, select: Range<usize>) -> Edit {
    let line = line_range(text, &(sel.end..sel.end));
    let current = &text[line.clone()];
    let (at, before) = if current.trim().is_empty() {
        let prev_blank = line.start == 0 || text[..line.start - 1].rsplit('\n').next().is_some_and(|l| l.trim().is_empty());
        (line.start..line.end, if prev_blank { "" } else { "\n" })
    } else {
        (line.end..line.end, "\n\n")
    };
    let rest = &text[at.end..];
    let after = if rest.is_empty() || (rest.starts_with('\n') && !rest.starts_with("\n\n")) {
        "\n"
    } else if rest.starts_with("\n\n") {
        ""
    } else {
        "\n\n"
    };
    let insert = format!("{before}{block}{after}");
    let base = at.start + before.len();
    Edit {
        range: at,
        insert,
        select: base + select.start..base + select.end,
    }
}

/// Fence the selected lines (or an empty block at the caret).
fn fence(text: &str, sel: Range<usize>, open: &str, close: &str) -> Edit {
    if sel.is_empty() {
        let caret = open.len() + 1;
        return block(text, sel, format!("{open}\n\n{close}"), caret..caret);
    }
    let range = line_range(text, &sel);
    let body = &text[range.clone()];
    let insert = format!("{open}\n{body}\n{close}");
    // The caret after the opening fence (a code block's language goes there).
    let caret = range.start + open.len();
    Edit {
        range,
        insert,
        select: caret..caret,
    }
}

fn table_row(cells: &[String]) -> String {
    format!("| {} |", cells.join(" | "))
}

fn table(text: &str, sel: Range<usize>, columns: usize, rows: usize) -> Edit {
    if !sel.is_empty() {
        // The selected lines as a table: tab separated (from a spreadsheet), else comma separated.
        let range = line_range(text, &sel);
        let source: Vec<&str> = text[range.clone()].lines().filter(|l| !l.trim().is_empty()).collect();
        let tabs = source.iter().any(|l| l.contains('\t'));
        let mut cells: Vec<Vec<String>> = source
            .iter()
            .map(|line| {
                let parts: Vec<&str> = if tabs {
                    line.split('\t').collect()
                } else {
                    line.split(',').collect()
                };
                parts.iter().map(|c| c.trim().replace('|', "\\|")).collect()
            })
            .collect();
        let width = cells.iter().map(Vec::len).max().unwrap_or(1);
        if width > 1 {
            for row in &mut cells {
                row.resize(width, String::new());
            }
            let mut out = vec![table_row(&cells[0]), table_row(&vec!["---".to_owned(); width])];
            out.extend(cells[1..].iter().map(|row| table_row(row)));
            let insert = out.join("\n");
            let select = range.start..range.start + insert.len();
            return Edit { range, insert, select };
        }
    }
    let header: Vec<String> = (1..=columns).map(|n| format!("Column {n}")).collect();
    let mut out = vec![table_row(&header), table_row(&vec!["---".to_owned(); columns])];
    out.extend((0..rows).map(|_| table_row(&vec![String::new(); columns])));
    let block_text = out.join("\n");
    // Select the first header to type over it.
    block(text, sel.end..sel.end, block_text, 2..2 + "Column 1".len())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Apply an action to text with the selection marked by `[` `]` (or a caret `|`);
    /// returns the result with the new selection marked the same way.
    fn run(marked: &str, action: Action) -> String {
        let (text, sel) = if let Some(caret) = marked.find('|') {
            (marked.replacen('|', "", 1), caret..caret)
        } else {
            let start = marked.find('[').unwrap();
            let end = marked.find(']').unwrap() - 1;
            (marked.replacen('[', "", 1).replacen(']', "", 1), start..end)
        };
        let edit = apply(&text, sel, action);
        let mut out = text.clone();
        out.replace_range(edit.range, &edit.insert);
        if edit.select.is_empty() {
            out.insert(edit.select.start, '|');
        } else {
            out.insert(edit.select.end, ']');
            out.insert(edit.select.start, '[');
        }
        out
    }

    #[test]
    fn inline_styles_toggle() {
        assert_eq!(run("a [word] b", Action::Bold), "a **[word]** b");
        assert_eq!(run("a **[word]** b", Action::Bold), "a [word] b");
        assert_eq!(run("a [**word**] b", Action::Bold), "a [word] b");
        assert_eq!(run("a [word ]b", Action::Italic), "a _[word]_ b");
        assert_eq!(run("x|", Action::Strikethrough), "x~~|~~");
        assert_eq!(run("[f()]", Action::InlineCode), "`[f()]`");
        assert_eq!(run("[hi]", Action::JiraColor(0)), "{color:red}[hi]{color}");
    }

    #[test]
    fn links() {
        assert_eq!(run("see [docs]", Action::Link), "see [docs]([https://])");
        assert_eq!(run("[https://x.io]", Action::Link), "[|](https://x.io)");
        assert_eq!(run("|", Action::Link), "[[text]](https://)");
        assert_eq!(run("hi |", Action::JiraMention), "hi [~[username]]");
    }

    #[test]
    fn headings_and_lists() {
        assert_eq!(run("Ti|tle", Action::Heading(2)), "## Ti|tle");
        assert_eq!(run("## Ti|tle", Action::Heading(1)), "# Ti|tle");
        assert_eq!(run("## Ti|tle", Action::Heading(2)), "Ti|tle");
        assert_eq!(run("# Ti|tle", Action::Heading(0)), "Ti|tle");
        assert_eq!(run("[a\nb\n]c", Action::BulletList), "[- a\n- b]\nc");
        assert_eq!(run("[- a\n- b]", Action::BulletList), "[a\nb]");
        assert_eq!(run("[- a\n\n- b]", Action::NumberedList), "[1. a\n\n2. b]");
        assert_eq!(run("  it|em", Action::TaskList), "  - [ ] it|em");
        assert_eq!(run("- [x] do|ne", Action::TaskList), "do|ne");
        assert_eq!(run("[a\nb]", Action::Quote), "[> a\n> b]");
        assert_eq!(run("[> a\n> b]", Action::Quote), "[a\nb]");
    }

    #[test]
    fn blocks() {
        assert_eq!(run("text|", Action::CodeBlock), "text\n\n```\n|\n```\n");
        assert_eq!(run("[let a;\nlet b;]", Action::CodeBlock), "```|\nlet a;\nlet b;\n```");
        assert_eq!(run("a|\n\nb", Action::Rule), "a\n\n---|\n\nb");
        assert_eq!(run("a\n|\nb", Action::Rule), "a\n\n---|\n\nb");
        assert_eq!(run("[x]", Action::JiraPanel), "{panel:title=[Title]}\nx\n{panel}");
        assert_eq!(run("[x]", Action::JiraNoformat), "{noformat}|\nx\n{noformat}");
        assert_eq!(run("hi |", Action::JiraEmoticon(0)), "hi (/) |");
        assert_eq!(run("hi|", Action::JiraEmoticon(0)), "hi (/) |");
    }

    #[test]
    fn tables() {
        assert_eq!(
            run("Intro|", Action::Table { columns: 2, rows: 1 }),
            "Intro\n\n| [Column 1] | Column 2 |\n| --- | --- |\n|  |  |\n"
        );
        assert_eq!(
            run("[Name\tAge\nAda\t36]", Action::Table { columns: 3, rows: 3 }),
            "[| Name | Age |\n| --- | --- |\n| Ada | 36 |]"
        );
        assert_eq!(
            run("[a,b\nc]", Action::Table { columns: 3, rows: 3 }),
            "[| a | b |\n| --- | --- |\n| c |  |]"
        );
    }
}
