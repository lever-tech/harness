//! Byte-fed legacy/kitty keys and atomic bracketed paste, adapted from tui/input.rs.
use crate::Input;
use lh_front::keys::{Code, Key, Mouse, MouseKind};

pub(crate) const PASTE_LIMIT: usize = 1024 * 1024;
const PASTE_END: &[u8] = b"\x1b[201~";
const SEQUENCE_LIMIT: usize = 64;

#[derive(Default)]
pub(crate) struct Decoder {
    bytes: Vec<u8>,
    pasting: bool,
    /// The current paste went over the limit.
    dropping: bool,
    /// The bytes of the current paste already searched for its end mark, so a large paste
    /// arriving in pieces is searched once, not once a piece.
    searched: usize,
    discarding_sequence: bool,
}
enum Step {
    Key(Key, usize),
    /// A focus report consumes a whole sequence, never an editor key.
    Focused(bool, usize),
    /// A primary press or wheel step consumes its whole report.
    Mouse(Mouse, usize),
    PasteStart(usize),
    Skip(usize),
    More,
}
impl Decoder {
    pub(crate) fn push(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
    }
    pub(crate) fn waiting(&self) -> bool {
        !self.pasting && self.bytes.first() == Some(&0x1b)
    }
    /// Returns the next whole input. With `end`, no more bytes are coming soon: a lone Esc is the
    /// Esc key, and an unfinished sequence is dropped.
    pub(crate) fn next(&mut self, end: bool) -> Option<Input> {
        loop {
            if self.pasting {
                if let Some(input) = self.paste() {
                    return Some(input);
                }
                if self.pasting {
                    return None;
                }
                continue;
            }
            if self.bytes.is_empty() {
                return None;
            }
            if self.discarding_sequence {
                let last = self.bytes.iter().position(|b| (0x40..0x7f).contains(b));
                let used = last.map_or(self.bytes.len(), |at| at + 1);
                self.bytes.drain(..used);
                self.discarding_sequence = last.is_none();
                continue;
            }
            if self.bytes.starts_with(b"\x1b[")
                && self.bytes.len() >= SEQUENCE_LIMIT
                && self.bytes[2..].iter().all(|b| (0x20..0x40).contains(b))
            {
                self.bytes.clear();
                self.discarding_sequence = true;
                return None;
            }
            let (input, used) = match step(&self.bytes, end) {
                Step::Key(key, used) => (Some(Input::Key(key)), used),
                Step::Mouse(mouse, used) => (Some(Input::Mouse(mouse)), used),
                Step::Focused(focused, used) => (Some(Input::Focused(focused)), used),
                Step::PasteStart(used) => {
                    self.pasting = true;
                    (None, used)
                }
                Step::Skip(used) => (None, used),
                Step::More if end => (None, self.bytes.len()),
                Step::More => return None,
            };
            self.bytes.drain(..used);
            if input.is_some() {
                return input;
            }
        }
    }
    /// Returns the pasted text once its end mark arrives. Past the limit, the bytes go as they
    /// come, all but a possible start of the end mark.
    fn paste(&mut self) -> Option<Input> {
        // A mark may start in the last bytes searched.
        let from = self.searched.saturating_sub(PASTE_END.len() - 1);
        let Some(at) = find(&self.bytes[from..], PASTE_END).map(|at| from + at) else {
            // Trailing bytes may start the end mark or be payload; defer counting them until more
            // arrives.
            let pending = (1..PASTE_END.len())
                .rev()
                .find(|&len| self.bytes.ends_with(&PASTE_END[..len]))
                .unwrap_or(0);
            if self.dropping || self.bytes.len() - pending > PASTE_LIMIT {
                self.dropping = true;
                let discard = self.bytes.len().saturating_sub(PASTE_END.len() - 1);
                self.bytes.drain(..discard);
            }
            debug_assert!(self.bytes.len() < PASTE_LIMIT + PASTE_END.len());
            self.searched = self.bytes.len();
            return None;
        };
        self.searched = 0;
        self.pasting = false;
        let text = (!std::mem::take(&mut self.dropping) && at <= PASTE_LIMIT)
            .then(|| String::from_utf8_lossy(&self.bytes[..at]).into_owned());
        self.bytes.drain(..at + PASTE_END.len());
        text.map(Input::Paste)
    }
}

fn step(bytes: &[u8], end: bool) -> Step {
    let key = |code| Step::Key(Key::new(code), 1);
    match bytes[0] {
        0x1b => escape(bytes, end),
        b'\r' => key(Code::Enter),
        b'\t' => key(Code::Tab),
        0x7f | 0x08 => key(Code::Backspace),
        b'\n' => Step::Key(Key::control('j'), 1),
        c @ 0x01..=0x1a => Step::Key(Key::control(char::from(c - 1 + b'a')), 1),
        // Ctrl+_ is the one control byte above the letters that the editor
        // reads as itself: the draft's undo where Ctrl+Z suspends.
        0x1f => Step::Key(Key::control('_'), 1),
        0x00 | 0x1c..=0x1e => key(Code::Other),
        first => {
            let length = match first {
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf4 => 4,
                0x80.. => return Step::Skip(1),
                _ => 1,
            };
            if bytes.len() < length {
                return Step::More;
            }
            match std::str::from_utf8(&bytes[..length])
                .ok()
                .and_then(|s| s.chars().next())
            {
                Some(ch) => Step::Key(
                    Key {
                        shift: ch.is_uppercase(),
                        ..Key::new(Code::Char(ch))
                    },
                    length,
                ),
                None => Step::Skip(1),
            }
        }
    }
}
fn escape(bytes: &[u8], end: bool) -> Step {
    match bytes.get(1) {
        None if end => Step::Key(Key::new(Code::Esc), 1),
        None => Step::More,
        Some(b'[') => csi(bytes, end),
        Some(b'O') => match bytes.get(2) {
            None if !end => Step::More,
            None => Step::Key(
                Key {
                    alt: true,
                    ..Key::new(Code::Char('O'))
                },
                2,
            ),
            Some(&last) => match arrow(last) {
                Some(code) => Step::Key(Key::new(code), 3),
                None if (b'P'..=b'S').contains(&last) => Step::Key(Key::new(Code::Other), 3),
                None => Step::Skip(3),
            },
        },
        // Two in a row are two presses of Esc.
        Some(0x1b) => Step::Key(Key::new(Code::Esc), 1),
        // Esc before a key is Alt with that key.
        Some(_) => match step(&bytes[1..], end) {
            Step::Key(key, used) => Step::Key(Key { alt: true, ..key }, used + 1),
            Step::More => Step::More,
            _ => Step::Skip(1),
        },
    }
}
fn csi(bytes: &[u8], end: bool) -> Step {
    let Some(at) = bytes[2..].iter().position(|b| !(0x20..0x40).contains(b)) else {
        return match end || bytes.len() > SEQUENCE_LIMIT {
            true => Step::Skip(bytes.len()),
            false => Step::More,
        };
    };
    let last = bytes[2 + at];
    let used = 3 + at;
    if !(0x40..0x7f).contains(&last) {
        return Step::Skip(used - 1);
    }
    let text = std::str::from_utf8(&bytes[2..2 + at]).unwrap_or_default();
    if used > SEQUENCE_LIMIT {
        return Step::Skip(used);
    }
    if let Some(report) = text.strip_prefix('<') {
        // `M` ends a press or a motion and `m` a release: the same report,
        // one bit apart.
        let released = match last {
            b'M' => false,
            b'm' => true,
            _ => return Step::Skip(used),
        };
        let fields = report.split(';').map(|field| {
            if field.is_empty() || !field.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            field.parse::<u16>().ok()
        });
        let Some(fields) = fields.collect::<Option<Vec<_>>>() else {
            return Step::Skip(used);
        };
        let [button, column, row] = fields.as_slice() else {
            return Step::Skip(used);
        };
        let Some(kind) = mouse(*button, released) else {
            return Step::Skip(used);
        };
        if *column == 0 || *row == 0 {
            return Step::Skip(used);
        }

        return Step::Mouse(
            Mouse {
                kind,
                column: column - 1,
                row: row - 1,
            },
            used,
        );
    }
    let mut parameters = text.split(';');
    let first_part = parameters.next().unwrap_or_default();
    let mut codes = first_part.split(':');
    let first = codes.next().and_then(|code| code.parse::<u32>().ok());
    // Kitty's first alternate is the shifted character, not the base-layout key.
    let shifted = codes.next().and_then(|code| code.parse::<u32>().ok());
    let mod_part = parameters.next();
    let mut modifier_parts = mod_part.unwrap_or_default().split(':');
    let modifiers = modifier_parts
        .next()
        .and_then(|number| number.parse::<u32>().ok())
        .unwrap_or(1);
    // Kitty's event type rides on the modifiers: 1 a press, 2 a repeat, 3 a
    // release. A terminal that reports no event types sends presses only.
    let event = modifier_parts
        .next()
        .and_then(|number| number.parse::<u32>().ok());
    // A key that came up is what the press already said: it never reaches an
    // editor or a binding of its own.
    if event == Some(3) {
        return Step::Skip(used);
    }
    let third_part = parameters.next();
    let extra = parameters.next().is_some();
    let decoded = Key {
        repeat: event == Some(2),
        ..Key::new(Code::Other).with(modifiers)
    };
    let key = |code| Step::Key(Key { code, ..decoded }, used);
    if let Some(code) = arrow(last) {
        return key(code);
    }
    match (last, first) {
        (b'I', _) if text.is_empty() => Step::Focused(true, used),
        (b'O', _) if text.is_empty() => Step::Focused(false, used),
        (b'~', Some(200)) if text == "200" => Step::PasteStart(used),
        (b'~', Some(5)) => key(Code::PageUp),
        (b'~', Some(6)) => key(Code::PageDown),
        (b'~', Some(1 | 7)) => key(Code::Home),
        (b'~', Some(4 | 8)) => key(Code::End),
        (b'~', Some(3)) => key(Code::Delete),
        (b'~', Some(201)) => Step::Skip(used),
        // xterm modifyOtherKeys: `CSI 27 ; MOD ; CODE ~`.
        (b'~', Some(27))
            if let Some(code) = modify_other_keys(first_part, mod_part, third_part, extra) =>
        {
            key(keycode(code, decoded, None))
        }
        (b'Z', _) => Step::Key(
            Key {
                shift: true,
                ..Key::new(Code::Tab)
            },
            used,
        ),
        (b'~', _) => key(Code::Other),
        (b'u', Some(code)) => key(keycode(code, decoded, shifted)),
        _ => Step::Skip(used),
    }
}

/// Parses a strictly ASCII-digit unsigned 32-bit integer (no `+` sign or subparameters).
fn ascii_u32(part: &str) -> Option<u32> {
    (!part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| part.parse::<u32>().ok())
        .flatten()
}

/// Validates an xterm `modifyOtherKeys` (`CSI 27 ; MOD ; CODE ~`) parameter tuple
/// and returns its Unicode code point when well-formed.
fn modify_other_keys(
    first: &str,
    mods: Option<&str>,
    third: Option<&str>,
    extra: bool,
) -> Option<u32> {
    if first != "27" || extra {
        return None;
    }

    let mods = mods?;
    if !mods.is_empty() && ascii_u32(mods).is_none() {
        return None;
    }

    ascii_u32(third?)
}

/// What one SGR report says happened, from its button number and its final
/// byte: the primary button's press, drag and release, and the wheel.
///
/// The person's modifiers are masked, so a Shift-drag is the drag it is. A
/// middle, right or extra button, a wheel turned sideways, and a release of
/// nothing are not events this UI draws, and decode to none.
fn mouse(button: u16, released: bool) -> Option<MouseKind> {
    /// Shift, Alt and Ctrl: what the person held, not what happened.
    const MODIFIERS: u16 = 4 | 8 | 16;
    /// The button is held and the pointer moved.
    const MOTION: u16 = 32;
    /// The wheel, with its direction in the low bit: 64 up, 65 down.
    const WHEEL: u16 = 64;
    const WHEEL_DOWN: u16 = WHEEL | 1;

    if button & !(0b11 | MODIFIERS | MOTION | WHEEL) != 0 {
        return None;
    }
    match (button & !MODIFIERS, released) {
        (0, false) => Some(MouseKind::Press),
        (MOTION, false) => Some(MouseKind::Drag),
        (0, true) => Some(MouseKind::Release),
        (WHEEL, false) => Some(MouseKind::WheelUp),
        (WHEEL_DOWN, false) => Some(MouseKind::WheelDown),
        _ => None,
    }
}

/// Maps a kitty or xterm `modifyOtherKeys` code point to a key code.
fn keycode(code: u32, decoded: Key, shifted: Option<u32>) -> Code {
    match code {
        13 => Code::Enter,
        9 => Code::Tab,
        8 | 127 => Code::Backspace,
        27 => Code::Esc,
        // The kitty functional keys, whose numbers run up to the keypad block.
        57344 => Code::Esc,
        57345 => Code::Enter,
        57346 => Code::Tab,
        57347 => Code::Backspace,
        // 57348 is Insert, which no `Code` names.
        57349 => Code::Delete,
        57350 => Code::Left,
        57351 => Code::Right,
        57352 => Code::Up,
        57353 => Code::Down,
        57354 => Code::PageUp,
        57355 => Code::PageDown,
        57356 => Code::Home,
        57357 => Code::End,
        57399..=57408 => Code::Char(char::from_u32(b'0' as u32 + code - 57399).unwrap()),
        57409 => Code::Char('.'),
        57410 => Code::Char('/'),
        57411 => Code::Char('*'),
        57412 => Code::Char('-'),
        57413 => Code::Char('+'),
        57414 => Code::Enter,
        57415 => Code::Char('='),
        57416 => Code::Char(','),
        57417 => Code::Left,
        57418 => Code::Right,
        57419 => Code::Up,
        57420 => Code::Down,
        57421 => Code::PageUp,
        57422 => Code::PageDown,
        57423 => Code::Home,
        57424 => Code::End,
        57426 => Code::Delete,
        code => match char::from_u32(code) {
            // The protocol's own private-use codes are keys without text.
            Some(ch) if !ch.is_control() && !(0xe000..=0xf8ff).contains(&code) => {
                let ch = if decoded.shift && !decoded.control && !decoded.alt {
                    shifted
                        .and_then(char::from_u32)
                        .filter(|ch| !ch.is_control() && !(0xe000..=0xf8ff).contains(&(*ch as u32)))
                        // A base ASCII letter can arrive with Shift alone. Do not guess a
                        // layout for punctuation or expand Unicode case mappings when no
                        // alternate was sent.
                        .unwrap_or_else(|| ch.to_ascii_uppercase())
                } else {
                    ch
                };
                Code::Char(ch)
            }
            _ => Code::Other,
        },
    }
}
fn arrow(last: u8) -> Option<Code> {
    Some(match last {
        b'A' => Code::Up,
        b'B' => Code::Down,
        b'C' => Code::Right,
        b'D' => Code::Left,
        b'H' => Code::Home,
        b'F' => Code::End,
        _ => return None,
    })
}
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(bytes: &[u8]) -> Vec<Input> {
        let mut decoder = Decoder::default();
        decoder.push(bytes);
        std::iter::from_fn(|| decoder.next(false)).collect()
    }

    #[test]
    fn xterm_modify_other_keys_decodes_modified_keys() {
        for (bytes, expected) in [
            (
                b"\x1b[27;2;13~".as_slice(),
                Key {
                    shift: true,
                    ..Key::new(Code::Enter)
                },
            ),
            (
                b"\x1b[27;3;13~",
                Key {
                    alt: true,
                    ..Key::new(Code::Enter)
                },
            ),
            (
                b"\x1b[27;5;13~",
                Key {
                    control: true,
                    ..Key::new(Code::Enter)
                },
            ),
            (
                b"\x1b[27;2;9~",
                Key {
                    shift: true,
                    ..Key::new(Code::Tab)
                },
            ),
            (b"\x1b[27;5;99~", Key::control('c')),
            (b"\x1b[27;5;106~", Key::control('j')),
            (b"\x1b[27;5;95~", Key::control('_')),
            (
                b"\x1b[27;3;127~",
                Key {
                    alt: true,
                    ..Key::new(Code::Backspace)
                },
            ),
            (b"\x1b[27;1;27~", Key::new(Code::Esc)),
            (
                b"\x1b[27;2;97~",
                Key {
                    shift: true,
                    ..Key::new(Code::Char('A'))
                },
            ),
            (b"\x1b[27;;13~", Key::new(Code::Enter)),
            (
                b"\x1b[27;2;233~",
                Key {
                    shift: true,
                    ..Key::new(Code::Char('é'))
                },
            ),
            (
                b"\x1b[27;3;128640~",
                Key {
                    alt: true,
                    ..Key::new(Code::Char('🚀'))
                },
            ),
        ] {
            assert_eq!(decode(bytes), vec![Input::Key(expected)], "{bytes:?}");
        }

        // Malformed, incomplete, out-of-range, subparameter, or `+`-prefixed
        // 27~ sequences fall back to Code::Other. A subparameter that reads as an
        // event type is not malformed but a release, which is no key at all: see
        // `kitty_event_types_mark_a_repeat_and_drop_a_release`.
        for bytes in [
            b"\x1b[27~".as_slice(),
            b"\x1b[27;2~",
            b"\x1b[27;2;~",
            b"\x1b[27;2;13;9~",
            b"\x1b[27;?;13~",
            b"\x1b[27;2;1114112~",
            b"\x1b[27;2;55296~",
            b"\x1b[27;2;99999999999~",
            b"\x1b[27;99999999999;13~",
            b"\x1b[27:;2;13~",
            b"\x1b[27:2;2;13~",
            b"\x1b[27:?;2;13~",
            b"\x1b[27::97;2;13~",
            b"\x1b[+27;+2;+13~",
        ] {
            let decoded = decode(bytes);
            assert_eq!(decoded.len(), 1, "{bytes:?}");
            assert!(
                matches!(
                    decoded[0],
                    Input::Key(Key {
                        code: Code::Other,
                        ..
                    })
                ),
                "{bytes:?}: {decoded:?}"
            );
        }
    }
}
