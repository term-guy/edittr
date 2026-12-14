//! A Markdown document flattened into source-anchored blocks for the preview.

use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use std::{iter::Peekable, ops::Range, sync::Arc};

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Style {
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub strike: bool,
    pub link: Option<String>,
    /// Inside an image: the text is its alt text, kept with the image block.
    pub image: bool,
}

#[derive(Debug, PartialEq)]
pub(crate) struct Span {
    pub text: String,
    pub style: Style,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Marker {
    Bullet,
    Number(u64),
    Task(bool),
}

#[derive(Debug, PartialEq)]
pub(crate) enum Content {
    Text {
        heading: u8,
        spans: Vec<Span>,
    },
    Code {
        language: String,
        text: String,
    },
    Table {
        align: Arc<[Alignment]>,
        header: bool,
        cells: Vec<Vec<Span>>,
    },
    Rule,
    /// An image on its own row, after the text of its paragraph.
    Image {
        url: String,
        alt: String,
    },
}

#[derive(Debug, PartialEq)]
pub(crate) struct Block {
    pub line: usize,
    pub indent: usize,
    pub quotes: usize,
    pub marker: Option<Marker>,
    pub content: Content,
}

pub(crate) fn parse(source: &str) -> Vec<Block> {
    // Jira-style tables (rows of `|cell|` or `||header||`, no `|---|` line) are read here; the
    // Markdown parser gets blank lines in their place, so every block keeps its source line.
    let (source, tables) = pipe_tables(source);
    let mut blocks = parse_markdown(&source);
    for table in tables {
        let at = blocks.partition_point(|b| b.line <= table.line);
        blocks.insert(at, table);
    }
    blocks
}

/// Whether `line` is a table row: it starts with `|` (indented less than a code block).
fn is_row(line: &str) -> bool {
    let rest = line.trim_start();
    line.len() - rest.len() < 4 && rest.starts_with('|')
}

/// A Markdown table's `|---|:--:|` line.
fn is_delimiter(line: &str) -> bool {
    let line = line.trim();
    line.contains('-') && line.chars().all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
}

/// The cells of a Jira-style row: (header, text). `||` starts a header cell, `|` a normal one
/// (`||Heading|cell|` is a row with a header column); `\|` is a literal pipe.
fn row_cells(line: &str) -> Vec<(bool, &str)> {
    let line = line.trim();
    let mut header = line.starts_with("||");
    let mut rest = &line[if header { 2 } else { 1 }..];
    let mut cells = Vec::new();
    loop {
        let bytes = rest.as_bytes();
        let end = (0..bytes.len()).find(|&i| bytes[i] == b'|' && (i == 0 || bytes[i - 1] != b'\\'));
        let Some(end) = end else {
            if !rest.trim().is_empty() {
                cells.push((header, rest));
            }
            return cells;
        };
        cells.push((header, &rest[..end]));
        rest = &rest[end..];
        header = rest.starts_with("||");
        rest = &rest[if header { 2 } else { 1 }..];
        if rest.trim().is_empty() {
            return cells;
        }
    }
}

/// The inline content of a table cell; Jira's `\\` and `<br>` break its line.
fn cell_spans(text: &str, header: bool) -> Vec<Span> {
    let text = text.trim().replace("\\\\", "<br>");
    let mut spans = parse_markdown(&text)
        .into_iter()
        .find_map(|block| match block.content {
            Content::Text { spans, .. } => Some(spans),
            _ => None,
        })
        .unwrap_or_default();
    for span in &mut spans {
        span.style.bold |= header;
    }
    spans
}

/// Takes Jira-style tables out of `source`: the text with blank lines in their place, and their rows.
/// Runs of `|` lines whose second line is `|---|` are Markdown tables and stay.
fn pipe_tables(source: &str) -> (std::borrow::Cow<'_, str>, Vec<Block>) {
    let lines: Vec<&str> = source.split('\n').collect();
    let mut taken = vec![false; lines.len()];
    let mut tables = Vec::new();
    let mut fence: Option<&str> = None;
    let mut i = 0;
    while i < lines.len() {
        let text = lines[i].trim_start();
        if let Some(f) = fence {
            if text.starts_with(f) {
                fence = None;
            }
            i += 1;
            continue;
        }
        if let Some(f) = ["```", "~~~"].into_iter().find(|f| text.starts_with(f)) {
            fence = Some(f);
            i += 1;
            continue;
        }
        if !is_row(lines[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < lines.len() && is_row(lines[i]) {
            i += 1;
        }
        if i - start >= 2 && is_delimiter(lines[start + 1]) {
            continue;
        }
        let rows: Vec<_> = (start..i).map(|l| row_cells(lines[l])).collect();
        let columns = rows.iter().map(Vec::len).max().unwrap_or(0).max(1);
        for (l, cells) in (start..i).zip(rows) {
            taken[l] = true;
            let header = !cells.is_empty() && cells.iter().all(|(header, _)| *header);
            let mut cells: Vec<Vec<Span>> = cells.into_iter().map(|(h, text)| cell_spans(text, h)).collect();
            cells.resize_with(columns, Vec::new);
            tables.push(Block {
                line: l,
                indent: 0,
                quotes: 0,
                marker: None,
                content: Content::Table {
                    align: vec![Alignment::None; columns].into(),
                    header,
                    cells,
                },
            });
        }
    }
    if tables.is_empty() {
        return (source.into(), tables);
    }
    let text = lines
        .iter()
        .zip(&taken)
        .map(|(line, taken)| if *taken { "" } else { *line })
        .collect::<Vec<_>>()
        .join("\n");
    (text.into(), tables)
}

fn parse_markdown(source: &str) -> Vec<Block> {
    let events = Parser::new_ext(
        source,
        Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS | Options::ENABLE_STRIKETHROUGH,
    )
    .into_offset_iter();
    let mut parser = Blocks {
        events: events.peekable(),
        breaks: source.match_indices('\n').map(|(index, _)| index).collect(),
        blocks: Vec::new(),
        images: Vec::new(),
    };
    parser.read(None, 0, 0, None);
    parser.blocks
}

struct Blocks<'a, I: Iterator<Item = (Event<'a>, Range<usize>)>> {
    events: Peekable<I>,
    breaks: Vec<usize>,
    blocks: Vec<Block>,
    /// Images (address, alt text) of the inline content being read.
    images: Vec<(String, String)>,
}

impl<'a, I: Iterator<Item = (Event<'a>, Range<usize>)>> Blocks<'a, I> {
    fn read(&mut self, end: Option<TagEnd>, indent: usize, quotes: usize, mut marker: Option<Marker>) {
        while let Some((event, range)) = self.events.next() {
            let line = self.line(range.start);
            let content = match event {
                Event::End(tag) if end == Some(tag) => break,
                Event::Start(Tag::Paragraph) => Content::Text {
                    heading: 0,
                    spans: self.inline(Some(TagEnd::Paragraph), &mut marker),
                },
                Event::Start(Tag::Heading { level, .. }) => Content::Text {
                    heading: level as u8,
                    spans: self.inline(Some(TagEnd::Heading(level)), &mut marker),
                },
                Event::Start(Tag::BlockQuote(quote)) => {
                    self.read(Some(TagEnd::BlockQuote(quote)), indent, quotes + 1, marker.take());
                    continue;
                }
                Event::Start(Tag::List(number)) => {
                    self.list(number, indent, quotes);
                    continue;
                }
                Event::Start(Tag::CodeBlock(kind)) => {
                    let language = match kind {
                        CodeBlockKind::Fenced(info) => info.split_whitespace().next().unwrap_or_default().to_owned(),
                        CodeBlockKind::Indented => String::new(),
                    };
                    let text = self.literal(TagEnd::CodeBlock);
                    Content::Code { language, text }
                }
                Event::Start(Tag::HtmlBlock) => Content::Text {
                    heading: 0,
                    spans: vec![Span {
                        text: self.literal(TagEnd::HtmlBlock),
                        style: Style::default(),
                    }],
                },
                Event::Start(Tag::Table(align)) => {
                    self.table(align.into(), indent, quotes);
                    continue;
                }
                Event::Rule => Content::Rule,
                event => {
                    // Tight lists omit the Paragraph start/end events.
                    let mut spans = Vec::new();
                    let mut styles = vec![Style::default()];
                    self.span(event, &mut spans, &mut styles, &mut marker);
                    self.more_inline(None, &mut marker, &mut spans, &mut styles);
                    if spans.is_empty() && self.images.is_empty() {
                        continue;
                    }
                    Content::Text { heading: 0, spans }
                }
            };
            let images = std::mem::take(&mut self.images);
            let only_images = !images.is_empty()
                && matches!(&content, Content::Text { spans, .. } if spans.iter().all(|span| span.text.trim().is_empty()));
            if !only_images {
                self.blocks.push(Block {
                    line,
                    indent,
                    quotes,
                    marker: marker.take(),
                    content,
                });
            }
            for (url, alt) in images {
                self.blocks.push(Block {
                    line,
                    indent,
                    quotes,
                    marker: marker.take(),
                    content: Content::Image { url, alt },
                });
            }
        }
    }

    fn line(&self, offset: usize) -> usize {
        self.breaks.partition_point(|&n| n < offset)
    }

    fn list(&mut self, mut number: Option<u64>, indent: usize, quotes: usize) {
        while let Some((event, _)) = self.events.next() {
            match event {
                Event::Start(Tag::Item) => {
                    let marker = number.map_or(Marker::Bullet, Marker::Number);
                    self.read(Some(TagEnd::Item), indent + 1, quotes, Some(marker));
                    number = number.map(|n| n.saturating_add(1));
                }
                Event::End(TagEnd::List(_)) => break,
                _ => {}
            }
        }
    }

    fn table(&mut self, align: Arc<[Alignment]>, indent: usize, quotes: usize) {
        let mut cells = Vec::new();
        let mut line = 0;
        while let Some((event, range)) = self.events.next() {
            match event {
                Event::Start(Tag::TableHead | Tag::TableRow) => line = self.line(range.start),
                Event::Start(Tag::TableCell) => {
                    let mut cell = self.inline(Some(TagEnd::TableCell), &mut None);
                    // Images in a cell stay its text.
                    for (_, alt) in std::mem::take(&mut self.images) {
                        cell.push(Span {
                            text: alt,
                            style: Style {
                                italic: true,
                                ..Style::default()
                            },
                        });
                    }
                    cells.push(cell);
                }
                Event::End(tag @ (TagEnd::TableHead | TagEnd::TableRow)) => {
                    self.blocks.push(Block {
                        line,
                        indent,
                        quotes,
                        marker: None,
                        content: Content::Table {
                            align: align.clone(),
                            header: tag == TagEnd::TableHead,
                            cells: std::mem::take(&mut cells),
                        },
                    });
                }
                Event::End(TagEnd::Table) => break,
                _ => {}
            }
        }
    }

    fn literal(&mut self, end: TagEnd) -> String {
        let mut text = String::new();
        for (event, _) in self.events.by_ref() {
            match event {
                Event::End(tag) if tag == end => break,
                Event::Text(value) | Event::Html(value) => text.push_str(&value),
                _ => {}
            }
        }
        text
    }

    fn inline(&mut self, end: Option<TagEnd>, marker: &mut Option<Marker>) -> Vec<Span> {
        let mut spans = Vec::new();
        self.more_inline(end, marker, &mut spans, &mut vec![Style::default()]);
        spans
    }

    fn more_inline(&mut self, end: Option<TagEnd>, marker: &mut Option<Marker>, spans: &mut Vec<Span>, styles: &mut Vec<Style>) {
        while let Some((event, _)) = self.events.peek() {
            if end.is_none()
                && !matches!(
                    event,
                    Event::Text(_)
                        | Event::InlineHtml(_)
                        | Event::Code(_)
                        | Event::SoftBreak
                        | Event::HardBreak
                        | Event::TaskListMarker(_)
                        | Event::Start(Tag::Emphasis | Tag::Strong | Tag::Strikethrough | Tag::Link { .. } | Tag::Image { .. })
                        | Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link | TagEnd::Image)
                )
            {
                break;
            }
            let (event, _) = self.events.next().unwrap();
            if let Event::End(tag) = event
                && end == Some(tag)
            {
                break;
            }
            self.span(event, spans, styles, marker);
        }
    }

    fn span(&mut self, event: Event<'_>, spans: &mut Vec<Span>, styles: &mut Vec<Style>, marker: &mut Option<Marker>) {
        let mut style = styles.last().cloned().unwrap_or_default();
        let text = match event {
            Event::Text(text) if style.image => {
                if let Some((_, alt)) = self.images.last_mut() {
                    alt.push_str(&text);
                }
                return;
            }
            // `<br>` breaks the line: the only way to put one in a table cell.
            Event::InlineHtml(html) if is_line_break(&html) => "\n".into(),
            Event::Text(text) | Event::InlineHtml(text) => text.into_string(),
            Event::Code(code) => {
                style.code = true;
                code.into_string()
            }
            Event::SoftBreak => " ".into(),
            Event::HardBreak => "\n".into(),
            Event::TaskListMarker(checked) => {
                *marker = Some(Marker::Task(checked));
                return;
            }
            Event::Start(tag @ (Tag::Strong | Tag::Emphasis | Tag::Strikethrough | Tag::Link { .. } | Tag::Image { .. })) => {
                match tag {
                    Tag::Strong => style.bold = true,
                    Tag::Strikethrough => style.strike = true,
                    Tag::Emphasis => style.italic = true,
                    Tag::Image { dest_url, .. } => {
                        self.images.push((dest_url.into_string(), String::new()));
                        style.image = true;
                    }
                    Tag::Link { dest_url, .. } => style.link = Some(dest_url.into_string()),
                    _ => unreachable!(),
                }
                styles.push(style);
                return;
            }
            Event::End(TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough | TagEnd::Link | TagEnd::Image) => {
                styles.pop();
                return;
            }
            _ => return,
        };
        if let Some(last) = spans.last_mut()
            && last.style == style
        {
            last.text.push_str(&text);
        } else {
            spans.push(Span { text, style });
        }
    }
}

/// `<br>`, `<br/>` or `<br />`, any case.
fn is_line_break(html: &str) -> bool {
    let tag = html.trim().to_ascii_lowercase();
    let Some(inner) = tag.strip_prefix("<br").and_then(|t| t.strip_suffix('>')) else {
        return false;
    };
    matches!(inner.trim(), "" | "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell_texts(block: &Block) -> (bool, Vec<String>) {
        let Content::Table { header, cells, .. } = &block.content else {
            panic!("expected a table row, got {block:?}")
        };
        (*header, cells.iter().map(|c| c.iter().map(|s| s.text.as_str()).collect()).collect())
    }

    #[test]
    fn jira_tables_need_no_delimiter_line() {
        let doc = parse("Intro\n||Name||Value||\n|a|**b**|\n|c|d\\\\e|\n||Key|x|\n\nAfter\n");
        assert_eq!(doc.iter().map(|b| b.line).collect::<Vec<_>>(), [0, 1, 2, 3, 4, 6]);
        assert_eq!(cell_texts(&doc[1]), (true, vec!["Name".into(), "Value".into()]));
        assert_eq!(cell_texts(&doc[2]), (false, vec!["a".into(), "b".into()]));
        assert_eq!(cell_texts(&doc[3]), (false, vec!["c".into(), "d\ne".into()]));
        // A header column: its cell is bold, the row is not a header row.
        assert_eq!(cell_texts(&doc[4]), (false, vec!["Key".into(), "x".into()]));
        let Content::Table { cells, .. } = &doc[4].content else {
            unreachable!()
        };
        assert!(cells[0][0].style.bold && !cells[1][0].style.bold);
        assert!(matches!(&doc[5].content, Content::Text { .. }));
        // Markdown tables and pipes in code blocks are left to the Markdown parser.
        let doc = parse("| a | b |\n|---|---|\n| 1 | 2 |\n\n```\n|not|a table|\n```\n");
        assert_eq!(cell_texts(&doc[0]), (true, vec!["a".into(), "b".into()]));
        assert!(matches!(&doc[2].content, Content::Code { .. }));
        assert_eq!(row_cells(r"|a\|b|c|"), [(false, r"a\|b"), (false, "c")]);
    }

    #[test]
    fn br_breaks_lines_in_table_cells() {
        let doc = parse("| a | b |\n|---|---|\n| one<br>two | x<BR/>y<br />z |\n");
        let Content::Table { cells, .. } = &doc[1].content else {
            panic!("expected a table row")
        };
        let text: Vec<String> = cells.iter().map(|c| c.iter().map(|s| s.text.as_str()).collect()).collect();
        assert_eq!(text, ["one\ntwo", "x\ny\nz"]);
        assert!(!is_line_break("<brx>"));
        assert!(!is_line_break("<b>"));
    }

    #[test]
    fn preserves_inline_styles_and_source_lines() {
        let doc = parse("# Heading\n\nA **bold *nested*** `code` [link](https://example.com) ![alt](image.png).\n");
        assert!(matches!(&doc[0].content, Content::Text { heading: 1, .. }));
        assert_eq!(doc[1].line, 2);
        let Content::Text { spans, .. } = &doc[1].content else {
            panic!("expected paragraph")
        };
        assert!(
            spans
                .iter()
                .any(|span| span.text == "nested" && span.style.bold && span.style.italic)
        );
        assert!(spans.iter().any(|span| span.text == "code" && span.style.code));
        let struck = parse("keep ~~gone~~ and ~one~\n");
        let Content::Text { spans: struck, .. } = &struck[0].content else {
            panic!("expected paragraph")
        };
        assert!(struck.iter().any(|span| span.text == "gone" && span.style.strike));
        assert!(struck.iter().any(|span| span.text == "one" && span.style.strike));
        assert!(struck.iter().any(|span| span.text == "keep " && !span.style.strike));
        assert!(spans.iter().any(|span| span.style.link.as_deref() == Some("https://example.com")));
        assert!(!spans.iter().any(|span| span.text == "alt"));
        assert!(matches!(&doc[2].content, Content::Image { url, alt } if url == "image.png" && alt == "alt"));
    }

    #[test]
    fn an_image_alone_is_just_an_image_block() {
        let doc = parse("Intro\n\n![shot](images/a.png)\n\n- ![b](b.png)\n");
        assert_eq!(doc.len(), 3);
        assert_eq!(doc[1].line, 2);
        assert!(matches!(&doc[1].content, Content::Image { url, .. } if url == "images/a.png"));
        assert_eq!(doc[2].marker, Some(Marker::Bullet));
        assert!(matches!(&doc[2].content, Content::Image { url, .. } if url == "b.png"));
    }

    #[test]
    fn flattens_nested_lists_quotes_code_tables_and_rules() {
        let doc =
            parse("> 3. **first**\n>    - [x] task\n> 4. second\n\n```rust\nlet x = 2;\n```\n\n| A | B |\n| :- | -: |\n| a | b |\n\n---\n");
        assert_eq!(doc[0].marker, Some(Marker::Number(3)));
        assert_eq!(doc[0].quotes, 1);
        assert_eq!(doc[1].marker, Some(Marker::Task(true)));
        assert_eq!(doc[1].indent, 2);
        assert_eq!(doc[2].marker, Some(Marker::Number(4)));
        assert!(matches!(&doc[3].content, Content::Code { language, text } if language == "rust" && text == "let x = 2;\n"));
        assert!(
            matches!(&doc[4].content, Content::Table { header: true, align, cells } if align.as_ref() == [Alignment::Left, Alignment::Right] && cells.len() == 2)
        );
        assert!(matches!(&doc[5].content, Content::Table { header: false, .. }));
        assert_eq!(doc[6].content, Content::Rule);
    }
}
