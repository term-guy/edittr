//! Keys as the byte sequences terminal programs expect (xterm's).

use eframe::egui::{Key, Modifiers};

/// The bytes for a pressed key, or `None` when its text arrives as a separate event
/// (letters, digits, ...) or the key means nothing to a terminal.
pub(crate) fn encode(key: Key, m: Modifiers, app_cursor: bool, mac: bool) -> Option<Vec<u8>> {
    if mac && m.command {
        // What Terminal and iTerm send for the editing keys every Mac text field has.
        return match key {
            Key::ArrowLeft => Some(b"\x01".to_vec()),
            Key::ArrowRight => Some(b"\x05".to_vec()),
            Key::Backspace => Some(b"\x15".to_vec()),
            _ => None,
        };
    }
    if mac && m.alt && !m.ctrl && !m.shift {
        match key {
            Key::ArrowLeft => return Some(b"\x1bb".to_vec()),
            Key::ArrowRight => return Some(b"\x1bf".to_vec()),
            _ => {}
        }
    }
    let modifier = 1 + u8::from(m.shift) + 2 * u8::from(m.alt) + 4 * u8::from(m.ctrl);
    // Keys of the form ESC [ <letter>, with the modifiers in between when there are any.
    let letter = |c: char, app: bool| {
        if modifier > 1 {
            format!("\x1b[1;{modifier}{c}")
        } else if app {
            format!("\x1bO{c}")
        } else {
            format!("\x1b[{c}")
        }
    };
    let tilde = |n: u8| {
        if modifier > 1 {
            format!("\x1b[{n};{modifier}~")
        } else {
            format!("\x1b[{n}~")
        }
    };
    let with_alt = |s: &str| if m.alt { format!("\x1b{s}") } else { s.to_owned() };
    let text = match key {
        Key::ArrowUp => letter('A', app_cursor),
        Key::ArrowDown => letter('B', app_cursor),
        Key::ArrowRight => letter('C', app_cursor),
        Key::ArrowLeft => letter('D', app_cursor),
        Key::Home => letter('H', app_cursor),
        Key::End => letter('F', app_cursor),
        Key::Insert => tilde(2),
        Key::Delete => tilde(3),
        Key::PageUp => tilde(5),
        Key::PageDown => tilde(6),
        Key::F1 => letter('P', true),
        Key::F2 => letter('Q', true),
        Key::F3 => letter('R', true),
        Key::F4 => letter('S', true),
        Key::F5 => tilde(15),
        Key::F6 => tilde(17),
        Key::F7 => tilde(18),
        Key::F8 => tilde(19),
        Key::F9 => tilde(20),
        Key::F10 => tilde(21),
        Key::F11 => tilde(23),
        Key::F12 => tilde(24),
        Key::Enter => with_alt("\r"),
        Key::Escape => with_alt("\x1b"),
        Key::Backspace => with_alt(if m.ctrl { "\x08" } else { "\x7f" }),
        Key::Tab if m.shift => "\x1b[Z".to_owned(),
        Key::Tab => with_alt("\t"),
        _ if m.ctrl => {
            let code = match key {
                Key::Space => 0,
                Key::OpenBracket => 0x1b,
                Key::Backslash => 0x1c,
                Key::CloseBracket => 0x1d,
                Key::Slash | Key::Minus => 0x1f,
                _ => match key.name().as_bytes() {
                    [c @ b'A'..=b'Z'] => c & 0x1f,
                    _ => return None,
                },
            };
            with_alt(&char::from(code).to_string())
        }
        _ => return None,
    };
    Some(text.into_bytes())
}

/// Pasted text: line breaks are Enter, and a program that asked for it gets the paste marked,
/// so a shell doesn't run the lines right away.
pub(crate) fn paste(text: &str, bracketed: bool) -> Vec<u8> {
    let text = text.replace("\r\n", "\n").replace('\n', "\r");
    if bracketed {
        // Text that holds the end mark itself could otherwise type commands.
        format!("\x1b[200~{}\x1b[201~", text.replace('\x1b', "")).into_bytes()
    } else {
        text.into_bytes()
    }
}

/// A mouse report. `button`: 0-2 left, middle, right; 3 none; 64 / 65 wheel; +32 while moving.
/// `col` and `row` count from 0.
pub(crate) fn mouse(button: u8, col: usize, row: usize, pressed: bool, m: Modifiers, sgr: bool) -> Option<Vec<u8>> {
    let button = button + 4 * u8::from(m.shift) + 8 * u8::from(m.alt) + 16 * u8::from(m.ctrl);
    if sgr {
        let end = if pressed { 'M' } else { 'm' };
        return Some(format!("\x1b[<{button};{};{}{end}", col + 1, row + 1).into_bytes());
    }
    // The old form has one byte per coordinate, and only says that some button was released.
    let button = if pressed { button } else { button | 3 };
    let at = |n: usize| u8::try_from(n + 33).ok();
    Some(vec![0x1b, b'[', b'M', 32 + button, at(col)?, at(row)?])
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Modifiers = Modifiers::NONE;

    fn key(key: Key, m: Modifiers) -> Option<String> {
        encode(key, m, false, false).map(|b| String::from_utf8(b).unwrap())
    }

    #[test]
    fn special_keys_and_modifiers() {
        assert_eq!(key(Key::ArrowUp, NONE).unwrap(), "\x1b[A");
        assert_eq!(encode(Key::ArrowUp, NONE, true, false).unwrap(), b"\x1bOA");
        assert_eq!(key(Key::ArrowLeft, Modifiers::CTRL).unwrap(), "\x1b[1;5D");
        assert_eq!(key(Key::Delete, Modifiers::SHIFT).unwrap(), "\x1b[3;2~");
        assert_eq!(key(Key::F1, NONE).unwrap(), "\x1bOP");
        assert_eq!(key(Key::F5, NONE).unwrap(), "\x1b[15~");
        assert_eq!(key(Key::Tab, Modifiers::SHIFT).unwrap(), "\x1b[Z");
        assert_eq!(key(Key::Backspace, Modifiers::ALT).unwrap(), "\x1b\x7f");
        // Typed text comes as its own event.
        assert_eq!(key(Key::A, NONE), None);
        assert_eq!(key(Key::Space, NONE), None);
    }

    #[test]
    fn control_characters() {
        assert_eq!(key(Key::C, Modifiers::CTRL).unwrap(), "\x03");
        assert_eq!(key(Key::Z, Modifiers::CTRL).unwrap(), "\x1a");
        assert_eq!(key(Key::Space, Modifiers::CTRL).unwrap(), "\0");
        assert_eq!(key(Key::OpenBracket, Modifiers::CTRL).unwrap(), "\x1b");
        assert_eq!(key(Key::Num5, Modifiers::CTRL), None);
    }

    #[test]
    fn mac_editing_keys() {
        let mac = |key, m| encode(key, m, false, true);
        assert_eq!(mac(Key::ArrowLeft, Modifiers::ALT).unwrap(), b"\x1bb");
        assert_eq!(mac(Key::ArrowLeft, Modifiers::COMMAND).unwrap(), b"\x01");
        assert_eq!(mac(Key::C, Modifiers::CTRL).unwrap(), b"\x03");
        assert_eq!(mac(Key::S, Modifiers::COMMAND), None);
    }

    #[test]
    fn pastes_are_marked_and_cannot_end_early() {
        assert_eq!(paste("a\r\nb\n", false), b"a\rb\r");
        assert_eq!(paste("x\x1b[201~rm", true), b"\x1b[200~x[201~rm\x1b[201~");
    }

    #[test]
    fn mouse_reports() {
        assert_eq!(mouse(0, 4, 9, true, NONE, true).unwrap(), b"\x1b[<0;5;10M");
        assert_eq!(mouse(0, 4, 9, false, NONE, true).unwrap(), b"\x1b[<0;5;10m");
        assert_eq!(mouse(64, 0, 0, true, NONE, false).unwrap(), [0x1b, b'[', b'M', 96, 33, 33]);
        // Too far right for the old form.
        assert_eq!(mouse(0, 300, 0, true, NONE, false), None);
    }
}
