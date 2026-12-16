//! Incremental syntax highlighting for the editor.
//!
//! egui_extras re-highlights the whole buffer whenever it changes (≈230 ms for a
//! 20k-line C file, i.e. on every keystroke). Here each line keeps its highlighted
//! spans plus the parser state after it; an edit re-highlights from the first
//! changed line only until the state matches the cached one again (usually one
//! line), and the laid-out galley is reused while the text doesn't change.

use crate::theme::{Palette, Part};
use eframe::egui::{self, Color32};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::OnceLock;
use syntect::highlighting::{FontStyle, HighlightIterator, HighlightState, Highlighter, Theme, ThemeSet};
use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxReference, SyntaxSet};

struct Assets {
    syntaxes: SyntaxSet,
    themes: ThemeSet,
    scopes: Scopes,
}

static ASSETS: OnceLock<Assets> = OnceLock::new();

fn assets() -> &'static Assets {
    ASSETS.get_or_init(|| Assets {
        syntaxes: syntaxes(),
        themes: ThemeSet::load_defaults(),
        scopes: Scopes::new(),
    })
}

/// Grammars the bundled set lacks: config files (INI, .env, TOML), Kotlin, Swift, Dockerfile, Vue, TypeScript (+ TSX),
/// SCSS (also Less and Sass), Zig, CMake, Terraform / HCL, Protocol Buffers, GraphQL, PowerShell and CAPL.
const EXTRA_SYNTAXES: [&str; 17] = [
    include_str!("../assets/syntaxes/INI.sublime-syntax"),
    include_str!("../assets/syntaxes/Dotenv.sublime-syntax"),
    include_str!("../assets/syntaxes/TOML.sublime-syntax"),
    include_str!("../assets/syntaxes/Kotlin.sublime-syntax"),
    include_str!("../assets/syntaxes/Swift.sublime-syntax"),
    include_str!("../assets/syntaxes/Dockerfile.sublime-syntax"),
    include_str!("../assets/syntaxes/Vue.sublime-syntax"),
    include_str!("../assets/syntaxes/TypeScript.sublime-syntax"),
    include_str!("../assets/syntaxes/TypeScriptReact.sublime-syntax"),
    include_str!("../assets/syntaxes/SCSS.sublime-syntax"),
    include_str!("../assets/syntaxes/Zig.sublime-syntax"),
    include_str!("../assets/syntaxes/CMake.sublime-syntax"),
    include_str!("../assets/syntaxes/HCL.sublime-syntax"),
    include_str!("../assets/syntaxes/Protobuf.sublime-syntax"),
    include_str!("../assets/syntaxes/GraphQL.sublime-syntax"),
    include_str!("../assets/syntaxes/PowerShell.sublime-syntax"),
    include_str!("../assets/syntaxes/CAPL.sublime-syntax"),
];

fn syntaxes() -> SyntaxSet {
    let mut builder = SyntaxSet::load_defaults_newlines().into_builder();
    for source in EXTRA_SYNTAXES {
        match syntect::parsing::SyntaxDefinition::load_from_str(source, true, None) {
            Ok(syntax) => builder.add(syntax),
            Err(e) => debug_assert!(false, "bad bundled grammar: {e}"),
        }
    }
    builder.build()
}

/// Load the syntax definitions on a background thread so opening the first file doesn't stall.
pub fn warm_up(ctx: egui::Context) {
    std::thread::spawn(move || {
        assets();
        ctx.request_repaint();
    });
}

fn theme(dark: bool) -> &'static Theme {
    // The syntect themes egui_extras' CodeTheme used (the edittr Dark / Light presets keep their colors).
    &assets().themes.themes[if dark { "base16-mocha.dark" } else { "Solarized (light)" }]
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub range: Range<usize>, // bytes, within the line
    pub part: Part,
    legacy_color: Option<Color32>,
    pub italics: bool,
    pub underline: bool,
}

impl Span {
    pub fn color(&self, palette: &Palette) -> Color32 {
        self.legacy_color
            .filter(|_| palette.uses_legacy_color(self.part))
            .unwrap_or_else(|| palette.color(self.part))
    }
}

pub type TokenLine = Vec<(Range<usize>, SemanticRole)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SemanticRole {
    part: Part,
    legacy: LegacySemantic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LegacySemantic {
    Both,
    Light,
    Neither,
}

impl SemanticRole {
    #[cfg(test)]
    pub(crate) fn new(part: Part) -> Self {
        Self {
            part,
            legacy: LegacySemantic::Both,
        }
    }

    fn applies(self, palette: &Palette) -> bool {
        !palette.uses_legacy_color(self.part)
            || self.legacy == LegacySemantic::Both
            || (self.legacy == LegacySemantic::Light && palette.preset().base == egui::Theme::Light)
    }
}

pub struct Line {
    hash: u64,
    pub spans: Vec<Span>,
    /// Brackets outside strings and comments: (byte in line, is an opener).
    pub brackets: Vec<(u32, bool)>,
    /// Parser + highlighter state after this line.
    end: (ParseState, HighlightState),
}

/// Files with more lines than this get their first full highlight (and the one after a
/// light/dark base changes) on a background thread, shown as plain text meanwhile, instead of
/// stalling the frame. At ~25-50 us per line (Rust's grammar is among the slowest), a
/// synchronous pass over a few hundred lines already cost a 10-20 ms frame.
const BACKGROUND_LINES: usize = 150;

struct Pending {
    version: u64,
    result: std::sync::mpsc::Receiver<(Vec<Line>, ScopeCache)>,
}

#[derive(Default)]
pub struct Cache {
    key: Option<(&'static str, bool)>, // syntax name, legacy style base
    lines: Vec<Line>,
    /// A background full highlight in progress, for `key`.
    pending: Option<Pending>,
    /// Document version the lines were last brought up to date with (`spans`).
    version: Option<u64>,
    categories: ScopeCache,
}

/// Grammars that have highlighted something already. A grammar compiles its regexes
/// on first use (Markdown, which embeds other languages, took ~40 ms), so the first
/// file of each language is highlighted in the background however short it is.
fn warmed_set() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static W: OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    W.get_or_init(Default::default)
}

fn warmed(name: &str) -> bool {
    warmed_set().lock().is_ok_and(|w| w.contains(name))
}

fn mark_warmed(name: &str) {
    if let Ok(mut w) = warmed_set().lock() {
        w.insert(name.to_string());
    }
}

#[cfg(test)]
pub(crate) fn mark_syntax_warmed_for_test(lang: &str) {
    mark_warmed(&syntax(lang).unwrap().name);
}

fn hash_str(s: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn syntax(lang: &str) -> Option<&'static SyntaxReference> {
    let ss = &assets().syntaxes;
    // `.env.local`, `.env.production`, ...
    let lang = if lang.starts_with(".env.") { "env" } else { lang };
    ss.find_syntax_by_name(lang)
        .or_else(|| ss.find_syntax_by_extension(lang))
        .or_else(|| match lang {
            // The bundled JavaScript grammar has no JSX / module-extension entries.
            "jsx" | "mjs" | "cjs" | "JavaScript React" => ss.find_syntax_by_extension("js"),
            _ => None,
        })
}

/// Lines above this are freed on a background thread, a batch at a time: each keeps the
/// parser state at its start, and freeing ~20k of them took ~60 ms on the UI thread (on
/// a theme switch or when closing the tab).
const BACKGROUND_DROP_LINES: usize = 2000;

fn drop_in_background(lines: Vec<Line>) {
    if lines.len() > BACKGROUND_DROP_LINES {
        std::thread::spawn(move || {
            // In small batches: freeing everything at once kept the allocator busy and
            // stalled the UI thread's own allocations for ~12 ms.
            let mut lines = lines;
            while !lines.is_empty() {
                lines.truncate(lines.len().saturating_sub(256));
                std::thread::sleep(std::time::Duration::from_micros(500));
            }
        });
    }
}

impl Drop for Cache {
    fn drop(&mut self) {
        drop_in_background(std::mem::take(&mut self.lines));
    }
}

impl Cache {
    /// Start or collect the background first pass; false while it runs.
    fn ensure(&mut self, ctx: &egui::Context, version: u64, text: &str, syntax: &'static SyntaxReference, dark: bool) -> bool {
        let key = (syntax.name.as_str(), dark);
        if self.key.as_ref() != Some(&key) {
            drop_in_background(std::mem::take(&mut self.lines));
            self.version = None;
            self.pending = None;
            self.key = Some(key);
        }
        if let Some(pending) = &self.pending {
            match pending.result.try_recv() {
                Ok((lines, categories)) => {
                    self.lines = lines;
                    self.categories = categories;
                    self.version = Some(pending.version);
                    self.pending = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return false,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.pending = None,
            }
        } else if self.lines.is_empty() && (!warmed(&syntax.name) || text.bytes().filter(|&b| b == b'\n').count() > BACKGROUND_LINES) {
            let (tx, rx) = std::sync::mpsc::channel();
            let (text, ctx) = (text.to_string(), ctx.clone());
            std::thread::spawn(move || {
                let mut c = Cache::default();
                c.update(&text, syntax, dark);
                mark_warmed(&syntax.name);
                let _ = tx.send((std::mem::take(&mut c.lines), std::mem::take(&mut c.categories)));
                ctx.request_repaint();
            });
            self.pending = Some(Pending { version, result: rx });
            return false;
        }
        true
    }

    /// Highlighted spans per line of `text` (version `version` of the document), updated
    /// incrementally; None while a big file's first pass runs in the background or when
    /// `lang` has no grammar.
    pub fn spans(&mut self, ctx: &egui::Context, version: u64, text: &str, lang: &str, dark: bool) -> Option<&[Line]> {
        let _ = ASSETS.get()?;
        let syntax = syntax(lang)?;
        let key = (syntax.name.as_str(), dark);
        if self.version == Some(version) && self.key.as_ref() == Some(&key) && self.pending.is_none() {
            return Some(&self.lines);
        }
        if !self.ensure(ctx, version, text, syntax, dark) {
            return None;
        }
        if self.version != Some(version) {
            self.update(text, syntax, dark);
            self.version = Some(version);
        }
        Some(&self.lines)
    }

    /// Bring `self.lines` in sync with `text`, re-highlighting as little as possible.
    fn update(&mut self, text: &str, syntax: &SyntaxReference, dark: bool) {
        let new: Vec<&str> = text.split_inclusive('\n').collect();
        let hashes: Vec<u64> = new.iter().map(|l| hash_str(l)).collect();
        let old = std::mem::take(&mut self.lines);
        // Unchanged lines at the start and at the end.
        let prefix = old.iter().zip(&hashes).take_while(|(o, h)| o.hash == **h).count();
        let max_suffix = old.len().min(new.len()) - prefix;
        let suffix = old
            .iter()
            .rev()
            .zip(hashes.iter().rev())
            .take(max_suffix)
            .take_while(|(o, h)| o.hash == **h)
            .count();

        let highlighter = Highlighter::new(theme(dark));
        let constant_color = Palette::defaults(dark).color(Part::Constant);
        let caps = matches!(
            syntax.name.as_str(),
            "C" | "C++" | "Objective-C" | "Objective-C++" | "Rust" | "Python" | "JavaScript" | "Go" | "Java" | "C#"
        );

        let mut old = old.into_iter();
        let mut lines: Vec<Line> = old.by_ref().take(prefix).collect();
        let mut state = match lines.last() {
            Some(l) => l.end.clone(),
            None => (ParseState::new(syntax), HighlightState::new(&highlighter, ScopeStack::new())),
        };
        // State entering the first changed line, in the old text too.
        let prefix_state = state.clone();
        // Old lines after the prefix; the last `suffix` of them can be reused once states match.
        let rest: Vec<Line> = old.collect();
        let reuse_from = rest.len() - suffix; // index into `rest` of the first reusable line
        let new_suffix_start = new.len() - suffix;
        let mut i = prefix;
        while i < new.len() {
            if i >= new_suffix_start {
                let k = reuse_from + (i - new_suffix_start);
                let old_entry = if k == 0 { &prefix_state } else { &rest[k - 1].end };
                // Same line, same state entering it: everything from here on is unchanged.
                if *old_entry == state {
                    lines.extend(rest.into_iter().skip(k));
                    break;
                }
            }
            let line = new[i];
            let (spans, brackets) = highlight_line(line, &mut state, &highlighter, caps, constant_color, &mut self.categories);
            lines.push(Line {
                hash: hashes[i],
                spans,
                brackets,
                end: state.clone(),
            });
            i += 1;
        }
        self.lines = lines;
    }
}

#[derive(Clone, Copy)]
struct ScopeStyle {
    part: Option<Part>,
    legacy_constant: bool,
}

type ScopeCache = HashMap<Scope, ScopeStyle>;

struct Scopes {
    categories: Vec<(Scope, Part)>,
    legacy_constants: [Scope; 9],
}

impl Scopes {
    fn new() -> Self {
        use Part::*;
        let categories = [
            ("comment.block.preprocessor", Disabled),
            ("comment.block.disabled", Disabled),
            ("meta.preprocessor.disabled", Disabled),
            ("comment", Comment),
            ("string", String),
            ("constant.numeric", Number),
            ("entity.name.constant.preprocessor", Macro),
            ("entity.name.function.preprocessor", Macro),
            ("keyword.control.import.define", Macro),
            ("keyword.control.import.include", Macro),
            ("entity.name.function.macro", Macro),
            ("entity.name.macro", Macro),
            ("support.macro", Macro),
            ("support.function.macro", Macro),
            ("constant.other.macro", Macro),
            ("variable.other.macro", Macro),
            ("keyword.control.import", Keyword),
            ("keyword.control.preprocessor", Macro),
            ("keyword.operator", Operator),
            ("keyword", Keyword),
            ("storage", Keyword),
            ("entity.name.constant", Constant),
            ("variable.other.constant", Constant),
            ("constant", Constant),
            ("entity.name.type", Type),
            ("entity.name.class", Type),
            ("entity.name.enum", Type),
            ("entity.name.struct", Type),
            ("entity.name.namespace", Type),
            ("entity.name.module", Type),
            ("support.type", Type),
            ("support.class", Type),
            ("entity.name.function", Function),
            ("support.function", Function),
            ("variable", Variable),
            ("punctuation", Operator),
            ("meta.preprocessor", Macro),
            ("meta.macro", Macro),
        ]
        .into_iter()
        .map(|(scope, part)| (Scope::new(scope).unwrap(), part))
        .collect();
        let legacy_constants = [
            "entity.name.constant",
            "entity.name.function.preprocessor",
            "support.macro",
            "variable.other.constant",
            "constant.other.macro",
            "constant.other.caps",
            "constant.other.rust",
            "constant.other.java",
            "constant.other.enum",
        ]
        .map(|name| Scope::new(name).unwrap());
        Self {
            categories,
            legacy_constants,
        }
    }

    fn category(&self, stack: &ScopeStack, memo: &mut ScopeCache) -> (Part, bool) {
        let mut part = Part::Foreground;
        let mut legacy_constant = false;
        for &scope in stack.as_slice() {
            let style = memo.entry(scope).or_insert_with(|| ScopeStyle {
                part: self
                    .categories
                    .iter()
                    .find(|(prefix, _)| prefix.is_prefix_of(scope))
                    .map(|&(_, part)| part),
                legacy_constant: self.legacy_constants.iter().any(|&prefix| prefix.is_prefix_of(scope)),
            });
            legacy_constant = style.legacy_constant;
            match style.part {
                // Literal interiors keep their color even if a punctuation scope is nested inside.
                Some(literal @ (Part::Comment | Part::String | Part::Disabled)) => return (literal, false),
                Some(category) => part = category,
                None => {}
            }
        }
        (part, legacy_constant)
    }
}

fn highlight_line(
    line: &str,
    state: &mut (ParseState, HighlightState),
    highlighter: &Highlighter,
    caps: bool,
    constant_color: Color32,
    categories: &mut ScopeCache,
) -> (Vec<Span>, Vec<(u32, bool)>) {
    let assets = assets();
    let Ok(ops) = state.0.parse_line(line, &assets.syntaxes) else {
        return Default::default();
    };
    let scopes = &assets.scopes;
    let mut stack = state.1.path.clone();
    // Syntect's style iterator advances its own stack past each piece before returning it.
    // Inspect the same ranges with the stack in effect for the piece itself.
    let mut regions = syntect::easy::ScopeRangeIterator::new(&ops, line);
    let mut spans = Vec::new();
    let mut brackets = Vec::new();
    let mut pos = 0;
    let has_brackets = line.bytes().any(|b| matches!(b, b'(' | b')' | b'[' | b']' | b'{' | b'}'));
    let mut caps_names = cap_names(line, caps).peekable();

    for (style, piece) in HighlightIterator::new(&mut state.1, &ops, line, highlighter) {
        let end = pos + piece.len();
        let mut span = Span {
            range: pos..end,
            part: Part::Foreground,
            legacy_color: Some(Color32::from_rgb(style.foreground.r, style.foreground.g, style.foreground.b)),
            italics: style.font_style.contains(FontStyle::ITALIC),
            underline: style.font_style.contains(FontStyle::UNDERLINE),
        };
        for (range, op) in regions.by_ref() {
            let _ = stack.apply(op);
            if !range.is_empty() {
                break;
            }
        }
        let (part, legacy_constant) = scopes.category(&stack, categories);
        span.part = part;
        if legacy_constant {
            span.legacy_color = Some(constant_color);
        }
        let has_caps = caps_names.peek().is_some_and(|name| name.start < end);
        let in_code = !matches!(part, Part::String | Part::Comment | Part::Disabled);
        if in_code && has_brackets {
            for (i, b) in piece.bytes().enumerate() {
                match b {
                    b'(' | b'[' | b'{' => brackets.push(((pos + i) as u32, true)),
                    b')' | b']' | b'}' => brackets.push(((pos + i) as u32, false)),
                    _ => {}
                }
            }
        }
        if has_caps {
            // Only fill in plain identifiers. Explicit keyword, function and type scopes keep their colors.
            let color_caps = matches!(part, Part::Foreground | Part::Variable);
            while let Some(name) = caps_names.next_if(|name| name.start < end) {
                if !color_caps || name.start < pos || name.end > end {
                    continue;
                }
                if span.range.start < name.start {
                    spans.push(Span {
                        range: span.range.start..name.start,
                        ..span
                    });
                }
                span.range.start = name.end;
                spans.push(Span {
                    range: name,
                    part: Part::Constant,
                    legacy_color: Some(constant_color),
                    ..span
                });
            }
        }
        if !span.range.is_empty() {
            spans.push(span);
        }
        pos = end;
    }
    (spans, brackets)
}

fn cap_names(line: &str, enabled: bool) -> impl Iterator<Item = Range<usize>> + '_ {
    let bytes = if enabled { line.as_bytes() } else { &[] };
    let mut from = 0;
    std::iter::from_fn(move || {
        while let Some(offset) = bytes[from..].iter().position(u8::is_ascii_uppercase) {
            let start = from + offset;
            let end = start
                + 1
                + bytes[start + 1..]
                    .iter()
                    .take_while(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || **b == b'_')
                    .count();
            from = end;
            if end - start >= 2
                && !line[..start].chars().next_back().is_some_and(identifier_char)
                && !line[end..].chars().next().is_some_and(identifier_char)
            {
                return Some(start..end);
            }
        }
        None
    })
    .fuse()
}

fn identifier_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '$') || (!c.is_ascii() && !c.is_whitespace())
}

/// Map server tokens to the same roles used by syntax highlighting.
pub fn semantic_role(kind: &str, modifiers: &[String], clangd: bool) -> Option<SemanticRole> {
    use LegacySemantic::{Both, Light, Neither};
    use Part::*;
    let has = |m: &str| modifiers.iter().any(|x| x == m);
    let (part, legacy) = match kind {
        "macro" => (Macro, Both),
        // rust-analyzer has its own `const` type for constants.
        "enumMember" | "constant" | "const" => (Constant, Both),
        "variable" if has("readonly") && (has("static") || has("globalScope") || has("fileScope")) => (Constant, Both),
        "variable" if has("constant") => (Constant, Both),
        "function" | "method" => (Function, Both),
        "type" | "class" | "struct" | "enum" | "interface" | "typeParameter" | "concept" | "typeAlias" | "union" | "builtinType" => {
            (Type, Both)
        }
        "namespace" => (Type, Light),
        "parameter" => (Variable, Both),
        "variable" | "property" => (Variable, Neither),
        "keyword" | "modifier" => (Keyword, Neither),
        "string" | "regexp" => (String, Neither),
        "number" => (Number, Neither),
        "operator" => (Operator, Neither),
        // clangd reports inactive preprocessor branches as semantic comments.
        "comment" if clangd || has("inactive") || has("disabled") => (Disabled, Both),
        "comment" => (Comment, Both),
        _ => return None,
    };
    Some(SemanticRole { part, legacy })
}

/// Overlay semantic token roles (sorted, non-overlapping byte ranges) on a line of syntax spans.
pub fn overlay(spans: &[Span], over: &[(Range<usize>, SemanticRole)], len: usize, palette: &Palette) -> Vec<Span> {
    let plain = |range: Range<usize>| Span {
        range,
        part: Part::Foreground,
        legacy_color: None,
        italics: false,
        underline: false,
    };
    // Full coverage of 0..len first.
    let mut base = Vec::with_capacity(spans.len() + 2);
    let mut pos = 0;
    for s in spans {
        let (a, b) = (s.range.start.min(len), s.range.end.min(len));
        if a < pos || a >= b {
            continue;
        }
        if a > pos {
            base.push(plain(pos..a));
        }
        base.push(Span { range: a..b, ..s.clone() });
        pos = b;
    }
    if pos < len {
        base.push(plain(pos..len));
    }
    let mut out = Vec::with_capacity(base.len() + over.len() * 2);
    let mut o = over.iter().filter(|(_, role)| role.applies(palette)).peekable();
    for s in base {
        let mut start = s.range.start;
        while start < s.range.end {
            while o.next_if(|(r, _)| r.end <= start).is_some() {}
            match o.peek() {
                Some((r, role)) if r.start < s.range.end => {
                    if r.start > start {
                        out.push(Span {
                            range: start..r.start,
                            ..s.clone()
                        });
                        start = r.start;
                    }
                    let end = r.end.min(s.range.end);
                    out.push(Span {
                        range: start..end,
                        part: role.part,
                        legacy_color: None,
                        ..s.clone()
                    });
                    start = end;
                }
                _ => {
                    out.push(Span {
                        range: start..s.range.end,
                        ..s.clone()
                    });
                    start = s.range.end;
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod semantic_tests {
    use super::*;

    fn span(range: Range<usize>, part: Part) -> Span {
        Span {
            range,
            part,
            legacy_color: None,
            italics: false,
            underline: false,
        }
    }

    #[test]
    fn overlays_semantic_colors_on_syntax_spans() {
        use Part::*;
        let macro_role = SemanticRole::new(Macro);
        let palette = Palette::defaults(true);
        let spans = [span(0..3, Type), span(4..12, Variable)];
        let ranges = |out: Vec<Span>| out.into_iter().map(|s| (s.range, s.part)).collect::<Vec<_>>();
        assert_eq!(
            ranges(overlay(&spans, &[(4..7, macro_role), (8..11, macro_role)], 12, &palette)),
            vec![
                (0..3, Type),
                (3..4, Foreground),
                (4..7, Macro),
                (7..8, Variable),
                (8..11, Macro),
                (11..12, Variable)
            ]
        );
        assert_eq!(
            ranges(overlay(&spans, &[(2..6, macro_role)], 12, &palette)),
            vec![(0..2, Type), (2..3, Macro), (3..4, Macro), (4..6, Macro), (6..12, Variable)]
        );
        assert!(overlay(&[], &[], 0, &palette).is_empty());
    }

    #[test]
    fn semantic_roles_for_macros_constants_and_types() {
        let part = |kind, modifiers: &[String]| semantic_role(kind, modifiers, true).map(|role| role.part);
        assert_eq!(part("macro", &[]), Some(Part::Macro));
        assert_eq!(part("enumMember", &[]), Some(Part::Constant));
        let mods = ["readonly".to_string(), "fileScope".to_string()];
        assert_eq!(part("variable", &mods), Some(Part::Constant));
        assert_eq!(part("variable", &[]), Some(Part::Variable));
        assert_eq!(part("keyword", &[]), Some(Part::Keyword));
        assert_eq!(part("function", &[]), Some(Part::Function));
        assert_eq!(part("comment", &[]), Some(Part::Disabled));
        assert_eq!(semantic_role("comment", &[], false).unwrap().part, Part::Comment);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syntect_scopes_map_to_palette_roles() {
        use Part::*;
        let scopes = Scopes::new();
        let mut categories = HashMap::new();
        for (names, expected) in [
            (&["source.c"][..], Foreground),
            (&["source.c", "comment.line.c", "punctuation.definition.comment.c"], Comment),
            (&["string.quoted.double", "constant.character.escape"], String),
            (&["keyword.control.c"], Keyword),
            (&["storage.modifier.rs"], Keyword),
            (&["constant.numeric.integer.c"], Number),
            (&["constant.other.enum.cs"], Constant),
            (&["entity.name.function.preprocessor.c"], Macro),
            (&["meta.preprocessor.c", "keyword.control.preprocessor.c"], Macro),
            (&["entity.name.type.rust"], Type),
            (&["support.type.c"], Type),
            (&["entity.name.function.c"], Function),
            (&["support.function.c"], Function),
            (&["variable.parameter.js"], Variable),
            (&["keyword.operator.arithmetic"], Operator),
            (&["punctuation.separator.c"], Operator),
            (&["comment.block.preprocessor.c"], Disabled),
        ] {
            let stack = ScopeStack::from_vec(names.iter().map(|name| Scope::new(name).unwrap()).collect());
            assert_eq!(scopes.category(&stack, &mut categories).0, expected, "{names:?}");
        }
    }

    #[test]
    fn bundled_constant_scopes() {
        let c = "#define BUF_SIZE 256\n#define addOne(x) ((x) + 1)\nenum Size { small, LARGE };\nint local = BUF_SIZE;\n";
        for (lang, sample) in [
            ("c", c),
            ("cpp", c),
            ("m", c),
            ("mm", c),
            ("rs", "const MAX: u32 = 1;\nstatic lower: u32 = MAX;\nenum Size { Small, LARGE }\n"),
            ("py", "MAX_RETRIES = 3\nlocal = MAX_RETRIES\n"),
            ("js", "const max = 3, MAX = 4;\nlet local = MAX;\n"),
            ("ts", "const MAX: number = 3;\nenum Size { Small, LARGE }\nlet local = MAX;\n"),
            ("go", "package main\nconst max = 3\nconst MAX = max\nvar local = MAX\n"),
            (
                "java",
                "class Example { static final int max = 3, MAX = 4; int local = MAX; }\nenum Size { Small, LARGE }\n",
            ),
            (
                "cs",
                "class Example { const int max = 3, MAX = 4; int local = MAX; }\nenum Size { Small, LARGE }\n",
            ),
        ] {
            let syn = syntax(lang).unwrap();
            println!("{lang}: {}", syn.name);
            let mut parser = ParseState::new(syn);
            let mut stack = ScopeStack::new();
            for line in sample.split_inclusive('\n') {
                let ops = parser.parse_line(line, &assets().syntaxes).unwrap();
                for (range, op) in syntect::easy::ScopeRangeIterator::new(&ops, line) {
                    stack.apply(op).unwrap();
                    let piece = &line[range];
                    if piece.chars().any(|c| c.is_ascii_alphabetic()) {
                        println!("  {piece:?} {stack:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn constants_and_macros_have_distinct_editable_roles() {
        let c = concat!(
            "#define BUF_SIZE 256\n#define addOne(x) ((x) + 1)\n#define lower 8\n",
            "enum Size { SMALL, LARGE };\nint get(void) { int local = BUF_SIZE; return local; }\n",
            "char *s = \"BUF_SIZE\"; /* BUF_SIZE\nBUF_SIZE */\n",
        );
        let macros = &[("BUF_SIZE", 2), ("addOne", 1), ("lower", 1), ("SMALL", 1), ("LARGE", 1)][..];
        for (lang, source, constants) in [
            ("h", c, macros),
            ("c", c, macros),
            ("cpp", c, macros),
            ("hpp", c, macros),
            ("m", c, macros),
            ("mm", c, macros),
            (
                "rs",
                "const MAX: u32 = 1;\nstatic SIZE: u32 = MAX;\nfn get() { let local = SIZE; let s = \"MAX\"; } // MAX\n",
                &[("MAX", 2), ("SIZE", 2)][..],
            ),
            (
                "py",
                "MAX_RETRIES = 3\nlocal = MAX_RETRIES\ns = \"MAX_RETRIES\" # MAX_RETRIES\n",
                &[("MAX_RETRIES", 2)][..],
            ),
            (
                "js",
                "const MAX = 3;\nlet local = MAX;\nlet s = \"MAX\"; // MAX\n",
                &[("MAX", 2)][..],
            ),
            (
                "ts",
                "const MAX: number = 3;\nlet local = MAX;\nlet s = \"MAX\"; // MAX\n",
                &[("MAX", 2)][..],
            ),
            ("go", "const MAX = 3\nvar local = MAX\nvar s = \"MAX\" // MAX\n", &[("MAX", 2)][..]),
            ("java", "enum Size { LARGE; int local = 3; } // LARGE\n", &[("LARGE", 1)][..]),
            (
                "cs",
                "enum Size { Small, LARGE } // Small\nclass Example { int local = 3; }\n",
                &[("Small", 1), ("LARGE", 1)][..],
            ),
        ] {
            let syn = syntax(lang).unwrap();
            let mut cache = Cache::default();
            cache.update(source, syn, true);
            let actual: Vec<_> = cache
                .lines
                .iter()
                .flat_map(|line| line.spans.iter().flat_map(|s| std::iter::repeat_n(s.part, s.range.len())))
                .collect();
            for &(name, count) in constants {
                for (start, _) in source.match_indices(name).take(count) {
                    let part = if source[..start].ends_with("#define ") {
                        Part::Macro
                    } else {
                        Part::Constant
                    };
                    assert!(
                        actual[start..start + name.len()].iter().all(|&p| p == part),
                        "{lang} {name} at {start}: {:?}",
                        actual[start]
                    );
                }
            }
            assert_ne!(actual[source.find("local").unwrap()], Part::Constant);
            for name in ["\"MAX\"", "\"BUF_SIZE\"", "\"MAX_RETRIES\""] {
                if let Some(start) = source.find(name) {
                    assert_eq!(actual[start + 1], Part::String);
                }
            }
        }
    }

    #[test]
    fn fallback_requires_a_whole_uppercase_identifier() {
        let source = "int local = (BUF_SIZE + ID2 + X_ + X + xBUF + BUFfoo + _BUF + žBUF + 0xFF + 1E10);\n";
        let names: Vec<_> = cap_names(source, true).map(|name| &source[name]).collect();
        assert_eq!(names, ["BUF_SIZE", "ID2", "X_"]);
        assert!(cap_names(source, false).next().is_none());
    }

    #[test]
    #[ignore = "run in isolation with --release --ignored --nocapture for timings"]
    fn c_highlighting_per_line() {
        const LINES: usize = 20_000;
        let mut source = String::new();
        for i in 0..LINES / 5 {
            use std::fmt::Write as _;
            writeln!(
                source,
                "#define SIZE_{i} 256\nint get_{i}(int index) {{\n    int local = index + SIZE_{i};\n    return local;\n}}"
            )
            .unwrap();
        }
        let syn = syntax("c").unwrap();
        Cache::default().update(&source, syn, true);
        let mut samples: Vec<_> = (0..9)
            .map(|_| {
                let mut cache = Cache::default();
                let start = std::time::Instant::now();
                cache.update(&source, syn, true);
                let elapsed = start.elapsed();
                assert_eq!(cache.lines.len(), LINES);
                elapsed.div_f64(LINES as f64)
            })
            .collect();
        samples.sort_unstable();
        println!("20,000-line C file: {:?}/line median ({samples:?})", samples[samples.len() / 2]);
    }

    fn full(text: &str, lang: &str) -> Vec<Vec<Span>> {
        let mut c = Cache::default();
        c.update(text, syntax(lang).unwrap(), true);
        c.lines.iter().map(|l| l.spans.clone()).collect()
    }

    fn incremental(steps: &[&str], lang: &str) -> Vec<Vec<Span>> {
        let mut c = Cache::default();
        for t in steps {
            c.update(t, syntax(lang).unwrap(), true);
        }
        c.lines.iter().map(|l| l.spans.clone()).collect()
    }

    #[test]
    fn brackets_outside_strings_and_comments() {
        let mut c = Cache::default();
        c.update("let s = \"(\"; // [\nf(a[0]);\n", syntax("rs").unwrap(), true);
        assert!(c.lines[0].brackets.is_empty());
        assert_eq!(c.lines[1].brackets, vec![(1, true), (3, true), (5, false), (6, false)]);
    }

    #[test]
    fn incremental_matches_full_highlighting() {
        let base = "fn main() {\n    let x = MAX;\n    // MAX\n    call(x);\n}\n";
        let edits = [
            // typing inside a line
            "fn main() {\n    let xy = MAX;\n    // MAX\n    call(x);\n}\n",
            // opening a block comment changes everything after it
            "fn main() {\n    /* let x = MAX;\n    // MAX\n    call(x);\n}\n",
            // closing it again
            "fn main() {\n    /* let x = MAX; */\n    // MAX\n    call(x);\n}\n",
            // inserting and deleting lines
            "use a;\nfn main() {\n    let x = MAX;\n    call(x);\n}\n",
            "",
            "x",
        ];
        for e in edits {
            assert_eq!(incremental(&[base, e], "rs"), full(e, "rs"), "edit {e:?}");
        }
    }

    #[test]
    fn reuses_unchanged_lines_after_an_edit() {
        let mut lines: Vec<String> = (0..2000).map(|i| format!("int f{i}(void) {{ return {i}; }}\n")).collect();
        let mut c = Cache::default();
        let syn = syntax("c").unwrap();
        c.update(&lines.concat(), syn, true);
        lines[1000] = "int changed(void) { return 0; }\n".into();
        let t = std::time::Instant::now();
        c.update(&lines.concat(), syn, true);
        // Re-highlighting one line (plus hashing) is far below a full pass.
        assert!(t.elapsed() < std::time::Duration::from_millis(50), "{:?}", t.elapsed());
        assert_eq!(c.lines.len(), 2000);
    }

    #[test]
    fn config_file_grammars() {
        for (lang, name) in [
            ("ini", "INI"),
            ("cfg", "INI"),
            (".env", "Dotenv"),
            ("env", "Dotenv"),
            (".env.local", "Dotenv"),
            ("toml", "TOML"),
        ] {
            assert_eq!(syntax(lang).map(|s| s.name.as_str()), Some(name), "{lang}");
        }
        let highlighter = Highlighter::new(theme(true));
        let parts = |lang: &str, line: &str| {
            let syntax = syntax(lang).unwrap();
            let mut state = (ParseState::new(syntax), HighlightState::new(&highlighter, ScopeStack::new()));
            let text = format!("{line}\n");
            let (spans, _) = highlight_line(&text, &mut state, &highlighter, false, Color32::WHITE, &mut ScopeCache::new());
            spans
                .into_iter()
                .map(|s| (line[s.range.start.min(line.len())..s.range.end.min(line.len())].to_string(), s.part))
                .collect::<Vec<_>>()
        };
        let has = |spans: &[(String, Part)], text: &str, part: Part| spans.iter().any(|(t, p)| t.trim() == text && *p == part);
        let ini = parts("ini", "[server]");
        assert!(has(&ini, "server", Part::Type), "{ini:?}");
        let ini = parts("ini", "port = 8080 ; note");
        assert!(
            has(&ini, "port", Part::Keyword) && has(&ini, "8080", Part::Number) && has(&ini, "; note", Part::Comment),
            "{ini:?}"
        );
        let env = parts("env", "export API_URL=\"https://${HOST}/v1\" # prod");
        assert!(has(&env, "API_URL", Part::Keyword) && has(&env, "# prod", Part::Comment), "{env:?}");
        let env = parts("env", "LIB_PATH=${HOME}/lib");
        assert!(has(&env, "${HOME}", Part::Variable), "{env:?}");
        let toml = parts("toml", "version = \"1.2\"  # x");
        assert!(has(&toml, "version", Part::Keyword) && has(&toml, "# x", Part::Comment), "{toml:?}");
    }

    #[test]
    fn kotlin_swift_dockerfile_vue_grammars() {
        for (lang, name) in [
            ("kt", "Kotlin"),
            ("kts", "Kotlin"),
            ("swift", "Swift"),
            ("Dockerfile", "Dockerfile"),
            ("dockerfile", "Dockerfile"),
            ("Containerfile", "Dockerfile"),
            ("vue", "Vue"),
        ] {
            assert_eq!(syntax(lang).map(|s| s.name.as_str()), Some(name), "{lang}");
        }
        let highlighter = Highlighter::new(theme(true));
        // Highlights `text` line by line (keeping the parser state) and returns (text, part) of every span.
        let parts = |lang: &str, text: &str| {
            let syntax = syntax(lang).unwrap();
            let mut state = (ParseState::new(syntax), HighlightState::new(&highlighter, ScopeStack::new()));
            let mut out = Vec::new();
            for line in text.split_inclusive('\n') {
                let (spans, _) = highlight_line(line, &mut state, &highlighter, false, Color32::WHITE, &mut ScopeCache::new());
                out.extend(
                    spans
                        .into_iter()
                        .map(|s| (line[s.range.start.min(line.len())..s.range.end.min(line.len())].to_string(), s.part)),
                );
            }
            out
        };
        let has = |spans: &[(String, Part)], text: &str, part: Part| spans.iter().any(|(t, p)| t.trim() == text && *p == part);

        let kt = parts(
            "kt",
            "package a.b\n/* outer /* inner */ still */\nclass Box<T>(val x: Int) {\n    fun get(): String = \"v=${x + 1} $x\"\n}\nval n = 0x1F\n",
        );
        assert!(has(&kt, "Box", Part::Type) && has(&kt, "get", Part::Function), "{kt:?}");
        assert!(has(&kt, "still */", Part::Comment) && has(&kt, "fun", Part::Keyword), "{kt:?}");
        assert!(
            has(&kt, "v=", Part::String) && has(&kt, "1", Part::Number) && has(&kt, "0x1F", Part::Number),
            "{kt:?}"
        );
        assert!(!has(&kt, "x", Part::String), "template expressions aren't string: {kt:?}");

        let swift = parts(
            "swift",
            "import UIKit\nstruct Point { let x: Double }\nfunc show(_ p: Point) -> String {\n    return \"x = \\(p.x)\" // done\n}\n",
        );
        assert!(has(&swift, "Point", Part::Type) && has(&swift, "show", Part::Function), "{swift:?}");
        assert!(
            has(&swift, "return", Part::Keyword) && has(&swift, "// done", Part::Comment),
            "{swift:?}"
        );
        assert!(has(&swift, "x =", Part::String) && !has(&swift, "p", Part::String), "{swift:?}");

        let docker = parts(
            "Dockerfile",
            "# syntax=docker/dockerfile:1\nFROM rust:1.80 AS build\nARG MODE=release\nRUN cargo build --$MODE \\\n    && echo \"done\"\nCOPY --from=build /app /app\n# comment\nCMD [\"/app\"]\n",
        );
        assert!(
            has(&docker, "FROM", Part::Keyword) && has(&docker, "RUN", Part::Keyword),
            "{docker:?}"
        );
        assert!(
            has(&docker, "COPY", Part::Keyword) && has(&docker, "CMD", Part::Keyword),
            "{docker:?}"
        );
        assert!(
            has(&docker, "build", Part::Type) && has(&docker, "# comment", Part::Comment),
            "{docker:?}"
        );
        assert!(
            has(&docker, "\"done\"", Part::String) || has(&docker, "done", Part::String),
            "{docker:?}"
        );

        let vue = parts(
            "vue",
            "<template>\n  <p>{{ count + 1 }}</p>\n</template>\n<script>\nexport default { data() { return { count: 0 } } }\n</script>\n",
        );
        assert!(has(&vue, "1", Part::Number) && has(&vue, "export", Part::Keyword), "{vue:?}");
    }

    #[test]
    fn typescript_scss_zig_cmake_grammars() {
        for (lang, name) in [
            ("ts", "TypeScript"),
            ("mts", "TypeScript"),
            ("TypeScript", "TypeScript"),
            ("tsx", "TypeScript React"),
            ("jsx", "JavaScript"),
            ("scss", "SCSS"),
            ("less", "SCSS"),
            ("zig", "Zig"),
            ("cmake", "CMake"),
            ("CMakeLists.txt", "CMake"),
        ] {
            assert_eq!(syntax(lang).map(|s| s.name.as_str()), Some(name), "{lang}");
        }
        let highlighter = Highlighter::new(theme(true));
        let parts = |lang: &str, text: &str| {
            let syntax = syntax(lang).unwrap();
            let mut state = (ParseState::new(syntax), HighlightState::new(&highlighter, ScopeStack::new()));
            let mut out = Vec::new();
            for line in text.split_inclusive('\n') {
                let (spans, _) = highlight_line(line, &mut state, &highlighter, false, Color32::WHITE, &mut ScopeCache::new());
                out.extend(
                    spans
                        .into_iter()
                        .map(|s| (line[s.range.start.min(line.len())..s.range.end.min(line.len())].to_string(), s.part)),
                );
            }
            out
        };
        let has = |spans: &[(String, Part)], text: &str, part: Part| spans.iter().any(|(t, p)| t.trim() == text && *p == part);

        let ts = parts(
            "ts",
            "interface User { name: string; id?: number }\nexport function greet(u: User): string {\n    const re = /a[/]b/g; // note\n    return `hi ${u.name.toUpperCase()}`;\n}\n",
        );
        assert!(
            has(&ts, "User", Part::Type) && has(&ts, "string", Part::Type) && has(&ts, "greet", Part::Function),
            "{ts:?}"
        );
        assert!(
            has(&ts, "interface", Part::Keyword) && has(&ts, "return", Part::Keyword) && has(&ts, "// note", Part::Comment),
            "{ts:?}"
        );
        assert!(!has(&ts, "toUpperCase", Part::String) && has(&ts, "hi", Part::String), "{ts:?}");
        assert!(
            ts.iter().any(|(t, p)| t.contains("a[/]b") && *p == Part::String),
            "regex literal: {ts:?}"
        );

        let tsx = parts(
            "tsx",
            "const [n, setN] = useState<number>(0);\nreturn (\n  <div className=\"box\">\n    Count: {n + 1}\n    <Button onClick={() => setN(n)} />\n  </div>\n);\nconst x = 1;\n",
        );
        assert!(!has(&tsx, "useState", Part::Type) && has(&tsx, "number", Part::Type), "{tsx:?}");
        assert!(
            has(&tsx, "box", Part::String) && has(&tsx, "1", Part::Number) && !has(&tsx, "div", Part::Keyword),
            "{tsx:?}"
        );
        assert!(!tsx.iter().any(|(t, p)| t.contains("Count") && *p == Part::String), "{tsx:?}");
        assert!(
            has(&tsx, "const", Part::Keyword) && tsx.iter().filter(|(t, _)| t.trim() == "const").count() == 2,
            "after JSX: {tsx:?}"
        );

        let scss = parts(
            "scss",
            "@use 'sass:math';\n$gap: 8px; // spacing\n.card:hover, a {\n  margin: math.div($gap, 2) !important;\n  &--wide { width: #{$gap * 2}; color: #fff; }\n}\n",
        );
        assert!(
            has(&scss, "$gap", Part::Variable) && has(&scss, "8px", Part::Number) && has(&scss, "// spacing", Part::Comment),
            "{scss:?}"
        );
        assert!(
            has(&scss, "margin", Part::Type) && has(&scss, "'sass:math'", Part::String) || has(&scss, "sass:math", Part::String),
            "{scss:?}"
        );
        assert!(has(&scss, "div", Part::Function) && has(&scss, "#fff", Part::Constant), "{scss:?}");

        let zig = parts(
            "zig",
            "const std = @import(\"std\");\nconst Point = struct { x: i32 };\npub fn main() !void {\n    // hi\n    const p: u8 = 0x10;\n}\n",
        );
        assert!(
            has(&zig, "@import", Part::Function) && has(&zig, "Point", Part::Type) && has(&zig, "main", Part::Function),
            "{zig:?}"
        );
        assert!(
            has(&zig, "i32", Part::Type) && has(&zig, "0x10", Part::Number) && has(&zig, "// hi", Part::Comment),
            "{zig:?}"
        );

        let cmake = parts(
            "CMakeLists.txt",
            "cmake_minimum_required(VERSION 3.20)\n# build\nif(WIN32)\n  add_executable(app main.c \"${SRC_DIR}/x.c\")\nendif()\ntarget_link_libraries(app PRIVATE $<TARGET_FILE:lib>)\n",
        );
        assert!(
            has(&cmake, "add_executable", Part::Function) && has(&cmake, "if", Part::Keyword) && has(&cmake, "# build", Part::Comment),
            "{cmake:?}"
        );
        assert!(
            has(&cmake, "3.20", Part::Number) && has(&cmake, "PRIVATE", Part::Constant),
            "{cmake:?}"
        );
        assert!(
            cmake.iter().any(|(t, p)| t.contains("SRC_DIR") && *p == Part::Variable),
            "{cmake:?}"
        );
    }

    #[test]
    fn capl_grammar() {
        for lang in ["can", "cin", "CAN"] {
            assert_eq!(syntax(lang).map(|s| s.name.as_str()), Some("CAPL"), "{lang}");
        }
        let text = r#"/*@!Encoding:1252*/
includes
{
  #include "common.cin"
}
variables {
  message EngineData engineMsg;
  message 0x18FF10x extended = { dlc = 8 };
  msTimer cycle;
  const long MAX_COUNT = 10;
  char text[20] = "on message";
}
on message CAN1.Gateway // from the bus
{
  if (this.byte(0) % 2 == 1.5) output(engineMsg);
  @sysvar::Engine::Speed = $EngineData::RPM.raw;
  write("%d in %s", this.long(4), %NODE_NAME%);
}
on key 'a' { setTimer(cycle, 100); }
on sysvar_update Body::Door { on = 3; }
on message *
{
}
on somethingNew Name {}
testcase CheckDoor(int timer_ms) { return; }
"#;
        let highlighter = Highlighter::new(theme(true));
        let mut state = (
            ParseState::new(syntax("can").unwrap()),
            HighlightState::new(&highlighter, ScopeStack::new()),
        );
        let lines: Vec<Vec<_>> = text
            .split_inclusive('\n')
            .map(|line| {
                let (spans, _) = highlight_line(line, &mut state, &highlighter, false, Color32::WHITE, &mut ScopeCache::new());
                spans.into_iter().map(|s| (line[s.range].trim().to_string(), s.part)).collect()
            })
            .collect();
        let check = |start: &str, expected: &[(&str, Part)]| {
            let i = text.lines().position(|line| line.trim_start().starts_with(start)).unwrap();
            for &(token, part) in expected {
                assert!(
                    lines[i].iter().any(|(t, p)| t.trim_matches(['"', '\'']) == token && *p == part),
                    "{token} {part:?}: {:?}",
                    lines[i]
                );
            }
        };
        use Part::*;
        assert!(lines[0].iter().all(|(t, p)| t.is_empty() || *p == Comment), "{:?}", lines[0]);
        check("includes", &[("includes", Keyword)]);
        check("#include", &[("#include", Macro), ("common.cin", String)]);
        check("variables", &[("variables", Keyword)]);
        check(
            "message Eng",
            &[("message", Keyword), ("EngineData", Type), ("engineMsg", Foreground)],
        );
        check("message 0x", &[("message", Keyword), ("0x18FF10x", Number), ("8", Number)]);
        check("msTimer", &[("msTimer", Keyword)]);
        check("const", &[("const", Keyword), ("long", Keyword), ("MAX_COUNT", Constant)]);
        check("char", &[("char", Keyword), ("on message", String)]);
        check(
            "on message CAN1",
            &[
                ("on", Keyword),
                ("message", Keyword),
                ("CAN1", Constant),
                ("Gateway", Function),
                ("// from the bus", Comment),
            ],
        );
        check(
            "if",
            &[
                ("if", Keyword),
                ("this", Keyword),
                ("byte", Function),
                ("%", Operator),
                ("1.5", Number),
                ("output", Function),
            ],
        );
        check("@sysvar", &[("@sysvar::Engine::Speed", Variable), ("$EngineData::RPM", Variable)]);
        check("write", &[("write", Function), ("long", Function), ("%NODE_NAME%", Macro)]);
        check(
            "on key",
            &[("key", Keyword), ("a", String), ("setTimer", Function), ("100", Number)],
        );
        check("on sysvar", &[("sysvar_update", Keyword), ("Body::Door", Function), ("3", Number)]);
        check("on message *", &[("*", Operator)]);
        check(
            "on somethingNew",
            &[("on", Keyword), ("somethingNew", Function), ("Name", Function)],
        );
        check(
            "testcase",
            &[
                ("testcase", Keyword),
                ("CheckDoor", Function),
                ("int", Keyword),
                ("return", Keyword),
            ],
        );
    }

    #[test]
    fn hcl_proto_graphql_powershell_grammars() {
        for (lang, name) in [
            ("tf", "HCL"),
            ("tfvars", "HCL"),
            ("hcl", "HCL"),
            ("nomad", "HCL"),
            ("proto", "Protocol Buffers"),
            ("graphql", "GraphQL"),
            ("gql", "GraphQL"),
            ("graphqls", "GraphQL"),
            ("ps1", "PowerShell"),
            ("psm1", "PowerShell"),
            ("psd1", "PowerShell"),
        ] {
            assert_eq!(syntax(lang).map(|s| s.name.as_str()), Some(name), "{lang}");
        }
        let highlighter = Highlighter::new(theme(true));
        // Highlights `text` line by line (keeping the parser state) and returns (text, part) of every span.
        let parts = |lang: &str, text: &str| {
            let syntax = syntax(lang).unwrap();
            let mut state = (ParseState::new(syntax), HighlightState::new(&highlighter, ScopeStack::new()));
            let mut out = Vec::new();
            for line in text.split_inclusive('\n') {
                let (spans, _) = highlight_line(line, &mut state, &highlighter, false, Color32::WHITE, &mut ScopeCache::new());
                out.extend(
                    spans
                        .into_iter()
                        .map(|s| (line[s.range.start.min(line.len())..s.range.end.min(line.len())].to_string(), s.part)),
                );
            }
            out
        };
        let has = |spans: &[(String, Part)], text: &str, part: Part| spans.iter().any(|(t, p)| t.trim() == text && *p == part);

        let hcl = parts(
            "tf",
            r#"resource "aws_instance" "web" {
  name = "web-${format("%02d", 42)}"
  config = <<-CONFIG
    port = ${var.port}
    CONFIG
  script = <<SCRIPT
echo ready
SCRIPT
  enabled = true # setup
}
"#,
        );
        assert!(
            has(&hcl, "resource", Part::Keyword) && has(&hcl, "aws_instance", Part::String),
            "{hcl:?}"
        );
        assert!(has(&hcl, "name", Part::Variable) && has(&hcl, "# setup", Part::Comment), "{hcl:?}");
        assert!(has(&hcl, "format", Part::Function) && has(&hcl, "42", Part::Number), "{hcl:?}");
        assert!(
            has(&hcl, "port", Part::Variable) && has(&hcl, "echo ready", Part::String),
            "{hcl:?}"
        );
        assert!(!has(&hcl, "format", Part::String) && !has(&hcl, "42", Part::String), "{hcl:?}");

        let proto = parts(
            "proto",
            "syntax = \"proto3\";\n// Wire format\nmessage Request { string name = 1; }\nservice Greeter { rpc Greet(Request) returns (Reply); }\n",
        );
        assert!(
            has(&proto, "message", Part::Keyword) && has(&proto, "Request", Part::Type),
            "{proto:?}"
        );
        assert!(has(&proto, "string", Part::Type) && has(&proto, "Greet", Part::Type), "{proto:?}");
        assert!(has(&proto, "name", Part::Variable) && has(&proto, "1", Part::Number), "{proto:?}");
        assert!(
            has(&proto, "proto3", Part::String) && has(&proto, "// Wire format", Part::Comment),
            "{proto:?}"
        );

        let graphql = parts(
            "graphql",
            r#""""Public API
description"""
type Query { user(id: ID!): User }
# Lookup
query FindUser($id: ID!, $limit: Int = 5) {
  user(id: $id) @include(if: true) { name }
}
"#,
        );
        assert!(
            has(&graphql, "query", Part::Keyword) && has(&graphql, "Query", Part::Type),
            "{graphql:?}"
        );
        assert!(
            has(&graphql, "FindUser", Part::Function) && has(&graphql, "@include", Part::Function),
            "{graphql:?}"
        );
        assert!(
            has(&graphql, "$id", Part::Variable) && has(&graphql, "5", Part::Number),
            "{graphql:?}"
        );
        assert!(
            has(&graphql, "Public API", Part::String) && has(&graphql, "# Lookup", Part::Comment),
            "{graphql:?}"
        );

        let powershell = parts(
            "ps1",
            r#"IF ([int]$count -eq 7) {
  Write-Output -InputObject "Count: $count / $(Get-Date -Format 'yyyy')"
  $report = @"
Value: ${script:count}
"@
  $literal = @'
Leave $count alone
'@
  # Done
}
"#,
        );
        assert!(
            has(&powershell, "IF", Part::Keyword) && has(&powershell, "int", Part::Type),
            "{powershell:?}"
        );
        assert!(
            has(&powershell, "Write-Output", Part::Function) && has(&powershell, "Get-Date", Part::Function),
            "{powershell:?}"
        );
        assert!(
            has(&powershell, "-eq", Part::Operator) && has(&powershell, "-InputObject", Part::Variable),
            "{powershell:?}"
        );
        assert!(
            has(&powershell, "7", Part::Number) && has(&powershell, "# Done", Part::Comment),
            "{powershell:?}"
        );
        assert!(
            has(&powershell, "Count:", Part::String) && has(&powershell, "${script:count}", Part::Variable),
            "{powershell:?}"
        );
        assert!(
            has(&powershell, "Leave $count alone", Part::String) && has(&powershell, "$count", Part::Variable),
            "{powershell:?}"
        );
        assert!(
            !has(&powershell, "Get-Date", Part::String) && !has(&powershell, "$count", Part::String),
            "{powershell:?}"
        );
    }
}
// changed by another program
