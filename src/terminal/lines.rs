//! Splits a program's output into plain lines for a task's problem matcher.

use super::OnLine;
use alacritty_terminal::vte::{Params, Parser, Perform};

/// A longer line is cut: no compiler prints one, but a progress bar can.
const MAX_LINE: usize = 4096;

pub(super) struct Lines {
    parser: Parser,
    line: Line,
}

struct Line {
    text: String,
    /// A carriage return was printed: the next text overwrites the line (progress bars), unless
    /// it was the start of a CRLF.
    returned: bool,
    emit: OnLine,
}

impl Lines {
    pub(super) fn new(emit: OnLine) -> Self {
        Self {
            parser: Parser::new(),
            line: Line {
                text: String::new(),
                returned: false,
                emit,
            },
        }
    }

    pub(super) fn feed(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.line, bytes);
    }
}

impl Drop for Lines {
    /// The program ended: its last line may have no line break.
    fn drop(&mut self) {
        if !self.line.text.is_empty() {
            self.line.finish();
        }
    }
}

impl Line {
    fn finish(&mut self) {
        (self.emit)(self.text.trim_end());
        self.text.clear();
        self.returned = false;
    }
}

impl Perform for Line {
    fn print(&mut self, c: char) {
        if std::mem::take(&mut self.returned) {
            self.text.clear();
        }
        if self.text.len() < MAX_LINE {
            self.text.push(c);
        }
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            b'\n' => self.finish(),
            b'\r' => self.returned = true,
            b'\t' => self.print('\t'),
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, _: &[u8], _: bool, action: char) {
        match action {
            // Windows' ConPTY moves the cursor instead of printing line breaks and long blanks.
            'H' | 'f' if !self.text.is_empty() => self.finish(),
            'C' => {
                let n = params.iter().next().and_then(|p| p.first()).copied().unwrap_or(1).clamp(1, 500);
                (0..n).for_each(|_| self.print(' '));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn split(chunks: &[&str]) -> Vec<String> {
        let out = Arc::new(Mutex::new(Vec::new()));
        let sink = out.clone();
        let mut lines = Lines::new(Box::new(move |line| sink.lock().unwrap().push(line.to_owned())));
        for chunk in chunks {
            lines.feed(chunk.as_bytes());
        }
        drop(lines);
        Arc::try_unwrap(out).unwrap().into_inner().unwrap()
    }

    #[test]
    fn strips_colors_and_joins_chunks() {
        assert_eq!(
            split(&["\x1b[1m\x1b[31merr", "or\x1b[0m: é\r", "\n", "\n", "last"]),
            ["error: é", "", "last"]
        );
        assert_eq!(split(&["\x1b]0;title\x07text\n"]), ["text"]);
    }

    #[test]
    fn progress_overwrites_its_line_and_conpty_moves_end_lines() {
        assert_eq!(split(&["10%\r50%\r100%\r\nok\n"]), ["100%", "ok"]);
        assert_eq!(split(&["a.c:1\x1b[2;1Hb.c:2\x1b[3Cx"]), ["a.c:1", "b.c:2   x"]);
        assert_eq!(split(&[&"x".repeat(10_000), "\n"])[0].len(), MAX_LINE);
    }
}
