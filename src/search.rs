//! Project-wide text search, run on a background thread.

use eframe::egui;
use regex::{Regex, RegexBuilder};
use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, channel};

const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_HITS: usize = 20_000;
const MAX_HITS_PER_FILE: usize = 1_000;
const SNIPPET_BEFORE: usize = 40; // chars of context shown before a match
const SNIPPET_LEN: usize = 200;

#[derive(Clone, Default, PartialEq)]
pub struct Options {
    pub query: String,
    pub match_case: bool,
    pub whole_word: bool,
    pub regex: bool,
    /// Skip matches that start inside a comment (languages `comments` knows).
    pub skip_comments: bool,
    /// Comma-separated globs, e.g. "*.c, *.h" or "src/**". Empty: every file.
    pub include: String,
    /// Comma-separated globs of files or folders to skip, e.g. "*.min.js, vendor".
    pub exclude: String,
}

/// Which files a search covers, from [`Options::include`] / [`Options::exclude`].
///
/// A glob without `/` matches the file name or any folder name in the path
/// (`*.c`, `node_modules`); one with `/` matches from the project root
/// (`src/*.rs`, `src/**/test`), and a folder pattern covers everything inside it.
/// `*` and `?` stay within one path segment, `**` crosses them. Case-insensitive.
pub struct PathFilter {
    include: Option<Regex>,
    exclude: Option<Regex>,
}

impl PathFilter {
    pub fn new(opts: &Options) -> Result<Self, String> {
        Ok(Self {
            include: globs_regex(&opts.include)?,
            exclude: globs_regex(&opts.exclude)?,
        })
    }

    /// `rel`: path relative to the project root, with `/` separators.
    pub fn allows(&self, rel: &str) -> bool {
        self.include.as_ref().is_none_or(|re| re.is_match(rel)) && !self.exclude.as_ref().is_some_and(|re| re.is_match(rel))
    }
}

fn globs_regex(list: &str) -> Result<Option<Regex>, String> {
    let parts: Vec<String> = list
        .split(',')
        .map(|g| g.trim().replace('\\', "/"))
        .filter(|g| !g.is_empty())
        .map(|g| {
            let g = g.trim_start_matches("./");
            let anchored = g.trim_end_matches('/').contains('/');
            let g = g.trim_start_matches('/').trim_end_matches('/');
            let body = glob_to_regex(g);
            if anchored {
                format!("^{body}(?:/|$)")
            } else {
                format!("(?:^|/){body}(?:/|$)")
            }
        })
        .collect();
    if parts.is_empty() {
        return Ok(None);
    }
    RegexBuilder::new(&parts.join("|"))
        .case_insensitive(true)
        .build()
        .map(Some)
        .map_err(|e| format!("bad file pattern: {e}"))
}

fn glob_to_regex(glob: &str) -> String {
    let mut out = String::new();
    let mut chars = glob.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '*' if chars.peek() == Some(&'*') => {
                chars.next();
                if chars.peek() == Some(&'/') {
                    chars.next();
                    out.push_str("(?:.*/)?"); // "**/" also matches zero folders
                } else {
                    out.push_str(".*");
                }
            }
            '*' => out.push_str("[^/]*"),
            '?' => out.push_str("[^/]"),
            c => out.push_str(&regex::escape(c.encode_utf8(&mut [0; 4]))),
        }
    }
    out
}

pub struct Hit {
    /// 0-based line number.
    pub line: usize,
    /// Match position within the full line, in chars (for placing the cursor).
    pub cols: Range<usize>,
    /// Trimmed excerpt of the line, and the match's byte range inside it.
    pub snippet: String,
    pub highlight: Range<usize>,
}

pub struct FileHits {
    pub rel: String,
    pub hits: Vec<Hit>,
    pub truncated: bool,
}

pub enum Msg {
    File(FileHits),
    Done {
        files: usize,
        truncated: bool,
        skipped: usize,
        walk_limited: bool,
    },
    Error(String),
}

/// The comments of `text` (a file of language `lang`) when the search skips them, else none.
pub fn skipped(opts: &Options, lang: &str, text: &str) -> Vec<Range<usize>> {
    if opts.skip_comments {
        crate::comments::ranges(text, lang)
    } else {
        Vec::new()
    }
}

/// A file's language for [`skipped`]: its extension, or its name when it has none.
pub fn lang_of(rel: &str) -> String {
    let path = Path::new(rel);
    path.extension()
        .or_else(|| path.file_name())
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub fn build_regex(opts: &Options) -> Result<Regex, String> {
    let mut pat = if opts.regex {
        opts.query.clone()
    } else {
        regex::escape(&opts.query)
    };
    if opts.whole_word {
        pat = format!(r"\b(?:{pat})\b");
    }
    RegexBuilder::new(&pat)
        .case_insensitive(!opts.match_case)
        .multi_line(true)
        .crlf(true)
        .build()
        .map_err(|e| e.to_string().lines().last().unwrap_or("invalid regex").to_string())
}

/// Search open editor buffers first (`open`: relative path and in-memory text, so
/// unsaved edits count), then `files` (paths relative to `base`, listed on the
/// background thread) on several threads. Results stream back in a stable order:
/// open files, then project order.
pub fn spawn(
    base: PathBuf,
    files: impl FnOnce() -> (Vec<String>, bool) + Send + 'static,
    open: Vec<(String, String)>,
    opts: Options,
    cancel: Arc<AtomicBool>,
    ctx: egui::Context,
) -> Receiver<Msg> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let re = match build_regex(&opts) {
            Ok(r) => r,
            Err(e) => {
                let _ = tx.send(Msg::Error(e));
                ctx.request_repaint();
                return;
            }
        };
        let filter = match PathFilter::new(&opts) {
            Ok(f) => f,
            Err(e) => {
                let _ = tx.send(Msg::Error(e));
                ctx.request_repaint();
                return;
            }
        };
        let literal = !opts.regex;
        let mut total = 0;
        let mut searched = 0;
        let send = |rel: String, mut hits: Vec<Hit>, total: &mut usize| -> bool {
            let truncated = hits.len() > MAX_HITS_PER_FILE || hits.len() > MAX_HITS - *total;
            hits.truncate(MAX_HITS_PER_FILE);
            hits.truncate(MAX_HITS - *total);
            *total += hits.len();
            let ok = tx.send(Msg::File(FileHits { rel, hits, truncated })).is_ok();
            ctx.request_repaint();
            ok
        };

        let mut truncated = false;
        let mut skipped_files = 0;
        // 1. Open files, from memory: instant results for what the user is working on.
        let mut seen = HashSet::new();
        for (rel, text) in open {
            if !filter.allows(&rel) || !seen.insert(rel.clone()) {
                continue;
            }
            searched += 1;
            if total < MAX_HITS && (!literal || re.is_match(&text)) {
                let skip = skipped(&opts, &lang_of(&rel), &text);
                let hits = search_text(&re, &text, MAX_HITS_PER_FILE + 1, &skip);
                if !hits.is_empty() && !send(rel, hits, &mut total) {
                    return;
                }
            }
            if total >= MAX_HITS {
                truncated = true;
                break;
            }
        }

        // 2. The rest of the project, in parallel.
        let (listed, walk_limited) = files();
        let files: Vec<String> = listed.into_iter().filter(|f| !seen.contains(f) && filter.allows(f)).collect();
        let next = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(1, 12);
        let (wtx, wrx) = channel::<(usize, Option<Vec<Hit>>)>();
        let already_truncated = truncated;
        std::thread::scope(|s| {
            for _ in 0..threads {
                let wtx = wtx.clone();
                let (files, next, stop, cancel, re, base, opts) = (&files, &next, &stop, &cancel, &re, &base, &opts);
                s.spawn(move || {
                    loop {
                        if already_truncated || stop.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed) {
                            return;
                        }
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(rel) = files.get(i) else { return };
                        let result = search_file(&base.join(rel), re, literal, opts, rel);
                        if wtx.send((i, result)).is_err() {
                            return;
                        }
                    }
                });
            }
            drop(wtx);
            // Re-order: forward results in file-list order as soon as the prefix is complete.
            let mut pending: BTreeMap<usize, Option<Vec<Hit>>> = BTreeMap::new();
            let mut emit = 0;
            for (i, r) in wrx {
                pending.insert(i, r);
                while let Some(r) = pending.remove(&emit) {
                    let rel = &files[emit];
                    emit += 1;
                    let Some(hits) = r else {
                        skipped_files += 1;
                        continue;
                    };
                    searched += 1;
                    if hits.is_empty() || truncated {
                        continue;
                    }
                    if !send(rel.clone(), hits, &mut total) || cancel.load(Ordering::Relaxed) {
                        stop.store(true, Ordering::Relaxed);
                        return;
                    }
                    if total >= MAX_HITS {
                        truncated = true;
                        stop.store(true, Ordering::Relaxed);
                    }
                }
            }
        });
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let _ = tx.send(Msg::Done {
            files: searched,
            truncated,
            skipped: skipped_files,
            walk_limited,
        });
        ctx.request_repaint();
    });
    rx
}

/// `None`: skipped (unreadable, too big or binary). Opens the file once: on Windows
/// every open is expensive (antivirus filters), so no separate metadata call.
fn search_file(path: &Path, re: &Regex, literal: bool, opts: &Options, rel: &str) -> Option<Vec<Hit>> {
    let bytes = read_searchable(path)?;
    let text = String::from_utf8_lossy(&bytes);
    // Literal searches can reject nonmatching files in one pass. Regexes may
    // use line-local anchors such as \A, which would change on the whole buffer.
    if literal && !re.is_match(&text) {
        return Some(Vec::new());
    }
    let skip = skipped(opts, &lang_of(rel), &text);
    Some(search_text(re, &text, MAX_HITS_PER_FILE + 1, &skip))
}

pub fn read_searchable(path: &Path) -> Option<Vec<u8>> {
    let f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    if len > MAX_FILE_BYTES {
        return None;
    }
    let mut bytes = Vec::with_capacity(len as usize + 1);
    f.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_FILE_BYTES || bytes[..bytes.len().min(8000)].contains(&0) {
        return None; // binary
    }
    Some(bytes)
}

pub fn line_body(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

/// `skip`: byte ranges of `text` (sorted) where a match may not start, e.g. comments.
fn search_text(re: &Regex, text: &str, limit: usize, skip: &[Range<usize>]) -> Vec<Hit> {
    let mut hits = Vec::new();
    let mut offset = 0;
    for (line_no, full) in text.split_inclusive('\n').enumerate() {
        let line = line_body(full);
        let start = offset;
        offset += full.len();
        for m in re.find_iter(line) {
            if m.start() == m.end() || crate::comments::contains(skip, start + m.start()) {
                continue;
            }
            hits.push(make_hit(line_no, line, m.range()));
            if hits.len() >= limit {
                return hits;
            }
        }
    }
    hits
}

fn make_hit(line_no: usize, line: &str, m: Range<usize>) -> Hit {
    let col_start = line[..m.start].chars().count();
    let col_end = col_start + line[m.clone()].chars().count();

    // Excerpt: skip leading indentation, keep a little context before the match.
    let indent = line.len() - line.trim_start().len();
    let mut from = indent.min(m.start);
    let before = line[from..m.start].chars().count();
    let mut prefix = "";
    if before > SNIPPET_BEFORE {
        from = m.start
            - line[..m.start]
                .chars()
                .rev()
                .take(SNIPPET_BEFORE)
                .map(char::len_utf8)
                .sum::<usize>();
        prefix = "…";
    }
    let rest = &line[from..];
    let to = from + rest.char_indices().nth(SNIPPET_LEN).map(|(i, _)| i).unwrap_or(rest.len());
    let to = to.max(m.end.min(line.len()));
    let snippet = format!("{prefix}{}", &line[from..to]);
    let shift = prefix.len() + m.start - from;
    Hit {
        line: line_no,
        cols: col_start..col_end,
        highlight: shift..shift + (m.end - m.start),
        snippet,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(q: &str) -> Options {
        Options {
            query: q.into(),
            ..Default::default()
        }
    }

    #[test]
    fn finds_case_insensitive_by_default() {
        let re = build_regex(&opts("foo")).unwrap();
        let hits = search_text(&re, "a\n  let FOO = foo;\r\n", 100, &[]);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].line, 1);
        assert_eq!(hits[0].cols, 6..9);
        assert_eq!(&hits[0].snippet[hits[0].highlight.clone()], "FOO");
        assert_eq!(hits[0].snippet, "let FOO = foo;");
    }

    #[test]
    fn whole_word_and_case() {
        let mut o = opts("foo");
        o.whole_word = true;
        o.match_case = true;
        let re = build_regex(&o).unwrap();
        assert_eq!(search_text(&re, "foo food Foo", 100, &[]).len(), 1);
    }

    #[test]
    fn literal_mode_escapes_regex_chars() {
        let re = build_regex(&opts("a.b(")).unwrap();
        assert_eq!(search_text(&re, "a.b( axb(", 100, &[]).len(), 1);
        let mut o = opts("(");
        o.regex = true;
        assert!(build_regex(&o).is_err());
    }

    #[test]
    fn anchors_work_per_line_and_in_the_whole_text_prefilter() {
        let mut o = opts("^world$");
        o.regex = true;
        let re = build_regex(&o).unwrap();
        let text = "hello\r\nworld\r\nx world";
        assert!(re.is_match(text));
        let hits = search_text(&re, text, 10, &[]);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 1);
    }

    fn filter(include: &str, exclude: &str) -> PathFilter {
        PathFilter::new(&Options {
            include: include.into(),
            exclude: exclude.into(),
            ..Default::default()
        })
        .unwrap()
    }

    #[test]
    fn include_and_exclude_globs() {
        let f = filter("*.c, *.H", "");
        assert!(f.allows("main.c") && f.allows("src/x/util.h"));
        assert!(!f.allows("main.cpp") && !f.allows("c/readme.md"));

        let f = filter("", "vendor, *.min.js");
        assert!(f.allows("src/app.js") && f.allows("vendored/a.c"));
        assert!(!f.allows("vendor/a.c") && !f.allows("web/vendor/a.c") && !f.allows("x/app.min.js"));

        let f = filter("src/**/*.rs", "src/gen/");
        assert!(f.allows("src/main.rs") && f.allows("src/a/b/c.rs"));
        assert!(!f.allows("tests/main.rs") && !f.allows("src/gen/x.rs") && !f.allows("lib/src/main.rs"));

        let f = filter("src", "");
        assert!(f.allows("src/a/b.txt") && f.allows("lib/src/x") && !f.allows("srcs/x"));
        let f = filter("a?.txt", "");
        assert!(f.allows("ab.txt") && !f.allows("a/.txt") && !f.allows("abc.txt"));
        assert!(filter("", "").allows("anything"));
    }

    #[test]
    fn long_lines_get_trimmed_with_unicode() {
        let line = format!("{}needle", "é".repeat(100));
        let re = build_regex(&opts("needle")).unwrap();
        let h = &search_text(&re, &line, 10, &[])[0];
        assert!(h.snippet.starts_with('…'));
        assert_eq!(&h.snippet[h.highlight.clone()], "needle");
        assert_eq!(h.cols, 100..106);
    }

    #[test]
    fn reports_per_file_and_global_limits_in_open_buffers() {
        let open = (0..21).map(|i| (format!("{i}.txt"), "word ".repeat(1001))).collect();
        let rx = spawn(
            PathBuf::new(),
            || (Vec::new(), true),
            open,
            opts("word"),
            Arc::new(AtomicBool::new(false)),
            egui::Context::default(),
        );
        let mut total = 0;
        let mut limited = 0;
        loop {
            match rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap() {
                Msg::File(f) => {
                    total += f.hits.len();
                    limited += usize::from(f.truncated);
                }
                Msg::Done {
                    truncated, walk_limited, ..
                } => {
                    assert!(truncated);
                    assert!(walk_limited);
                    break;
                }
                Msg::Error(e) => panic!("{e}"),
            }
        }
        assert_eq!(total, MAX_HITS);
        assert_eq!(limited, 20);
    }

    #[test]
    fn exact_per_file_limit_is_not_marked_incomplete() {
        let rx = spawn(
            PathBuf::new(),
            || (Vec::new(), false),
            vec![("a.txt".into(), "word ".repeat(MAX_HITS_PER_FILE))],
            opts("word"),
            Arc::new(AtomicBool::new(false)),
            egui::Context::default(),
        );
        match rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap() {
            Msg::File(f) => assert!(!f.truncated),
            _ => panic!("expected file"),
        }
    }

    #[test]
    fn background_search_over_folder() {
        let dir = std::env::temp_dir().join(format!("edittr-search-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.txt"), "hello\r\nworld hello\r\n").unwrap();
        std::fs::write(dir.join("sub/b.rs"), "fn hello() {}").unwrap();
        std::fs::write(dir.join("bin.dat"), b"hello\0\0").unwrap();
        let large = File::create(dir.join("large.txt")).unwrap();
        large.set_len(MAX_FILE_BYTES + 1).unwrap();
        let files = vec![
            "a.txt".to_string(),
            "sub/b.rs".into(),
            "bin.dat".into(),
            "missing".into(),
            "large.txt".into(),
        ];
        let rx = spawn(
            dir.clone(),
            move || (files, false),
            vec![("sub/b.rs".into(), "unsaved hello\nhello".into())],
            opts("hello"),
            Arc::new(AtomicBool::new(false)),
            egui::Context::default(),
        );
        let mut found = Vec::new();
        loop {
            match rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap() {
                Msg::File(f) => found.push((f.rel, f.hits.iter().map(|h| (h.line, h.cols.clone())).collect::<Vec<_>>())),
                Msg::Done {
                    files,
                    truncated,
                    skipped,
                    walk_limited,
                } => {
                    assert_eq!(files, 2); // open b.rs + a.txt; binary and missing skipped
                    assert!(!truncated);
                    assert_eq!(skipped, 3);
                    assert!(!walk_limited);
                    break;
                }
                Msg::Error(e) => panic!("{e}"),
            }
        }
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(
            found,
            vec![
                // Open file first, searched from its unsaved text, not from disk.
                ("sub/b.rs".to_string(), vec![(0, 8..13), (1, 0..5)]),
                ("a.txt".to_string(), vec![(0, 0..5), (1, 6..11)]),
            ]
        );
    }
}
