//! Windows-style Alt codes: hold Alt, type a number on the numeric keypad, release Alt, and
//! the character is typed (Alt+126 is `~`, Alt+0233 is `é`). Windows sends that character when
//! Alt is released, and egui only accepts text from key presses, so it is rebuilt here from the
//! digit key presses and handed to egui as text: it works in every text field and the editor.
//! Not on macOS, where Option+digit types its own characters.

use eframe::egui::{Event, Key, RawInput};

/// Code page 437 (the DOS characters Windows uses for Alt codes without a leading zero), for 1–31.
const CP437_LOW: &str = "☺☻♥♦♣♠•◘○◙♂♀♪♫☼►◄↕‼¶§▬↨↑↓→←∟↔▲▼";
/// Code page 437 for 128–255.
const CP437_HIGH: &str =
    "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";
/// Windows-1252 (Alt codes with a leading zero) for 128–159; `\0` where it has no character.
const CP1252_HIGH: &str = "€\0‚ƒ„…†‡ˆ‰Š‹Œ\0Ž\0\0‘’“”•–—˜™š›œ\0žŸ";

/// The character for the Alt code `digits` (as typed, a leading zero picks Windows-1252).
pub fn decode(digits: &str) -> Option<char> {
    let value = digits.parse::<u32>().ok()? % 256;
    let ansi = digits.starts_with('0');
    match value {
        0 => None,
        1..=31 if ansi => None,
        1..=31 => CP437_LOW.chars().nth(value as usize - 1),
        127 if !ansi => Some('⌂'),
        127 => None,
        32..=126 => char::from_u32(value),
        128..=159 if ansi => CP1252_HIGH.chars().nth(value as usize - 128).filter(|c| *c != '\0'),
        _ if ansi => char::from_u32(value),
        _ => CP437_HIGH.chars().nth(value as usize - 128),
    }
}

#[derive(Default)]
pub struct AltCode {
    digits: String,
}

fn digit(key: Key) -> Option<char> {
    let n = match key {
        Key::Num0 => 0,
        Key::Num1 => 1,
        Key::Num2 => 2,
        Key::Num3 => 3,
        Key::Num4 => 4,
        Key::Num5 => 5,
        Key::Num6 => 6,
        Key::Num7 => 7,
        Key::Num8 => 8,
        Key::Num9 => 9,
        _ => return None,
    };
    char::from_digit(n, 10)
}

impl AltCode {
    /// Collect Alt+digit presses (taking them out of the input) and type the character when Alt
    /// is released.
    pub fn filter(&mut self, raw: &mut RawInput) {
        if !cfg!(target_os = "macos") {
            self.collect(raw);
        }
    }

    fn collect(&mut self, raw: &mut RawInput) {
        let mut drop_text = false;
        let mut out = Vec::with_capacity(raw.events.len());
        for event in std::mem::take(&mut raw.events) {
            match &event {
                Event::ModifiersChanged(modifiers) => {
                    if !modifiers.alt
                        && !self.digits.is_empty()
                        && let Some(c) = decode(&std::mem::take(&mut self.digits))
                    {
                        out.push(event);
                        out.push(Event::Text(c.to_string()));
                        continue;
                    }
                }
                Event::WindowFocused(false) => {
                    self.digits.clear();
                }
                Event::Key {
                    key,
                    physical_key,
                    pressed,
                    modifiers,
                    ..
                } if modifiers.alt && !modifiers.ctrl && !modifiers.shift && !modifiers.command => {
                    // The keypad digits with Num Lock off arrive as End, Down, …: the physical key
                    // still says which digit.
                    if let Some(d) = physical_key.and_then(digit).or_else(|| digit(*key)) {
                        if *pressed && self.digits.len() < 6 {
                            self.digits.push(d);
                        }
                        drop_text = true;
                        continue;
                    }
                    self.digits.clear();
                }
                // The digit itself, if the platform also sends it as text.
                Event::Text(text) if drop_text && text.chars().all(|c| c.is_ascii_digit()) => continue,
                _ => {}
            }
            out.push(event);
        }
        raw.events = out;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_have_every_character() {
        assert_eq!(CP437_LOW.chars().count(), 31);
        assert_eq!(CP437_HIGH.chars().count(), 128);
        assert_eq!(CP1252_HIGH.chars().count(), 32);
    }

    #[test]
    fn decodes_like_windows() {
        assert_eq!(decode("126"), Some('~'));
        assert_eq!(decode("65"), Some('A'));
        assert_eq!(decode("1"), Some('☺'));
        assert_eq!(decode("130"), Some('é'));
        assert_eq!(decode("0233"), Some('é'));
        assert_eq!(decode("0128"), Some('€'));
        assert_eq!(decode("0169"), Some('©'));
        assert_eq!(decode("164"), Some('ñ'));
        assert_eq!(decode("382"), Some('~'), "Windows wraps codes past 255");
        assert_eq!(decode("0"), None);
        assert_eq!(decode("0129"), None);
    }

    #[test]
    fn alt_digits_type_the_character_when_alt_is_released() {
        use eframe::egui::Modifiers;
        let mut alt_code = AltCode::default();
        let key = |key, pressed| Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers: Modifiers::ALT,
        };
        let mut frame = |events: Vec<Event>| {
            let mut raw = RawInput {
                events,
                ..Default::default()
            };
            alt_code.collect(&mut raw);
            raw.events
        };
        let alt = |down: bool| Event::ModifiersChanged(if down { Modifiers::ALT } else { Modifiers::NONE });
        assert_eq!(frame(vec![alt(true)]).len(), 1);
        assert!(frame(vec![key(Key::Num1, true), Event::Text("1".into()), key(Key::Num1, false)]).is_empty());
        // Num Lock off: the keypad 2 is a Down arrow, the physical key is still 2.
        let down = Event::Key {
            key: Key::ArrowDown,
            physical_key: Some(Key::Num2),
            pressed: true,
            repeat: false,
            modifiers: Modifiers::ALT,
        };
        assert!(frame(vec![down]).is_empty());
        assert!(frame(vec![key(Key::Num6, true)]).is_empty());
        assert!(matches!(frame(vec![alt(false)]).as_slice(), [Event::ModifiersChanged(_), Event::Text(t)] if t == "~"));
        // Other Alt shortcuts pass through, and Alt alone types nothing.
        assert_eq!(frame(vec![alt(true), key(Key::F, true)]).len(), 2);
        assert_eq!(frame(vec![alt(false)]).len(), 1);
    }
}
