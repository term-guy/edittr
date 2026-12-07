//! Markdown notes for Jira: wiki markup (Jira's comment syntax) and rich HTML with the
//! note's images embedded, for "Copy for Jira".

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use std::path::{Path, PathBuf};

fn options() -> Options {
    Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS | Options::ENABLE_STRIKETHROUGH
}

/// The file an image or link target refers to, relative to the Markdown file at `doc`;
/// `None` for web addresses.
pub(crate) fn local_path(doc: &Path, target: &str) -> Option<PathBuf> {
    match url::Url::parse(target) {
        Ok(url) if url.scheme() == "file" => url.to_file_path().ok(),
        // A Windows path (C:\...) parses as a URL with a one-letter scheme.
        Ok(url) if url.scheme().len() > 1 => None,
        _ => {
            let path = Path::new(target);
            if path.is_absolute() {
                return Some(path.to_owned());
            }
            let base = url::Url::from_file_path(doc).ok()?;
            base.join(target).ok()?.to_file_path().ok()
        }
    }
}

/// The local images a note shows, in order, without repeats.
pub(crate) fn local_images(markdown: &str, doc: &Path) -> Vec<PathBuf> {
    let mut images = Vec::new();
    for event in Parser::new_ext(markdown, options()) {
        if let Event::Start(Tag::Image { dest_url, .. }) = event
            && let Some(path) = local_path(doc, &dest_url)
            && !images.contains(&path)
        {
            images.push(path);
        }
    }
    images
}

/// The name an image has as a Jira attachment (its file name), or its web address.
fn attachment(target: &str) -> String {
    if url::Url::parse(target).is_ok_and(|url| url.scheme().len() > 1 && url.scheme() != "file") {
        return target.to_owned();
    }
    let name = target.rsplit(['/', '\\']).next().unwrap_or(target);
    percent_decode(name)
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(byte) = text.get(i + 1..i + 3).and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Markdown to Jira wiki markup. Jira's own syntax written in the note (`[~user]` mentions,
/// `{color:red}`, `{panel}`, `(/)` emoticons, issue keys) passes through unchanged.
pub(crate) fn wiki(markdown: &str) -> String {
    let mut w = Wiki::default();
    for event in Parser::new_ext(markdown, options()) {
        w.event(event);
    }
    let mut out = w.out.trim_end().to_owned();
    out.push('\n');
    out
}

#[derive(Default)]
struct Wiki {
    out: String,
    /// `*` or `#` per open list.
    lists: Vec<char>,
    /// Where the text of open links and images starts in `out`, with their targets.
    links: Vec<(usize, String)>,
    code_block: bool,
    /// How the open code block ends: `{code}` or `{noformat}`.
    fence: &'static str,
    table: bool,
    table_head: bool,
}

impl Wiki {
    fn newline(&mut self) {
        if !self.out.is_empty() && !self.out.ends_with('\n') {
            self.out.push('\n');
        }
    }

    /// End a block: a blank line after it, or just a line break inside a list.
    fn end_block(&mut self) {
        self.newline();
        if self.lists.is_empty() && !self.out.ends_with("\n\n") {
            self.out.push('\n');
        }
    }

    fn text(&mut self, text: &str) {
        if self.code_block {
            self.out.push_str(text);
            return;
        }
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            let escape = match c {
                '*' | '_' => true,
                '|' => self.table,
                // !name! is an image: escape a ! that could open one.
                '!' => chars.peek().is_some_and(|next| !next.is_whitespace()),
                _ => false,
            };
            if escape {
                self.out.push('\\');
            }
            self.out.push(c);
        }
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => {}
                Tag::Heading { level, .. } => {
                    self.newline();
                    self.out.push_str(&format!("h{}. ", level as u8));
                }
                Tag::BlockQuote(_) => {
                    self.newline();
                    self.out.push_str("{quote}\n");
                }
                Tag::CodeBlock(kind) => {
                    self.newline();
                    let language = match kind {
                        CodeBlockKind::Fenced(info) => info.split_whitespace().next().unwrap_or_default().to_owned(),
                        CodeBlockKind::Indented => String::new(),
                    };
                    if language.is_empty() {
                        self.fence = "{noformat}";
                        self.out.push_str("{noformat}\n");
                    } else {
                        self.fence = "{code}";
                        self.out.push_str(&format!("{{code:{language}}}\n"));
                    }
                    self.code_block = true;
                }
                Tag::List(number) => {
                    self.newline();
                    self.lists.push(if number.is_some() { '#' } else { '*' });
                }
                Tag::Item => {
                    self.newline();
                    let marks: String = self.lists.iter().collect();
                    self.out.push_str(&marks);
                    self.out.push(' ');
                }
                Tag::Table(_) => {
                    self.newline();
                    self.table = true;
                }
                Tag::TableHead => {
                    self.table_head = true;
                    self.out.push_str("||");
                }
                Tag::TableRow => self.out.push('|'),
                Tag::TableCell => {}
                Tag::Emphasis => self.out.push('_'),
                Tag::Strong => self.out.push('*'),
                Tag::Strikethrough => self.out.push('-'),
                Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => {
                    self.links.push((self.out.len(), dest_url.into_string()));
                }
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Paragraph | TagEnd::Heading(_) => self.end_block(),
                TagEnd::BlockQuote(_) => {
                    self.newline();
                    self.out.push_str("{quote}");
                    self.end_block();
                }
                TagEnd::CodeBlock => {
                    self.code_block = false;
                    self.newline();
                    self.out.push_str(self.fence);
                    self.end_block();
                }
                TagEnd::List(_) => {
                    self.lists.pop();
                    self.end_block();
                }
                TagEnd::Item => self.newline(),
                TagEnd::Table => {
                    self.table = false;
                    self.end_block();
                }
                TagEnd::TableHead => {
                    self.table_head = false;
                    self.out.push('\n');
                }
                TagEnd::TableRow => self.out.push('\n'),
                TagEnd::TableCell => self.out.push_str(if self.table_head { "||" } else { "|" }),
                TagEnd::Emphasis => self.out.push('_'),
                TagEnd::Strong => self.out.push('*'),
                TagEnd::Strikethrough => self.out.push('-'),
                TagEnd::Link => {
                    if let Some((start, url)) = self.links.pop() {
                        let text = self.out.split_off(start);
                        if text.is_empty() || text == url {
                            self.out.push_str(&format!("[{url}]"));
                        } else {
                            self.out.push_str(&format!("[{text}|{url}]"));
                        }
                    }
                }
                TagEnd::Image => {
                    if let Some((start, url)) = self.links.pop() {
                        // The alt text has no place in Jira's image syntax.
                        self.out.truncate(start);
                        self.out.push_str(&format!("!{}!", attachment(&url)));
                    }
                }
                _ => {}
            },
            Event::Text(text) => self.text(&text),
            Event::Code(code) => {
                self.out.push_str("{{");
                self.out.push_str(&code);
                self.out.push_str("}}");
            }
            Event::Html(html) | Event::InlineHtml(html) => self.out.push_str(&html),
            Event::SoftBreak => self.out.push(if self.code_block { '\n' } else { ' ' }),
            Event::HardBreak => self.out.push('\n'),
            Event::Rule => {
                self.newline();
                self.out.push_str("----");
                self.end_block();
            }
            Event::TaskListMarker(done) => self.out.push_str(if done { "☑ " } else { "☐ " }),
            _ => {}
        }
    }
}

fn mime(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() {
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("bmp") => "image/bmp",
        Some("svg") => "image/svg+xml",
        _ => "image/png",
    }
}

pub(crate) fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8) | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The text shown in place of image `n` (1-based) of `total` in the copied note.
pub(crate) fn placeholder(n: usize, total: usize, path: &Path) -> String {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    format!("[Image {n} of {total}: {name} – paste it here]")
}

/// The note as HTML for rich-text editors (Jira, Confluence, mail). Jira keeps only one
/// pasted image, so the first local image is embedded (as a data URL) and the others become
/// placeholders, to replace by pasting each image (see `local_images` for the order).
pub(crate) fn html(markdown: &str, doc: &Path) -> String {
    let images = local_images(markdown, doc);
    let mut skip_alt = false;
    let mut embedded_one = false;
    let events = Parser::new_ext(markdown, options()).filter_map(|event| match event {
        Event::Start(Tag::Image {
            link_type,
            dest_url,
            title,
            id,
        }) => {
            let local = local_path(doc, &dest_url);
            let index = local.as_ref().and_then(|path| images.iter().position(|p| p == path));
            match (local, index) {
                (Some(path), Some(i)) if embedded_one || i > 0 => {
                    // The alt text and the end of the image are dropped with it.
                    skip_alt = true;
                    let text = placeholder(i + 1, images.len(), &path);
                    let text = text.replace('&', "&amp;").replace('<', "&lt;");
                    Some(Event::InlineHtml(format!("<strong>{text}</strong>").into()))
                }
                (Some(path), _) => {
                    embedded_one = true;
                    let embedded = std::fs::read(&path)
                        .ok()
                        .map(|bytes| format!("data:{};base64,{}", mime(&path), base64(&bytes)));
                    Some(Event::Start(Tag::Image {
                        link_type,
                        dest_url: embedded.map_or(dest_url, Into::into),
                        title,
                        id,
                    }))
                }
                (None, _) => Some(Event::Start(Tag::Image {
                    link_type,
                    dest_url,
                    title,
                    id,
                })),
            }
        }
        Event::End(TagEnd::Image) if skip_alt => {
            skip_alt = false;
            None
        }
        _ if skip_alt => None,
        // Checkboxes render as disabled inputs, which editors drop: use symbols.
        Event::TaskListMarker(done) => Some(Event::Text(if done { "☑ " } else { "☐ " }.into())),
        event => Some(event),
    });
    let mut html = String::from("<meta charset=\"utf-8\">");
    pulldown_cmark::html::push_html(&mut html, events);
    html
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_markdown_to_jira_wiki_markup() {
        let md = "# Title\n\nSome **bold**, *italic*, ~~gone~~ and `code` with a [link](https://x.io) and snake_case.\n\n\
                  - one\n- two\n  1. nested\n\n> quoted\n\n```rust\nlet a = 1;\n```\n\n```\nplain\n```\n\n\
                  | A | B |\n| - | - |\n| a | b |\n\n---\n\n![shot](images/my%20shot.png)\n\n- [x] done\n- [ ] todo\n\n\
                  Hi [~jdoe], see PROJ-12 {color:red}now{color}\n";
        let wiki = wiki(md);
        let expected = "h1. Title\n\n\
             Some *bold*, _italic_, -gone- and {{code}} with a [link|https://x.io] and snake\\_case.\n\n\
             * one\n* two\n*# nested\n\n\
             {quote}\nquoted\n\n{quote}\n\n\
             {code:rust}\nlet a = 1;\n{code}\n\n\
             {noformat}\nplain\n{noformat}\n\n\
             ||A||B||\n|a|b|\n\n\
             ----\n\n\
             !my shot.png!\n\n\
             * ☑ done\n* ☐ todo\n\n\
             Hi [~jdoe], see PROJ-12 {color:red}now{color}\n";
        assert_eq!(wiki, expected);
    }

    #[test]
    fn html_embeds_local_images() {
        let dir = std::env::temp_dir().join(format!("edittr-jira-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("images")).unwrap();
        std::fs::write(dir.join("images/a.png"), b"abc").unwrap();
        let doc = dir.join("note.md");
        let md = "Text\n\n![a](images/a.png) ![web](https://example.com/b.png)\n";
        let html = html(md, &doc);
        assert!(html.contains("src=\"data:image/png;base64,YWJj\""), "{html}");
        // Only the first local image is embedded: the others are placeholders, pasted one by one.
        std::fs::write(dir.join("images/b.png"), b"def").unwrap();
        let two = super::html("![a](images/a.png)\n\n![second](images/b.png) and ![a again](images/a.png)\n", &doc);
        assert_eq!(two.matches("data:image/png").count(), 1, "{two}");
        assert!(two.contains("[Image 1 of 2: a.png – paste it here]"), "{two}");
        assert!(two.contains("<strong>[Image 2 of 2: b.png – paste it here]</strong>"), "{two}");
        assert!(!two.contains("second") && !two.contains("ZGVm"), "{two}");
        assert!(html.contains("src=\"https://example.com/b.png\""));
        assert_eq!(local_images(md, &doc), vec![dir.join("images/a.png")]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn base64_pads() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }
}
