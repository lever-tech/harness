//! Terminal bytes in, keys and pastes out. Covers the keys the UI uses in
//! the legacy encodings, the kitty keyboard protocol's unambiguous form, and
//! bracketed paste. Other keys decode as `Other`; unknown sequences are
//! dropped.
use lh_core::error::{Error, Result};
use lh_host::clock::Wake;
use std::time::Duration;

/// A longer paste is dropped whole.
const PASTE_LIMIT: usize = 1024 * 1024;
const PASTE_END: &[u8] = b"\x1b[201~";
/// A control sequence longer than this is garbage.
const SEQUENCE_LIMIT: usize = 64;
/// How long the rest of a started sequence may take, so a lone Esc is a key.
const SEQUENCE_WAIT: Duration = Duration::from_millis(30);
/// At most 32 KiB of new bytes per paint batch, including skipped bytes.
const BATCH_READS: usize = 8;

#[allow(clippy::useless_attribute, clippy::pub_use)]
pub(crate) use lh_core::keys::{Code, Key};
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub(crate) use lh_front::input::{Input, Mouse};

#[derive(Default)]
pub(crate) struct Decoder {
    bytes: Vec<u8>,
    pasting: bool,
    /// The current paste went over the limit.
    dropping: bool,
    /// Bytes of the current paste already searched for its end mark, so a
    /// large paste arriving in pieces is searched once, not once a piece.
    searched: usize,
}
enum Step {
    Key(Key, usize),
    Mouse(Mouse, usize),
    PasteStart(usize),
    Skip(usize),
    More,
}
impl Decoder {
    pub(crate) fn push(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
    }
    /// Holds the start of a key sequence that may still be completed.
    pub(crate) fn waiting(&self) -> bool {
        !self.pasting && !self.bytes.is_empty()
    }
    /// The next whole input. With `end`, no more bytes are coming soon: a
    /// lone Esc is the Esc key, and an unfinished sequence is dropped.
    pub(crate) fn next(&mut self, end: bool) -> Option<Input> {
        loop {
            if self.pasting {
                return self.paste();
            }
            if self.bytes.is_empty() {
                return None;
            }
            let (input, used) = match step(&self.bytes, end) {
                Step::Key(key, used) => (Some(Input::Key(key)), used),
                Step::Mouse(mouse, used) => (Some(Input::Mouse(mouse)), used),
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
    /// Pasted text once its end mark arrives. Past the limit, the bytes go
    /// as they come, all but a possible start of the end mark.
    fn paste(&mut self) -> Option<Input> {
        // A mark may start in the last bytes searched.
        let from = self.searched.saturating_sub(PASTE_END.len() - 1);
        let Some(at) = find(&self.bytes[from..], PASTE_END).map(|at| from + at) else {
            // Trailing bytes may start the end mark or be payload; defer
            // counting them until more arrives.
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
        Some(Input::Paste(text))
    }
}

/// Keys from standard input, read unbuffered so nothing waits unseen.
#[derive(Default)]
pub(crate) struct Keys {
    decoder: Decoder,
    retained: std::collections::VecDeque<Input>,
    /// Shared by every refill in a batch; standalone read/wait is unlimited.
    reads_left: Option<usize>,
    /// A newline may be the Enter key a cooked terminal translated while
    /// the screen was lent to another program. Take one for Enter.
    resume: bool,
}
impl Keys {
    fn buffered(&self) -> bool {
        !self.retained.is_empty() || !self.decoder.bytes.is_empty() || self.decoder.pasting
    }
    /// A new approval is not confirmed over bytes queued before/during paint.
    /// One zero-wait readiness probe, never an unbounded drain or a timer guard.
    pub(crate) fn pending(&self) -> Result<bool> {
        if self.buffered() {
            Ok(true)
        } else {
            ready(Duration::ZERO)
        }
    }
    /// Drain one finite input batch before drawing. A partial escape stays
    /// buffered rather than imposing its 30 ms ambiguity wait on the batch.
    pub(crate) fn batch(&mut self, wake: &Wake, wait: Option<Duration>) -> Result<Vec<Input>> {
        self.reads_left = Some(BATCH_READS);
        let inputs = (|| {
            let mut inputs = Vec::new();
            if let Some(input) = self.wait(wake, wait)? {
                inputs.push(input);
            }
            while !inputs.is_empty() && inputs.len() < 256 {
                let Some(input) = self.read(Duration::ZERO)? else {
                    break;
                };
                inputs.push(input);
            }
            Ok(inputs)
        })();
        self.reads_left = None;
        inputs
    }
    /// The next input, waiting at most about `wait`.
    pub(crate) fn read(&mut self, wait: Duration) -> Result<Option<Input>> {
        self.next(None, Some(wait))
    }
    /// The next input, or `None` once `wake` is poked or `wait` passes
    /// (never, with no `wait`).
    pub(crate) fn wait(&mut self, wake: &Wake, wait: Option<Duration>) -> Result<Option<Input>> {
        self.next(Some(wake), wait)
    }
    fn next(&mut self, wake: Option<&Wake>, wait: Option<Duration>) -> Result<Option<Input>> {
        self.next_from(
            wait,
            |waiting| {
                // The rest of a sequence is waited for alone: a poke must
                // not end it early. Zero-wait batches never impose that wait.
                match (wake, waiting) {
                    (Some(wake), false) => Ok(wake.wait(Some(0), wait)),
                    (_, true) => ready(if wait == Some(Duration::ZERO) {
                        Duration::ZERO
                    } else {
                        SEQUENCE_WAIT
                    }),
                    (None, false) => ready(wait.unwrap_or_default()),
                }
            },
            |bytes| {
                // SAFETY: the buffer is valid for its length.
                let count = unsafe { libc::read(0, bytes.as_mut_ptr().cast(), bytes.len()) };
                match count {
                    1.. => Ok(Some(count as usize)),
                    0 => Err(Error::new("InputClosed")),
                    _ if interrupted() => Ok(None),
                    _ => Err(Error::new("InputFailed")),
                }
            },
        )
    }
    /// Decode/refill with the batch's shared allowance. Keeping I/O at the
    /// edge also permits deterministic byte-stream tests without stdin.
    fn next_from(
        &mut self,
        wait: Option<Duration>,
        mut ready: impl FnMut(bool) -> Result<bool>,
        mut read: impl FnMut(&mut [u8]) -> Result<Option<usize>>,
    ) -> Result<Option<Input>> {
        if let Some(input) = self.retained.pop_front() {
            return Ok(Some(input));
        }
        loop {
            if let Some(input) = self.decoder.next(false) {
                if self.resume {
                    self.resume = false;
                    if let Input::Key(key) = &input
                        && key.control
                        && key.code == Code::Char('j')
                    {
                        return Ok(Some(Input::Key(Key::new(Code::Enter))));
                    }
                }
                return Ok(Some(input));
            }
            // Yield before readiness/ambiguity handling: exhausting a batch
            // is not EOF or a timeout for a partial escape or paste.
            if self.reads_left == Some(0) {
                return Ok(None);
            }
            let waiting = self.decoder.waiting();
            if !ready(waiting)? {
                return Ok(self.decoder.next(waiting && wait != Some(Duration::ZERO)));
            }
            if let Some(left) = &mut self.reads_left {
                *left -= 1;
            }
            let mut bytes = [0; 4096];
            match read(&mut bytes)? {
                Some(count) => self.decoder.push(&bytes[..count]),
                None => return Ok(None),
            }
        }
    }
    /// Input collected while a snippet ran is inserted after its replacement.
    /// Plain text becomes paste, so it never consents to an unseen question.
    pub(crate) fn retain(&mut self, inputs: Vec<Input>) {
        self.retained
            .extend(inputs.into_iter().map(|input| match input {
                Input::Key(key) if !key.control && !key.alt => match key.code {
                    Code::Char(ch) => Input::Paste(Some(ch.to_string())),
                    other => Input::Key(Key { code: other, ..key }),
                },
                other => other,
            }));
    }
    /// Forget a partial sequence, as after lending the terminal.
    pub(crate) fn clear(&mut self) {
        self.retained.clear();
        self.decoder = Decoder::default();
    }
    /// Accept one translated Enter after the terminal comes back.
    pub(crate) fn resume(&mut self) {
        self.resume = true;
    }
    /// Drop keys that arrived while another program had the terminal.
    pub(crate) fn drain(&mut self) -> Result<()> {
        self.decoder = Decoder::default();
        loop {
            if !ready(Duration::ZERO)? {
                return Ok(());
            }
            let mut bytes = [0; 4096];
            // SAFETY: the buffer is valid for its length.
            let count = unsafe { libc::read(0, bytes.as_mut_ptr().cast(), bytes.len()) };
            match count {
                1.. => {}
                0 => return Err(Error::new("InputClosed")),
                _ if interrupted() => {}
                _ => return Err(Error::new("InputFailed")),
            }
        }
    }
}
/// Whether standard input has bytes within `wait`.
fn ready(wait: Duration) -> Result<bool> {
    let mut fd = libc::pollfd {
        fd: 0,
        events: libc::POLLIN,
        revents: 0,
    };
    let millis = wait.as_millis().min(i32::MAX as u128) as libc::c_int;
    // SAFETY: one valid pollfd.
    match unsafe { libc::poll(&mut fd, 1, millis) } {
        0 => Ok(false),
        1.. => Ok(true),
        _ if interrupted() => Ok(false),
        _ => Err(Error::new("InputFailed")),
    }
}
fn interrupted() -> bool {
    std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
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
        0x00 | 0x1c..=0x1f => key(Code::Other),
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
/// `ESC [ parameters final`.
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
    // SGR mouse: `\x1b[<button;column;rowM`, counted from one, the `m` that
    // ends it marking a release. The wheel, and the primary button's press,
    // drag, and release are what the UI acts on; the other buttons are
    // `Other`.
    if let Some(rest) = text.strip_prefix('<') {
        if !matches!(last, b'M' | b'm') {
            return Step::Skip(used);
        }
        let mut parts = rest.split(';');
        let mut number = || {
            parts
                .next()
                .and_then(|part| part.parse::<usize>().ok())
                .unwrap_or(0)
        };
        let button = number() as u32;
        let column = number().saturating_sub(1);
        let row = number().saturating_sub(1);
        // The button's low two bits, the wheel's bit, and the bit that says
        // the pointer moved; the rest are the modifiers.
        let code = match (button & 0b0110_0011, last) {
            (64, b'M') => Code::WheelUp,
            (65, b'M') => Code::WheelDown,
            // Motion, sent only while a button is held down.
            (32, b'M') => Code::Drag,
            (0, b'M') => Code::Click,
            (0, b'm') => Code::Release,
            _ => Code::Other,
        };
        return Step::Mouse(Mouse { code, column, row }, used);
    }
    let mut parameters = text.split(';');
    let mut codes = parameters.next().unwrap_or_default().split(':');
    let first = codes.next().and_then(|code| code.parse::<u32>().ok());
    // Kitty's first alternate is the shifted character, not the base-layout key.
    let shifted = codes.next().and_then(|code| code.parse::<u32>().ok());
    let modifiers = parameters
        .next()
        .and_then(|part| part.split(':').next())
        .and_then(|number| number.parse::<u32>().ok())
        .unwrap_or(1);
    let decoded = Key::new(Code::Other).with(modifiers);
    let key = |code| Step::Key(Key { code, ..decoded }, used);
    if let Some(code) = arrow(last) {
        return key(code);
    }
    match (last, first) {
        (b'~', Some(200)) if text == "200" => Step::PasteStart(used),
        (b'~', Some(5)) => key(Code::PageUp),
        (b'~', Some(6)) => key(Code::PageDown),
        (b'~', Some(1 | 7)) => key(Code::Home),
        (b'~', Some(4 | 8)) => key(Code::End),
        (b'~', Some(3)) => key(Code::Delete),
        (b'~', Some(201)) => Step::Skip(used),
        (b'Z', _) => Step::Key(
            Key {
                shift: true,
                ..Key::new(Code::Tab)
            },
            used,
        ),
        (b'~', _) => key(Code::Other),
        (b'u', Some(code)) => key(match code {
            13 => Code::Enter,
            9 => Code::Tab,
            8 | 127 => Code::Backspace,
            27 => Code::Esc,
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
                            .filter(|ch| {
                                !ch.is_control() && !(0xe000..=0xf8ff).contains(&(*ch as u32))
                            })
                            // A base ASCII letter can arrive with Shift alone.
                            // Do not guess a layout for punctuation or expand
                            // Unicode case mappings when no alternate was sent.
                            .unwrap_or_else(|| ch.to_ascii_uppercase())
                    } else {
                        ch
                    };
                    Code::Char(ch)
                }
                _ => Code::Other,
            },
        }),
        _ => Step::Skip(used),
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
    use lh_testkit::{Rng, fuzz};
    use std::{
        cell::{Cell, RefCell},
        collections::VecDeque,
    };

    fn decode(bytes: &[u8]) -> Vec<Input> {
        let mut decoder = Decoder::default();
        decoder.push(bytes);
        std::iter::from_fn(|| decoder.next(true)).collect()
    }
    fn keys(bytes: &[u8]) -> Vec<Key> {
        (decode(bytes).into_iter())
            .map(|input| match input {
                Input::Key(key) => key,
                Input::Paste(text) => panic!("paste {text:?}"),
                Input::Mouse(mouse) => panic!("mouse {mouse:?}"),
            })
            .collect()
    }
    /// The key `spec` names: `S`, `A` and `C` before a `-` add Shift, Alt
    /// and Control; one character is that character, more a key's name.
    fn k(spec: &str) -> Key {
        let (mods, name) = (spec.rsplit_once('-')).unwrap_or(("", spec));
        let mut chars = name.chars();
        let code = match (chars.next(), chars.next()) {
            (Some(ch), None) => Code::Char(ch),
            _ => match name {
                "Up" => Code::Up,
                "Down" => Code::Down,
                "Left" => Code::Left,
                "Right" => Code::Right,
                "Home" => Code::Home,
                "End" => Code::End,
                "Delete" => Code::Delete,
                "PageUp" => Code::PageUp,
                "PageDown" => Code::PageDown,
                "Tab" => Code::Tab,
                "Enter" => Code::Enter,
                "Esc" => Code::Esc,
                "Backspace" => Code::Backspace,
                _ => Code::Other,
            },
        };
        let (shift, alt, control) = (mods.contains('S'), mods.contains('A'), mods.contains('C'));
        Key {
            code,
            shift,
            alt,
            control,
        }
    }
    /// The input of key `spec`.
    fn ki(spec: &str) -> Input {
        Input::Key(k(spec))
    }
    fn paste(text: &str) -> Input {
        Input::Paste(Some(text.into()))
    }
    /// Each `|`-separated case, bytes then a space and a key's spec, decodes
    /// to that one key.
    fn each(cases: &str) {
        for (bytes, spec) in cases.split('|').map(|case| case.rsplit_once(' ').unwrap()) {
            assert_eq!(keys(bytes.as_bytes()), [k(spec)], "{bytes:?}");
        }
    }

    #[test]
    fn plain_bytes_are_keys() {
        let all = "aÉ€😀\r\t\x7f\x08\x03\x15\x1a\n\x00".as_bytes();
        let names = "a S-É € 😀 Enter Tab Backspace Backspace C-c C-u C-z C-j Other";
        assert_eq!(keys(all), names.split(' ').map(k).collect::<Vec<_>>());
        assert_eq!(keys(b"\xff\x80a"), [k("a")]);
        assert_eq!(Key::control('c'), k("C-c"));
    }

    #[test]
    fn kitty_shifted_text_keeps_bare_binding_case_distinct() {
        use lh_core::keys::{Bindings, Bound, Entry};
        use std::collections::BTreeMap;
        let bindings = Bindings::parse(&BTreeMap::from([
            ("a".into(), vec!["approval.allow".into()]),
            ("A".into(), vec!["approval.deny".into()]),
        ]))
        .unwrap();
        let decoded = keys(b"\x1b[97u\x1b[97:65;2u\x1b[97;2u\x1b[65;2u");
        assert_eq!(decoded, [k("a"), k("S-A"), k("S-A"), k("S-A")]);
        let (allow, deny) = (Bound::ApprovalAllow, Bound::ApprovalDeny);
        for (key, bound) in decoded.into_iter().zip([allow, deny, deny, deny]) {
            let twice = false;
            assert_eq!(bindings.chain(key), [Entry { bound, twice }]);
        }
    }

    #[test]
    fn kitty_shifted_alternates_preserve_modifiers_and_nontext_keys() {
        // Without an alternate, Shift does not identify a punctuation layout
        // (`49;2u`). Optional text cannot introduce controls, surrogates or
        // protocol keys, and it cannot turn an invalid primary key into an
        // ordinary character (from `49:13;2u`).
        each(
            "\x1b[97:65;1u a|\x1b[233:201;2u S-É|\x1b[49:33:49;2u S-!|\x1b[49;2u S-1|\
             \x1b[97:65;4u SA-a|\x1b[97:65;6u SC-a|\x1b[97:65;8u SAC-a|\x1b[13:65;2u S-Enter|\
             \x1b[57417:65;2u S-Left|\x1b[57399:65;2u S-0|\x1b[49:13;2u S-1|\x1b[49:55296;2u S-1|\
             \x1b[49:57344;2u S-1|\x1b[49:1114112;2u S-1|\x1b[1114112:65;2u S-Other",
        );
    }

    #[test]
    fn escape_sequences_in_both_encodings() {
        // Ctrl-Z and Ctrl-Shift-Z under the kitty protocol (from `122;5u`):
        // the shifted key keeps its codepoint and gains the shift modifier,
        // and a terminal may also send the base codepoint with shift.
        each(
            "\x1b[A Up|\x1bOB Down|\x1b[1;5C C-Right|\x1b[H Home|\x1b[4~ End|\x1b[3~ Delete|\
             \x1b[5~ PageUp|\x1b[6~ PageDown|\x1b[5;2~ S-PageUp|\x1b[Z S-Tab|\x1bOP Other|\
             \x1b[13;2u S-Enter|\x1b[27u Esc|\x1b[99;5u C-c|\x1b[97:65;3u A-a|\x1b[122;5u C-z|\
             \x1b[90;6u SC-Z|\x1b[122;6u SC-z|\x1b[57399u 0|\x1bx A-x|\x1b\x7f A-Backspace|\x1b Esc",
        );
        // The mouse, in SGR form: the wheel's notches, the primary button's
        // press, drag, and release, and the other buttons, on a cell counted
        // from one.
        let mouse = |code, column, row| Input::Mouse(Mouse { code, column, row });
        for (bytes, expected) in [
            (&b"\x1b[<64;12;5M"[..], mouse(Code::WheelUp, 11, 4)),
            (b"\x1b[<65;12;5M", mouse(Code::WheelDown, 11, 4)),
            (b"\x1b[<68;12;5M", mouse(Code::WheelUp, 11, 4)),
            (b"\x1b[<0;1;1M", mouse(Code::Click, 0, 0)),
            // The pointer moved with the button down.
            (b"\x1b[<32;12;5M", mouse(Code::Drag, 11, 4)),
            // The `m` that ends the sequence is the release.
            (b"\x1b[<0;1;1m", mouse(Code::Release, 0, 0)),
            // Another button's press, drag, and release act on nothing.
            (b"\x1b[<2;1;1M", mouse(Code::Other, 0, 0)),
            (b"\x1b[<34;12;5M", mouse(Code::Other, 11, 4)),
            (b"\x1b[<2;1;1m", mouse(Code::Other, 0, 0)),
            (b"\x1b[<64;12;5m", mouse(Code::Other, 11, 4)),
        ] {
            assert_eq!(decode(bytes), [expected], "{bytes:?}");
        }
        assert_eq!(keys(b"\x1b\x1b"), [k("Esc"); 2]);
        // Unknown or broken sequences are dropped, and what follows survives.
        assert_eq!(keys(b"\x1b[12;3Rq"), [k("q")]);
        assert_eq!(keys(b"\x1b[201~q"), [k("q")]);
        assert_eq!(keys(b"\x1b[1\x01"), [k("C-a")]);
        assert_eq!(keys(b"\x1b[1;"), []);
        // The kitty keypad is text and navigation, not private use characters.
        let all = keys(b"\x1b[57399u\x1b[57408u\x1b[57414u\x1b[57417u");
        assert_eq!(all, ["0", "9", "Enter", "Left"].map(k));
    }

    #[test]
    fn sequences_wait_for_their_end_unless_input_stopped() {
        let mut decoder = Decoder::default();
        decoder.push(b"\x1b[1;5");
        assert_eq!(decoder.next(false), None);
        assert!(decoder.waiting());
        decoder.push(b"A\x1b");
        assert_eq!(decoder.next(false), Some(ki("C-Up")));
        assert_eq!(decoder.next(false), None);
        assert_eq!(decoder.next(true), Some(ki("Esc")));
        decoder.push(&"é".as_bytes()[..1]);
        assert_eq!(decoder.next(false), None);
        decoder.push(&"é".as_bytes()[1..]);
        assert_eq!(decoder.next(false), Some(ki("é")));
        assert!(!decoder.waiting());
        decoder.push(&[b'['; 100]);
        assert_eq!(keys(&[b'['; 3]).len(), 3);
    }

    #[test]
    fn pastes_are_text_however_they_arrive() {
        let decoded = decode(b"a\x1b[200~y\r\x1b[A\x1b[201~y");
        assert_eq!(decoded, [ki("a"), paste("y\r\x1b[A"), ki("y")]);
        let mut decoder = Decoder::default();
        decoder.push(b"\x1b[200~hel");
        assert_eq!(decoder.next(true), None, "a paste waits for its end");
        assert!(!decoder.waiting());
        decoder.push(b"lo\x1b[20");
        assert_eq!(decoder.next(true), None);
        decoder.push(b"1~");
        assert_eq!(decoder.next(false), Some(paste("hello")));
        let mut decoder = Decoder::default();
        let fits = "é".repeat(PASTE_LIMIT / 2);
        decoder.push(b"\x1b[200~");
        decoder.push(fits.as_bytes());
        decoder.push(PASTE_END);
        assert_eq!(decoder.next(false), Some(paste(&fits)));
    }

    #[test]
    fn an_oversized_paste_completed_in_one_read_is_dropped() {
        let over = vec![b'x'; PASTE_LIMIT + 1];
        let bytes = [&b"\x1b[200~"[..], &over, PASTE_END, b"a\x1b[200~b\x1b[201~"].concat();
        let mut decoder = Decoder::default();
        let mut got = Vec::new();
        // The last read contains the payload overflow and its terminator,
        // regardless of the limit's alignment with the read size.
        let last = b"\x1b[200~".len() + PASTE_LIMIT;
        for piece in bytes[..last].chunks(4096).chain([&bytes[last..]]) {
            decoder.push(piece);
            got.extend(std::iter::from_fn(|| decoder.next(false)));
        }
        assert_eq!(got, [Input::Paste(None), ki("a"), paste("b")]);
    }

    #[test]
    fn the_paste_limit_counts_payload_not_a_split_terminator() {
        for length in [PASTE_LIMIT - 1, PASTE_LIMIT, PASTE_LIMIT + 1] {
            let bytes = [&b"\x1b[200~"[..], &vec![b'x'; length], PASTE_END].concat();
            for split in 0..=PASTE_END.len() {
                let mut decoder = Decoder::default();
                let mut got = Vec::new();
                let cut = bytes.len() - (PASTE_END.len() - split);
                for piece in bytes[..cut].chunks(4096).chain([&bytes[cut..]]) {
                    decoder.push(piece);
                    got.extend(std::iter::from_fn(|| decoder.next(false)));
                    assert!(decoder.bytes.len() < PASTE_LIMIT + PASTE_END.len());
                }
                let fits = "x".repeat(length);
                let fits = (length <= PASTE_LIMIT).then_some(fits);
                assert_eq!(
                    got,
                    [Input::Paste(fits)],
                    "payload {length}, terminator split {split}"
                );
                assert!(!decoder.pasting && decoder.bytes.is_empty());
            }
        }
    }

    #[test]
    fn a_disproved_terminator_prefix_counts_as_payload() {
        let mut decoder = Decoder::default();
        decoder.push(b"\x1b[200~");
        decoder.push(&vec![b'x'; PASTE_LIMIT]);
        assert_eq!(decoder.next(false), None);
        decoder.push(&PASTE_END[..PASTE_END.len() - 1]);
        assert_eq!(decoder.next(false), None);
        assert!(!decoder.dropping, "the suffix could still be framing");
        assert_eq!(decoder.bytes.len(), PASTE_LIMIT + PASTE_END.len() - 1);
        decoder.push(b"x");
        assert_eq!(decoder.next(false), None);
        assert!(decoder.dropping, "the suffix was actually payload");
        assert!(decoder.bytes.len() < PASTE_END.len());
        decoder.push(PASTE_END);
        decoder.push(b"q");
        assert_eq!(decoder.next(false), Some(Input::Paste(None)));
        assert_eq!(decoder.next(false), Some(ki("q")));
    }

    #[test]
    fn a_paste_over_the_limit_is_dropped_whole() {
        let mut decoder = Decoder::default();
        decoder.push(b"\x1b[200~");
        // Continuation bytes alone: nothing to split between.
        for _ in 0..3 {
            decoder.push(&[0x80; PASTE_LIMIT]);
            assert_eq!(decoder.next(false), None);
            assert!(decoder.bytes.len() <= PASTE_LIMIT, "memory stays bounded");
        }
        decoder.push(b"\x1b[20");
        assert_eq!(decoder.next(false), None);
        decoder.push(b"1~a");
        assert_eq!(decoder.next(false), Some(Input::Paste(None)));
        assert_eq!(decoder.next(false), Some(ki("a")));
        decoder.push(b"\x1b[200~b\x1b[201~");
        assert_eq!(decoder.next(false), Some(paste("b")), "the next one is new");
    }

    /// A random input and one of the ways a terminal may send it. A lone
    /// Esc is left out: only the time after it tells it from Alt.
    fn input(rng: &mut Rng) -> (Input, Vec<u8>) {
        let modifiers = rng.range(1..=8) as u32;
        let kitty = |code: u32| format!("\x1b[{code};{modifiers}u").into_bytes();
        let codes = [
            (Code::Enter, b"\r", 13),
            (Code::Tab, b"\t", 9),
            (Code::Backspace, b"\x7f", 127),
        ];
        let named = [
            (Code::Up, 'A'),
            (Code::Down, 'B'),
            (Code::Right, 'C'),
            (Code::Left, 'D'),
            (Code::Home, 'H'),
            (Code::End, 'F'),
        ];
        let ch = *rng.pick(&['a', 'Z', '[', 'O', '~', 'é', '€', '😀']);
        let key = |key: Key| Input::Key(key);
        // Shift is the case of a letter typed as itself.
        let typed = |ch: char, alt| {
            let modifiers = 1 + u32::from(ch.is_uppercase()) + 2 * u32::from(alt);
            key(Key::new(Code::Char(ch)).with(modifiers))
        };
        match rng.below(8) {
            0 => (typed(ch, false), ch.to_string().into_bytes()),
            1 => {
                // Independent literal expectation for the generator's only
                // lowercase ASCII letter; Ctrl/Alt keep the reported identity.
                let expected = if modifiers == 2 && ch == 'a' { 'A' } else { ch };
                let expected = Key::new(Code::Char(expected)).with(modifiers);
                (key(expected), kitty(ch as u32))
            }
            2 => {
                let (code, byte, number) = *rng.pick(&codes);
                match rng.chance(50) {
                    true => (key(Key::new(code)), byte.to_vec()),
                    false => (key(Key::new(code).with(modifiers)), kitty(number)),
                }
            }
            3 => (key(Key::new(Code::Esc).with(modifiers)), kitty(27)),
            4 => {
                let (code, last) = *rng.pick(&named);
                let bytes = match rng.below(3) {
                    0 => format!("\x1b[{last}"),
                    1 if !matches!(code, Code::Home | Code::End) => format!("\x1bO{last}"),
                    _ => format!("\x1b[1;{modifiers}{last}"),
                };
                let modifiers = if bytes.contains(';') { modifiers } else { 1 };
                (key(Key::new(code).with(modifiers)), bytes.into_bytes())
            }
            5 => {
                let letter = *rng.pick(b"acuz");
                let control = key(Key::control(char::from(letter)));
                (control, vec![letter - b'a' + 1])
            }
            6 => {
                let ch = *rng.pick(&['a', 'Z', '~', 'é']);
                (typed(ch, true), format!("\x1b{ch}").into_bytes())
            }
            _ => {
                let parts = ["a", "é", "\r\n", "\x1b", "\x1b[A", "\x1b[20", "\x1b[200~"];
                let text: String = (0..rng.below(6)).map(|_| *rng.pick(&parts)).collect();
                let bytes = [b"\x1b[200~", text.as_bytes(), PASTE_END].concat();
                (Input::Paste(Some(text)), bytes)
            }
        }
    }

    #[test]
    fn random_inputs_in_any_pieces_decode_back() {
        fuzz!(2000, |rng| {
            let (mut inputs, mut bytes) = (Vec::new(), Vec::new());
            for _ in 0..rng.below(8) {
                let (input, encoded) = input(rng);
                inputs.push(input);
                bytes.extend(encoded);
            }
            // Input that stopped may end in a lone Esc.
            if rng.chance(20) {
                inputs.push(ki("Esc"));
                bytes.push(0x1b);
            }
            let mut decoder = Decoder::default();
            let mut got = Vec::new();
            for piece in rng.split(&bytes, 9) {
                decoder.push(piece);
                got.extend(std::iter::from_fn(|| decoder.next(false)));
            }
            got.extend(std::iter::from_fn(|| decoder.next(true)));
            assert_eq!(got, inputs, "{:?}", String::from_utf8_lossy(&bytes));
        });
    }
    #[test]
    fn random_bytes_never_panic_and_stay_bounded() {
        fuzz!(2000, |rng| {
            let mut bytes = rng.bytes(200);
            if rng.chance(30) {
                let at = rng.below(bytes.len() + 1);
                bytes.splice(at..at, b"\x1b[200~".iter().copied());
            }
            for _ in 0..rng.below(4) {
                let at = rng.below(bytes.len() + 1);
                let piece = *rng.pick(&[&b"\x1b["[..], b"\x1b", b";", b"1"]);
                bytes.splice(at..at, piece.iter().copied());
            }
            // Pushed in random pieces, taking every input as it completes.
            let mut decoder = Decoder::default();
            for piece in rng.split(&bytes, 9) {
                decoder.push(piece);
                let end = rng.chance(5);
                std::iter::from_fn(|| decoder.next(end)).for_each(drop);
                let limit = match decoder.pasting {
                    true => PASTE_LIMIT + PASTE_END.len() - 1,
                    false => SEQUENCE_LIMIT,
                };
                assert!(decoder.bytes.len() <= limit);
                assert!(!end || decoder.pasting || decoder.bytes.is_empty());
            }
            std::iter::from_fn(|| decoder.next(true)).for_each(drop);
        });
    }

    /// Native reads of `chunks`, counted in `reads`, under `keys`'s allowance.
    struct Source {
        chunks: RefCell<VecDeque<Vec<u8>>>,
        reads: Cell<usize>,
    }
    impl Source {
        fn new(chunks: impl IntoIterator<Item = Vec<u8>>) -> Self {
            let (chunks, reads) = (RefCell::new(chunks.into_iter().collect()), Cell::new(0));
            Self { chunks, reads }
        }
        /// The next input `keys` takes from the chunks, waiting `wait`.
        fn next(&self, keys: &mut Keys, wait: Option<Duration>) -> Option<Input> {
            let ready = |_| Ok(!self.chunks.borrow().is_empty());
            let read = |bytes: &mut [u8]| {
                let next = self.chunks.borrow_mut().pop_front().expect("ready chunk");
                assert!(next.len() <= bytes.len());
                bytes[..next.len()].copy_from_slice(&next);
                self.reads.set(self.reads.get() + 1);
                Ok(Some(next.len()))
            };
            keys.next_from(wait, ready, read).unwrap()
        }
        /// Every input until it yields, without waiting.
        fn all(&self, keys: &mut Keys) -> Vec<Input> {
            std::iter::from_fn(|| self.next(keys, Some(Duration::ZERO))).collect()
        }
        fn left(&self) -> usize {
            self.chunks.borrow().len()
        }
    }
    fn budget(reads: usize) -> Keys {
        let reads_left = Some(reads);
        Keys {
            reads_left,
            ..Keys::default()
        }
    }

    #[test]
    fn skipped_bytes_share_one_read_allowance_across_all_inputs_in_a_batch() {
        let chunks = (0..BATCH_READS).map(|index| {
            let mut bytes = vec![0x80; 4096];
            if index < 2 {
                bytes[0] = b'x' + index as u8;
            }
            bytes
        });
        let source = Source::new(chunks.chain([b"z".to_vec()]));
        let mut keys = budget(BATCH_READS);
        assert_eq!(source.all(&mut keys), [ki("x"), ki("y")]);
        assert_eq!(source.reads.get(), BATCH_READS);
        assert_eq!(keys.reads_left, Some(0));
        assert_eq!(source.left(), 1, "yield without reading or losing z");
        keys.reads_left = Some(BATCH_READS);
        assert_eq!(source.next(&mut keys, Some(Duration::ZERO)), Some(ki("z")));
    }

    #[test]
    fn read_budget_yields_partial_escape_and_paste_without_finalizing_them() {
        let cases = [
            (&b"\x1b"[..], &b"[A"[..], ki("Up")),
            (b"\x1b[200~hello\x1b[20", b"1~", paste("hello")),
        ];
        for (first, rest, expected) in cases {
            let source = Source::new([first.to_vec(), rest.to_vec()]);
            let mut keys = budget(1);
            // Even a caller willing to wait must not interpret the budget
            // boundary as a sequence timeout or finalize the lone Esc.
            assert!(source.next(&mut keys, None).is_none());
            assert_eq!(source.reads.get(), 1);
            assert!(
                keys.pending().unwrap(),
                "partial input remains nonconsenting"
            );
            assert_eq!(source.left(), 1);
            keys.reads_left = Some(1);
            assert_eq!(source.next(&mut keys, None), Some(expected));
            assert_eq!(source.reads.get(), 2);
        }
    }

    #[test]
    fn oversized_paste_survives_bounded_refills_and_a_split_terminator() {
        let payload = (0..=PASTE_LIMIT / 4096).map(|_| vec![b'a'; 4096]);
        let end = [b"\x1b[20".to_vec(), b"1~z".to_vec()];
        let chunks: Vec<_> = [b"\x1b[200~".to_vec()].into_iter().chain(payload).collect();
        let chunks = [chunks, end.to_vec()].concat();
        let batches = chunks.len().div_ceil(BATCH_READS) + 1;
        let source = Source::new(chunks);
        let (mut keys, mut inputs) = (Keys::default(), Vec::new());
        for _ in 0..batches {
            keys.reads_left = Some(BATCH_READS);
            let before = source.reads.get();
            inputs.extend(source.all(&mut keys));
            assert!(source.reads.get() - before <= BATCH_READS);
            assert!(keys.decoder.bytes.len() < PASTE_LIMIT + PASTE_END.len());
            if source.left() > 0 {
                assert!(keys.pending().unwrap(), "a yielded paste is still pending");
            }
        }
        assert_eq!(source.left(), 0);
        assert!(!keys.buffered());
        assert_eq!(inputs, [Input::Paste(None), ki("z")]);
    }

    #[test]
    fn standalone_reads_are_not_limited_by_the_batch_allowance() {
        let skipped = (0..BATCH_READS + 1).map(|_| vec![0x80; 4096]);
        let source = Source::new(skipped.chain([b"x".to_vec()]));
        let mut keys = Keys::default();
        assert_eq!(source.next(&mut keys, Some(Duration::ZERO)), Some(ki("x")));
        assert_eq!(source.reads.get(), BATCH_READS + 2);
        assert_eq!(keys.reads_left, None);
    }

    #[test]
    fn a_pretyped_flood_stays_nonconsenting_across_every_finite_batch() {
        let mut keys = Keys::default();
        let wake = Wake::new().unwrap();
        keys.decoder.push(&[b'y'; 1024]);
        for _ in 0..4 {
            assert!(keys.buffered());
            let inputs = keys.batch(&wake, Some(Duration::ZERO)).unwrap();
            assert_eq!(inputs, vec![ki("y"); 256]);
            assert_eq!(
                keys.reads_left, None,
                "standalone callers regain unlimited reads"
            );
        }
        assert!(!keys.buffered());
        keys.decoder.push(b"\x1b");
        assert!(keys.buffered(), "a partial key still predates the paint");
        keys.clear();
        keys.retain(vec![ki("y")]);
        assert!(keys.buffered(), "retained snippet input is also pending");
    }

    #[test]
    fn typing_retained_during_a_snippet_returns_as_nonconsenting_text() {
        let mut keys = Keys::default();
        keys.retain(vec![ki("y"), paste("more")]);
        assert_eq!(keys.read(Duration::ZERO).unwrap(), Some(paste("y")));
        assert_eq!(keys.read(Duration::ZERO).unwrap(), Some(paste("more")));
    }
}
