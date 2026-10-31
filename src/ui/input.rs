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

pub use lh_core::keys::{Code, Key};
pub use lh_front::input::{Input, Mouse};

#[derive(Default)]
pub struct Decoder {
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
    pub fn push(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
    }
    /// Holds the start of a key sequence that may still be completed.
    pub fn waiting(&self) -> bool {
        !self.pasting && !self.bytes.is_empty()
    }
    /// The next whole input. With `end`, no more bytes are coming soon: a
    /// lone Esc is the Esc key, and an unfinished sequence is dropped.
    pub fn next(&mut self, end: bool) -> Option<Input> {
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
pub struct Keys {
    decoder: Decoder,
    /// A newline may be the Enter key a cooked terminal translated while
    /// the screen was lent to another program. Take one for Enter.
    resume: bool,
}
impl Keys {
    /// The next input, waiting at most about `wait`.
    pub fn read(&mut self, wait: Duration) -> Result<Option<Input>> {
        self.next(None, Some(wait))
    }
    /// The next input, or `None` once `wake` is poked or `wait` passes
    /// (never, with no `wait`).
    pub fn wait(&mut self, wake: &Wake, wait: Option<Duration>) -> Result<Option<Input>> {
        self.next(Some(wake), wait)
    }
    fn next(&mut self, wake: Option<&Wake>, wait: Option<Duration>) -> Result<Option<Input>> {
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
            let waiting = self.decoder.waiting();
            // The rest of a key sequence is waited for alone: a poke must
            // not end it early.
            let ready = match (wake, waiting) {
                (Some(wake), false) => wake.wait(Some(0), wait),
                (_, true) => ready(SEQUENCE_WAIT)?,
                (None, false) => ready(wait.unwrap_or_default())?,
            };
            if !ready {
                return Ok(self.decoder.next(waiting));
            }
            let mut bytes = [0; 4096];
            // SAFETY: the buffer is valid for its length.
            let count = unsafe { libc::read(0, bytes.as_mut_ptr().cast(), bytes.len()) };
            match count {
                1.. => self.decoder.push(&bytes[..count as usize]),
                0 => return Err(Error::new("InputClosed")),
                _ if interrupted() => return Ok(None),
                _ => return Err(Error::new("InputFailed")),
            }
        }
    }
    /// Forget a partial sequence, as after lending the terminal.
    pub fn clear(&mut self) {
        self.decoder = Decoder::default();
    }
    /// Accept one translated Enter after the terminal comes back.
    pub fn resume(&mut self) {
        self.resume = true;
    }
    /// Drop keys that arrived while another program had the terminal.
    pub fn drain(&mut self) -> Result<()> {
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
    // Each parameter's first part; kitty puts more after a colon.
    let mut numbers = text.split(';').map(|part| {
        let first = part.split(':').next().unwrap_or_default();
        first.parse::<u32>().ok()
    });
    let first = numbers.next().flatten();
    let modifiers = numbers.next().flatten().unwrap_or(1);
    let key = |code| Step::Key(Key::new(code).with(modifiers), used);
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
            code => match char::from_u32(code) {
                // The protocol's own private-use codes are keys without text.
                Some(ch) if !ch.is_control() && !(0xe000..=0xf8ff).contains(&code) => {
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
    const fn with(code: Code, shift: bool, alt: bool, control: bool) -> Key {
        Key {
            code,
            shift,
            alt,
            control,
        }
    }

    #[test]
    fn plain_bytes_are_keys() {
        assert_eq!(
            keys("aÉ€😀\r\t\x7f\x08\x03\x15\x1a\n\x00".as_bytes()),
            [
                Key::new(Code::Char('a')),
                with(Code::Char('É'), true, false, false),
                Key::new(Code::Char('€')),
                Key::new(Code::Char('😀')),
                Key::new(Code::Enter),
                Key::new(Code::Tab),
                Key::new(Code::Backspace),
                Key::new(Code::Backspace),
                Key::control('c'),
                Key::control('u'),
                Key::control('z'),
                Key::control('j'),
                Key::new(Code::Other),
            ]
        );
        assert_eq!(keys(b"\xff\x80a"), [Key::new(Code::Char('a'))]);
    }

    #[test]
    fn escape_sequences_in_both_encodings() {
        let cases: &[(&[u8], Key)] = &[
            (b"\x1b[A", Key::new(Code::Up)),
            (b"\x1bOB", Key::new(Code::Down)),
            (b"\x1b[1;5C", with(Code::Right, false, false, true)),
            (b"\x1b[H", Key::new(Code::Home)),
            (b"\x1b[4~", Key::new(Code::End)),
            (b"\x1b[3~", Key::new(Code::Delete)),
            (b"\x1b[5~", Key::new(Code::PageUp)),
            (b"\x1b[6~", Key::new(Code::PageDown)),
            (b"\x1b[5;2~", with(Code::PageUp, true, false, false)),
            (b"\x1b[Z", with(Code::Tab, true, false, false)),
            (b"\x1bOP", Key::new(Code::Other)),
            (b"\x1b[13;2u", with(Code::Enter, true, false, false)),
            (b"\x1b[27u", Key::new(Code::Esc)),
            (b"\x1b[99;5u", with(Code::Char('c'), false, false, true)),
            (b"\x1b[97:65;3u", with(Code::Char('a'), false, true, false)),
            // Ctrl-Z and Ctrl-Shift-Z under the kitty protocol: the
            // shifted key keeps its codepoint and gains the shift modifier,
            // and a terminal may also send the base codepoint with shift.
            (b"\x1b[122;5u", with(Code::Char('z'), false, false, true)),
            (b"\x1b[90;6u", with(Code::Char('Z'), true, false, true)),
            (b"\x1b[122;6u", with(Code::Char('z'), true, false, true)),
            (b"\x1b[57399u", Key::new(Code::Other)),
            (b"\x1bx", with(Code::Char('x'), false, true, false)),
            (b"\x1b\x7f", with(Code::Backspace, false, true, false)),
        ];
        for (bytes, key) in cases {
            assert_eq!(keys(bytes), [*key], "{bytes:?}");
        }
        assert_eq!(keys(b"\x1b"), [Key::new(Code::Esc)]);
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
        assert_eq!(keys(b"\x1b\x1b"), [Key::new(Code::Esc); 2]);
        // Unknown or broken sequences are dropped, and what follows survives.
        assert_eq!(keys(b"\x1b[12;3Rq"), [Key::new(Code::Char('q'))]);
        assert_eq!(keys(b"\x1b[201~q"), [Key::new(Code::Char('q'))]);
        assert_eq!(keys(b"\x1b[1\x01"), [Key::control('a')]);
        assert_eq!(keys(b"\x1b[1;"), []);
    }

    #[test]
    fn sequences_wait_for_their_end_unless_input_stopped() {
        let mut decoder = Decoder::default();
        decoder.push(b"\x1b[1;5");
        assert_eq!(decoder.next(false), None);
        assert!(decoder.waiting());
        decoder.push(b"A\x1b");
        let up = with(Code::Up, false, false, true);
        assert_eq!(decoder.next(false), Some(Input::Key(up)));
        assert_eq!(decoder.next(false), None);
        assert_eq!(decoder.next(true), Some(Input::Key(Key::new(Code::Esc))));
        decoder.push(&"é".as_bytes()[..1]);
        assert_eq!(decoder.next(false), None);
        decoder.push(&"é".as_bytes()[1..]);
        assert_eq!(
            decoder.next(false),
            Some(Input::Key(Key::new(Code::Char('é'))))
        );
        assert!(!decoder.waiting());
        decoder.push(&[b'['; 100]);
        assert_eq!(keys(&[b'['; 3]).len(), 3);
    }

    #[test]
    fn pastes_are_text_however_they_arrive() {
        assert_eq!(
            decode(b"a\x1b[200~y\r\x1b[A\x1b[201~y"),
            [
                Input::Key(Key::new(Code::Char('a'))),
                Input::Paste(Some("y\r\x1b[A".into())),
                Input::Key(Key::new(Code::Char('y'))),
            ]
        );
        let mut decoder = Decoder::default();
        decoder.push(b"\x1b[200~hel");
        assert_eq!(decoder.next(true), None, "a paste waits for its end");
        assert!(!decoder.waiting());
        decoder.push(b"lo\x1b[20");
        assert_eq!(decoder.next(true), None);
        decoder.push(b"1~");
        assert_eq!(
            decoder.next(false),
            Some(Input::Paste(Some("hello".into())))
        );
        let mut decoder = Decoder::default();
        let fits = "é".repeat(PASTE_LIMIT / 2);
        decoder.push(b"\x1b[200~");
        decoder.push(fits.as_bytes());
        decoder.push(PASTE_END);
        assert_eq!(decoder.next(false), Some(Input::Paste(Some(fits))));
    }

    #[test]
    fn an_oversized_paste_completed_in_one_read_is_dropped() {
        let bytes = [
            &b"\x1b[200~"[..],
            &vec![b'x'; PASTE_LIMIT + 1],
            PASTE_END,
            b"a\x1b[200~b\x1b[201~",
        ]
        .concat();
        let mut decoder = Decoder::default();
        let mut got = Vec::new();
        // The last read contains the payload overflow and its terminator,
        // regardless of the limit's alignment with the read size.
        let final_read = b"\x1b[200~".len() + PASTE_LIMIT;
        for piece in bytes[..final_read]
            .chunks(4096)
            .chain([&bytes[final_read..]])
        {
            decoder.push(piece);
            got.extend(std::iter::from_fn(|| decoder.next(false)));
        }
        assert!(matches!(got.first(), Some(Input::Paste(None))));
        assert_eq!(got.len(), 3);
        assert_eq!(got[1], Input::Key(Key::new(Code::Char('a'))));
        assert_eq!(got[2], Input::Paste(Some("b".into())));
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
                assert_eq!(got.len(), 1, "payload {length}, terminator split {split}");
                match &got[0] {
                    Input::Paste(Some(text)) if length <= PASTE_LIMIT => {
                        assert_eq!(text.len(), length);
                        assert!(text.bytes().all(|ch| ch == b'x'));
                    }
                    Input::Paste(None) if length > PASTE_LIMIT => {}
                    _ => panic!("wrong paste result: payload {length}, terminator split {split}"),
                }
                assert!(!decoder.pasting);
                assert!(decoder.bytes.is_empty());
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
        assert_eq!(
            decoder.next(false),
            Some(Input::Key(Key::new(Code::Char('q'))))
        );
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
        assert_eq!(
            decoder.next(false),
            Some(Input::Key(Key::new(Code::Char('a'))))
        );
        decoder.push(b"\x1b[200~b\x1b[201~");
        assert_eq!(
            decoder.next(false),
            Some(Input::Paste(Some("b".into()))),
            "the next one is new"
        );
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
        match rng.below(8) {
            0 => {
                let shift = ch.is_uppercase();
                (
                    key(Key {
                        shift,
                        ..Key::new(Code::Char(ch))
                    }),
                    ch.to_string().into_bytes(),
                )
            }
            1 => (
                key(Key::new(Code::Char(ch)).with(modifiers)),
                kitty(ch as u32),
            ),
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
                (
                    key(Key::control(char::from(letter))),
                    vec![letter - b'a' + 1],
                )
            }
            6 => {
                let ch = *rng.pick(&['a', 'Z', '~', 'é']);
                let alt = Key {
                    alt: true,
                    shift: ch.is_uppercase(),
                    ..Key::new(Code::Char(ch))
                };
                (key(alt), format!("\x1b{ch}").into_bytes())
            }
            _ => {
                let parts = ["a", "é", "\r\n", "\x1b", "\x1b[A", "\x1b[20", "\x1b[200~"];
                let text: String = (0..rng.below(6)).map(|_| *rng.pick(&parts)).collect();
                let bytes = [b"\x1b[200~", text.as_bytes(), PASTE_END].concat();
                (Input::Paste(Some(text)), bytes)
            }
        }
    }
    /// Pushes `bytes` in random pieces, taking every input as it completes.
    fn feed(rng: &mut Rng, bytes: &[u8]) -> Vec<Input> {
        let mut decoder = Decoder::default();
        let mut inputs = Vec::new();
        for piece in rng.split(bytes, 9) {
            decoder.push(piece);
            let end = rng.chance(5);
            inputs.extend(std::iter::from_fn(|| decoder.next(end)));
            let limit = if decoder.pasting {
                PASTE_LIMIT + PASTE_END.len() - 1
            } else {
                SEQUENCE_LIMIT
            };
            assert!(decoder.bytes.len() <= limit);
            assert!(!end || decoder.pasting || decoder.bytes.is_empty());
        }
        inputs.extend(std::iter::from_fn(|| decoder.next(true)));
        inputs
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
                inputs.push(Input::Key(Key::new(Code::Esc)));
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
                bytes.splice(
                    at..at,
                    rng.pick(&[&b"\x1b["[..], b"\x1b", b";", b"1"])
                        .iter()
                        .copied(),
                );
            }
            feed(rng, &bytes);
        });
    }
}
