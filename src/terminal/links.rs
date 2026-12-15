//! Web addresses and file positions (`src/main.c:12:5`) in a line of terminal output.

use regex::Regex;
use std::ops::Range;
use std::sync::LazyLock;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Link {
    Url(String),
    /// `line` and `col` count from 0.
    File {
        path: String,
        line: usize,
        col: usize,
    },
}

static URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"https?://[^\s"'<>`]+"#).unwrap());
/// A path, then `:line:col` or `:line-line` (most tools) or `(line,col)` (TypeScript, MSVC).
static FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"((?:[A-Za-z]:[\\/])?[^\s"'`()<>\[\]{}|,;:]+)(?::(\d+)(?:-\d+|:(\d+)(?:-\d+)?)?|\((\d+)(?:,\s*(\d+))?\))?"#).unwrap()
});
/// The end of a path with a line as GitHub and GitLab write it: `#L355`, `#L355-L360`, `#L3C5-L4C1`.
static FRAGMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"#L(\d+)(?:C(\d+))?(?:-L?\d+(?:C\d+)?)?\.*$").unwrap());

/// The link at byte `at` of `line`, and the bytes it covers.
pub(crate) fn at(line: &str, at: usize) -> Option<(Range<usize>, Link)> {
    if let Some(m) = URL.find_iter(line).find(|m| m.range().contains(&at)) {
        // Punctuation after an address belongs to the sentence around it.
        let mut url = m.as_str().trim_end_matches(['.', ',', ';', ':', '!', '?']);
        if url.ends_with(')') && !url.contains('(') {
            url = &url[..url.len() - 1];
        }
        return Some((m.start()..m.start() + url.len(), Link::Url(url.to_owned())));
    }
    let m = FILE
        .captures_iter(line)
        .find(|m| m.get(0).is_some_and(|m| m.range().contains(&at)))?;
    let path = m.get(1)?.as_str();
    if let Some(fragment) = FRAGMENT.captures(path)
        && let Some(start) = fragment.get(0).map(|m| m.start()).filter(|start| *start > 0)
    {
        let number = |i: usize| fragment.get(i).and_then(|n| n.as_str().parse::<usize>().ok()).unwrap_or(1).max(1) - 1;
        let from = m.get(1)?.start();
        return Some((
            from..from + path.trim_end_matches('.').len(),
            Link::File {
                path: path[..start].to_owned(),
                line: number(1),
                col: number(2),
            },
        ));
    }
    let number = |a: usize, b: usize| m.get(a).or_else(|| m.get(b)).and_then(|n| n.as_str().parse::<usize>().ok());
    let line_no = number(2, 4);
    let trimmed = if line_no.is_none() { path.trim_end_matches('.') } else { path };
    // Plain words aren't files; `Makefile:12` is.
    let like_path = trimmed.contains(['/', '\\']) || trimmed.trim_start_matches('.').contains('.') || line_no.is_some();
    if !like_path || !trimmed.contains(|c: char| c.is_alphabetic()) {
        return None;
    }
    let end = if line_no.is_some() {
        m.get(0)?.end()
    } else {
        m.get(1)?.start() + trimmed.len()
    };
    Some((
        m.get(1)?.start()..end,
        Link::File {
            path: trimmed.to_owned(),
            line: line_no.unwrap_or(1).max(1) - 1,
            col: number(3, 5).unwrap_or(1).max(1) - 1,
        },
    ))
}

/// Where a link a program marked leads: the web, a file, or a position in VS Code's form.
pub(crate) fn from_uri(uri: &str) -> Option<Link> {
    if ["http://", "https://", "mailto:"].iter().any(|scheme| uri.starts_with(scheme)) {
        return Some(Link::Url(uri.to_owned()));
    }
    let (rest, position) = match uri.strip_prefix("file://") {
        Some(rest) => (rest, false),
        None => (uri.strip_prefix("vscode://file")?, true),
    };
    // A file address may name this computer: file://host/path.
    let rest = &rest[rest.find('/')?..];
    let (path, line, col) = match FRAGMENT.captures(rest) {
        Some(m) => (&rest[..m.get(0)?.start()], m.get(1), m.get(2)),
        None => match POSITION.captures(rest).filter(|_| position) {
            Some(m) => (&rest[..m.get(0)?.start()], m.get(1), m.get(2)),
            None => (rest.split(['#', '?']).next()?, None, None),
        },
    };
    let number = |m: Option<regex::Match>| m.and_then(|m| m.as_str().parse::<usize>().ok()).unwrap_or(1).max(1) - 1;
    // Without the computer's name, which would make it a network path on Windows.
    let path = url::Url::parse(&format!("file://{path}")).ok()?.to_file_path().ok()?;
    Some(Link::File {
        path: path.to_string_lossy().into_owned(),
        line: number(line),
        col: number(col),
    })
}

static POSITION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r":(\d+)(?::(\d+))?$").unwrap());

#[cfg(test)]
mod tests {
    use super::*;

    fn link(line: &str, on: &str) -> Option<(String, Link)> {
        at(line, line.find(on).unwrap()).map(|(range, link)| (line[range].to_owned(), link))
    }

    fn file(path: &str, line: usize, col: usize) -> Link {
        Link::File {
            path: path.into(),
            line,
            col,
        }
    }

    #[test]
    fn finds_file_positions_of_common_tools() {
        let (text, found) = link("  --> src/app.rs:12:5", "app").unwrap();
        assert_eq!((text.as_str(), found), ("src/app.rs:12:5", file("src/app.rs", 11, 4)));
        assert_eq!(link("main.c:7: error: x", "main").unwrap().1, file("main.c", 6, 0));
        assert_eq!(link("src/a.ts(3,14): error TS1", "a.ts").unwrap().1, file("src/a.ts", 2, 13));
        assert_eq!(link(r"C:\p\a.c:4:2: warning", "a.c").unwrap().1, file(r"C:\p\a.c", 3, 1));
        assert_eq!(link("see docs/readme.md.", "docs").unwrap().0, "docs/readme.md");
        assert_eq!(link("Makefile:12: all", "Make").unwrap().1, file("Makefile", 11, 0));
        assert_eq!(link("Source/test.c:56", "test").unwrap().1, file("Source/test.c", 55, 0));
        let (text, found) = link("at main.c:12-20 and", "main").unwrap();
        assert_eq!((text.as_str(), found), ("main.c:12-20", file("main.c", 11, 0)));
        assert_eq!(link("just some words", "some"), None);
        assert_eq!(link("took 1.25 s", "1.25"), None);
    }

    #[test]
    fn finds_lines_written_as_in_repository_links() {
        let (text, found) = link("see asdf.c#L355.", "asdf").unwrap();
        assert_eq!((text.as_str(), found), ("asdf.c#L355", file("asdf.c", 354, 0)));
        // The number is part of it, and brackets around it aren't.
        assert_eq!(
            link("[x](src/a.c#L3-L9)", "L9").unwrap(),
            ("src/a.c#L3-L9".into(), file("src/a.c", 2, 0))
        );
        assert_eq!(link("a.c#L3C5-L4C1: x", "a.c").unwrap().1, file("a.c", 2, 4));
        assert_eq!(link("Makefile#L12", "Make").unwrap().1, file("Makefile", 11, 0));
        assert_eq!(link("C#/Lib.cs", "Lib").unwrap().1, file("C#/Lib.cs", 0, 0));
    }

    #[cfg(unix)]
    #[test]
    fn follows_addresses_programs_mark() {
        assert_eq!(from_uri("file://mac.local/p/a%20b.c#L3"), Some(file("/p/a b.c", 2, 0)));
        assert_eq!(from_uri("vscode://file/p/a.c:12:5"), Some(file("/p/a.c", 11, 4)));
        assert_eq!(from_uri("https://a.b/c"), Some(Link::Url("https://a.b/c".into())));
        assert_eq!(from_uri("ssh://host"), None);
    }

    #[test]
    fn finds_web_addresses_without_the_sentence_around_them() {
        let (text, found) = link("(see http://localhost:5173/a?b=1).", "local").unwrap();
        assert_eq!(text, "http://localhost:5173/a?b=1");
        assert_eq!(found, Link::Url(text));
    }
}
