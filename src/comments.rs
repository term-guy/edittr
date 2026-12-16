//! Where the comments are in a source file, for searches that skip them. A small
//! scanner per language family (line and block comments, and the strings that can
//! contain comment markers), fast enough to run on every file of a project search.

use std::ops::Range;

struct Syntax {
    /// Line comments, e.g. `//` or `#`.
    line: &'static [&'static str],
    /// Block comments (start, end), e.g. `/*` `*/`.
    block: &'static [(&'static str, &'static str)],
    /// Block comments nest (Rust, Swift, Kotlin, Scala, Haskell).
    nested: bool,
    /// String delimiters, longest first (`"""` before `"`); backslash escapes inside.
    strings: &'static [&'static str],
    /// Delimiters whose strings may span lines (others end at the line's end).
    multiline: &'static [&'static str],
    /// A line comment starts only at the start of a line or after whitespace (shell: `$#`, `${#a}`).
    after_space: bool,
    /// `'` is a char literal only when it closes right away (Rust lifetimes, `'a`).
    short_quote: bool,
}

const fn syntax(line: &'static [&'static str], block: &'static [(&'static str, &'static str)]) -> Syntax {
    Syntax {
        line,
        block,
        nested: false,
        strings: &["\"", "'"],
        multiline: &[],
        after_space: false,
        short_quote: false,
    }
}

const C_BLOCK: &[(&str, &str)] = &[("/*", "*/")];
const C: Syntax = syntax(&["//"], C_BLOCK);
const JS: Syntax = Syntax {
    strings: &["\"", "'", "`"],
    multiline: &["`"],
    ..C
};
const NESTED_C: Syntax = Syntax {
    strings: &["\"\"\"", "\"", "'"],
    multiline: &["\"\"\""],
    nested: true,
    ..C
};
const RUST: Syntax = Syntax {
    strings: &["\"", "'"],
    multiline: &["\""],
    nested: true,
    short_quote: true,
    ..C
};
const CSS: Syntax = syntax(&[], C_BLOCK);
const SCSS: Syntax = syntax(&["//"], C_BLOCK);
const PYTHON: Syntax = Syntax {
    strings: &["\"\"\"", "'''", "\"", "'"],
    multiline: &["\"\"\"", "'''"],
    ..syntax(&["#"], &[])
};
const SHELL: Syntax = Syntax {
    multiline: &["\"", "'"],
    after_space: true,
    ..syntax(&["#"], &[])
};
const HASH: Syntax = syntax(&["#"], &[]);
const INI: Syntax = syntax(&["#", ";"], &[]);
const RUBY: Syntax = syntax(&["#"], &[("=begin", "=end")]);
const SQL: Syntax = syntax(&["--"], C_BLOCK);
const LUA: Syntax = Syntax {
    strings: &["[[", "\"", "'"],
    multiline: &["[["],
    ..syntax(&["--"], &[("--[[", "]]")])
};
const HASKELL: Syntax = Syntax {
    nested: true,
    strings: &["\""],
    ..syntax(&["--"], &[("{-", "-}")])
};
const MARKUP: Syntax = Syntax {
    strings: &[],
    ..syntax(&[], &[("<!--", "-->")])
};
const LISP: Syntax = Syntax {
    strings: &["\""],
    ..syntax(&[";"], &[])
};
const ASM: Syntax = syntax(&[";", "//"], C_BLOCK);
const PERCENT: Syntax = syntax(&["%"], &[]);

fn syntax_of(lang: &str) -> Option<&'static Syntax> {
    Some(match lang.to_ascii_lowercase().as_str() {
        "c" | "h" | "cc" | "cpp" | "cxx" | "c++" | "hh" | "hpp" | "hxx" | "h++" | "inl" | "ipp" | "tpp" | "ino" | "cu" | "cuh" | "m"
        | "mm" | "cs" | "java" | "php" | "dart" | "proto" | "glsl" | "vert" | "frag" | "hlsl" | "d" | "sol" | "zig" | "v" | "sv" | "vh"
        | "jsonc" | "json5" | "groovy" | "gradle" | "c3" | "odin" | "hx" | "fx" | "dts" | "dtsi" | "can" | "cin" => &C,
        "js" | "mjs" | "cjs" | "jsx" | "ts" | "mts" | "cts" | "tsx" | "go" | "vue" | "svelte" => &JS,
        "swift" | "kt" | "kts" | "scala" | "sc" => &NESTED_C,
        "rs" => &RUST,
        "css" => &CSS,
        "scss" | "sass" | "less" => &SCSS,
        "py" | "pyw" | "pyi" | "pyx" | "pxd" | "gd" | "bzl" | "star" | "sconstruct" | "sconscript" => &PYTHON,
        "sh" | "bash" | "zsh" | "fish" | "ksh" | "bashrc" | "zshrc" | "profile" | "bash_profile" => &SHELL,
        "rb" | "rake" | "gemspec" | "rakefile" | "gemfile" => &RUBY,
        "yaml" | "yml" | "toml" | "cmake" | "cmakelists.txt" | "mk" | "mak" | "makefile" | "gnumakefile" | "r" | "pl" | "pm"
        | "dockerfile" | "containerfile" | "ps1" | "psm1" | "nim" | "jl" | "tcl" | "gitignore" | "gitattributes" | "dockerignore"
        | "editorconfig" | "properties" | "conf" | "cfg" | "env" | "awk" | "nix" | "ex" | "exs" | "cr" | "coffee" | "kconfig"
        | "meson.build" | "build" | "gn" | "gni" | "tf" | "hcl" => &HASH,
        "ini" | "inf" | "reg" | "desktop" => &INI,
        "sql" | "psql" | "mysql" | "pgsql" => &SQL,
        "lua" => &LUA,
        "hs" | "lhs" | "elm" | "purs" => &HASKELL,
        "html" | "htm" | "xhtml" | "xml" | "svg" | "plist" | "xaml" | "csproj" | "vcxproj" | "props" | "targets" | "md" | "markdown" => {
            &MARKUP
        }
        "lisp" | "lsp" | "cl" | "el" | "clj" | "cljs" | "cljc" | "edn" | "scm" | "ss" | "rkt" | "fnl" => &LISP,
        "asm" | "s" | "nasm" | "inc" => &ASM,
        "tex" | "sty" | "cls" | "bib" | "erl" | "hrl" | "matlab" | "pro" => &PERCENT,
        _ => return None,
    })
}

/// Byte ranges of the comments in `text`, in order, for a file of language `lang`
/// (its extension, or its name when it has none). Empty for unknown languages.
pub fn ranges(text: &str, lang: &str) -> Vec<Range<usize>> {
    match syntax_of(lang) {
        Some(syntax) => scan(text, syntax),
        None => Vec::new(),
    }
}

/// Whether byte `pos` is inside one of `ranges` (sorted, as from [`ranges`]).
pub fn contains(ranges: &[Range<usize>], pos: usize) -> bool {
    let i = ranges.partition_point(|r| r.end <= pos);
    ranges.get(i).is_some_and(|r| r.start <= pos)
}

fn scan(text: &str, sx: &Syntax) -> Vec<Range<usize>> {
    let b = text.as_bytes();
    let at = |i: usize, token: &str| b[i..].starts_with(token.as_bytes());
    let mut out = Vec::new();
    let mut i = 0;
    'outer: while i < b.len() {
        let c = b[i];
        if c.is_ascii_alphanumeric() || c == b' ' || c == b'\t' || c == b'\n' || c >= 0x80 {
            i += 1;
            continue;
        }
        for &(open, close) in sx.block {
            if at(i, open) {
                let start = i;
                i += open.len();
                let mut depth = 1;
                while i < b.len() {
                    if at(i, close) {
                        i += close.len();
                        depth -= 1;
                        if depth == 0 || !sx.nested {
                            break;
                        }
                    } else if sx.nested && at(i, open) {
                        i += open.len();
                        depth += 1;
                    } else {
                        i += 1;
                    }
                }
                out.push(start..i.min(b.len()));
                continue 'outer;
            }
        }
        for &token in sx.line {
            if at(i, token) && (!sx.after_space || i == 0 || b[i - 1].is_ascii_whitespace()) {
                let end = memchr_newline(b, i);
                out.push(i..end);
                i = end;
                continue 'outer;
            }
        }
        for &quote in sx.strings {
            if at(i, quote) {
                if quote == "'" && sx.short_quote && !is_char_literal(&b[i..]) {
                    break;
                }
                let multiline = sx.multiline.contains(&quote);
                i += quote.len();
                // Lua long strings close with "]]"; every other delimiter closes itself.
                let close = if quote == "[[" { "]]" } else { quote };
                while i < b.len() {
                    if b[i] == b'\\' && close != "]]" {
                        i += 2;
                    } else if at(i, close) {
                        i += close.len();
                        break;
                    } else if b[i] == b'\n' && !multiline {
                        break;
                    } else {
                        i += 1;
                    }
                }
                continue 'outer;
            }
        }
        i += 1;
    }
    out
}

fn memchr_newline(b: &[u8], from: usize) -> usize {
    b[from..].iter().position(|&c| c == b'\n').map_or(b.len(), |p| from + p)
}

/// `'x'`, `'\n'`, `'\u{1F600}'`, `'é'`: a char literal rather than a lifetime or label.
fn is_char_literal(s: &[u8]) -> bool {
    match s.get(1) {
        Some(b'\\') => s.iter().skip(2).take(10).any(|&c| c == b'\''),
        Some(&c) if c != b'\'' && c != b'\n' => {
            let len = match c {
                0xF0.. => 4,
                0xE0.. => 3,
                0xC0.. => 2,
                _ => 1,
            };
            s.get(1 + len) == Some(&b'\'')
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comments<'a>(text: &'a str, lang: &str) -> Vec<&'a str> {
        ranges(text, lang).into_iter().map(|r| &text[r]).collect()
    }

    #[test]
    fn c_line_and_block_comments() {
        let text = "int a; // one\nchar *s = \"// not\"; /* two\nlines */ int b; /* three */\n";
        assert_eq!(comments(text, "c"), ["// one", "/* two\nlines */", "/* three */"]);
        assert!(contains(&ranges(text, "c"), text.find("lines").unwrap()));
        assert!(!contains(&ranges(text, "c"), text.find("int b").unwrap()));
        // Unclosed block comment: to the end.
        assert_eq!(comments("a /* open\nb", "h"), ["/* open\nb"]);
        assert_eq!(comments("char c = '\"'; // x", "c"), ["// x"]);
        assert_eq!(comments("s = \"a\\\"//b\"; //c", "cpp"), ["//c"]);
    }

    #[test]
    fn python_hash_and_strings() {
        let text = "x = '#no' # yes\n\"\"\"doc # no\n\"\"\" # end\n";
        assert_eq!(comments(text, "py"), ["# yes", "# end"]);
    }

    #[test]
    fn shell_hash_needs_a_word_start() {
        assert_eq!(comments("echo $# ${#a} x#y # real\n#top", "sh"), ["# real", "#top"]);
    }

    #[test]
    fn rust_lifetimes_and_nested_blocks() {
        let text = "fn f<'a>(x: &'a str) -> char { '/' } // c\n/* a /* b */ still */ code";
        assert_eq!(comments(text, "rs"), ["// c", "/* a /* b */ still */"]);
    }

    #[test]
    fn unknown_language_has_none() {
        assert!(ranges("// x", "txt").is_empty());
        assert!(!ranges("# x", "Makefile").is_empty());
    }
}
