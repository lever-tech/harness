use super::*;
use lh_front::keys::Code;
use lh_front::line::{Span, Style};
use lh_front::notify::State;
use lh_front::theme::{Color, Look};
use std::{
    io::{Read, Write},
    os::fd::{AsFd, FromRawFd},
    panic::{AssertUnwindSafe, catch_unwind},
};

fn decode(bytes: &[u8]) -> Vec<Input> {
    let mut decoder = Decoder::default();
    decoder.push(bytes);
    std::iter::from_fn(|| decoder.next(false)).collect()
}

#[test]
fn utf8_split_at_every_byte() {
    let bytes = "é界🙂".as_bytes();
    for split in 0..=bytes.len() {
        let mut decoder = Decoder::default();
        decoder.push(&bytes[..split]);
        let mut inputs: Vec<_> = std::iter::from_fn(|| decoder.next(false)).collect();
        decoder.push(&bytes[split..]);
        inputs.extend(std::iter::from_fn(|| decoder.next(false)));
        assert_eq!(inputs, decode(bytes), "split {split}");
    }
}

#[test]
fn legacy_and_kitty_bound_keys() {
    for (bytes, key) in [
        (b"\r".as_slice(), Key::new(Code::Enter)),
        (
            b"\x1b[13;2u",
            Key {
                shift: true,
                ..Key::new(Code::Enter)
            },
        ),
        (
            b"\x1b\r",
            Key {
                alt: true,
                ..Key::new(Code::Enter)
            },
        ),
        (b"\n", Key::control('j')),
        (b"\x03", Key::control('c')),
        (b"\x1b[99;5u", Key::control('c')),
        (
            b"\x1bx",
            Key {
                alt: true,
                ..Key::new(Code::Char('x'))
            },
        ),
        (
            b"\x1b[Z",
            Key {
                shift: true,
                ..Key::new(Code::Tab)
            },
        ),
        (b"\x7f", Key::new(Code::Backspace)),
        (b"\x1b[3~", Key::new(Code::Delete)),
        (b"\x1bOH", Key::new(Code::Home)),
        (b"\x1bOF", Key::new(Code::End)),
        (b"\x1b[5~", Key::new(Code::PageUp)),
        (b"\x1b[6~", Key::new(Code::PageDown)),
        (b"\x1b[A", Key::new(Code::Up)),
        (b"\x1b[B", Key::new(Code::Down)),
        (b"\x1b[C", Key::new(Code::Right)),
        (b"\x1b[D", Key::new(Code::Left)),
        (
            b"\x1b[1;5D",
            Key {
                control: true,
                ..Key::new(Code::Left)
            },
        ),
        (b"\x1b[57417u", Key::new(Code::Left)),
    ] {
        assert_eq!(decode(bytes), vec![Input::Key(key)], "{bytes:?}");
    }
    // Every legacy control binding has an equivalent kitty encoding.
    for ch in 'a'..='z' {
        let kitty = format!("\x1b[{};5u", ch as u32);
        assert_eq!(decode(kitty.as_bytes()), vec![Input::Key(Key::control(ch))]);
    }
}

/// Ctrl+Up, Down, PageUp, PageDown, Home and End reach the history bindings from an xterm
/// terminal and from a kitty one, which sends the same keys as private-use numbers.
#[test]
fn ctrl_navigation_keys_decode_from_legacy_and_kitty_forms() {
    for (bytes, code) in [
        (b"\x1b[1;5A".as_slice(), Code::Up),
        (b"\x1b[1;5B", Code::Down),
        (b"\x1b[5;5~", Code::PageUp),
        (b"\x1b[6;5~", Code::PageDown),
        (b"\x1b[1;5H", Code::Home),
        (b"\x1b[1;5F", Code::End),
        (b"\x1b[57352;5u", Code::Up),
        (b"\x1b[57353;5u", Code::Down),
        (b"\x1b[57354;5u", Code::PageUp),
        (b"\x1b[57355;5u", Code::PageDown),
        (b"\x1b[57356;5u", Code::Home),
        (b"\x1b[57357;5u", Code::End),
    ] {
        let expected = Key {
            code,
            shift: false,
            alt: false,
            control: true,
            repeat: false,
        };

        assert_eq!(decode(bytes), vec![Input::Key(expected)], "{bytes:?}");
    }
}

/// A terminal cannot send Alt+`[`: `ESC [` begins every arrow and function
/// key, so the pair waits for a sequence that never comes. Any other
/// character after `ESC` is Alt held with it, so a chord has a key to bind.
#[test]
fn alt_bracket_waits_for_a_sequence_and_another_character_is_alt() {
    let mut decoder = Decoder::default();
    decoder.push(b"\x1b[");
    assert!(
        decoder.next(false).is_none(),
        "the start of a sequence may still be one"
    );
    assert!(
        decoder.next(true).is_none(),
        "and flushed, it is no key either"
    );

    // The two keys the sessions step with, in every form a terminal sends a
    // character with Alt held: the legacy pair, kitty's `CSI CODE;MOD u`, and
    // xterm's modifyOtherKeys `CSI 27;MOD;CODE~`.
    for (bytes, ch) in [
        (b"\x1b,".as_slice(), ','),
        (b"\x1b.", '.'),
        (b"\x1b[44;3u", ','),
        (b"\x1b[46;3u", '.'),
        (b"\x1b[27;3;44~", ','),
        (b"\x1b[27;3;46~", '.'),
    ] {
        let expected = Key {
            alt: true,
            ..Key::new(Code::Char(ch))
        };

        assert_eq!(decode(bytes), vec![Input::Key(expected)], "{bytes:?}");
    }
}

/// Kitty's event types say a key is held rather than pressed anew, and a key
/// that came up is what its press already said: the release is dropped as it is
/// decoded, so no editor and no binding hears of one.
#[test]
fn kitty_event_types_mark_a_repeat_and_drop_a_release() {
    for (bytes, key) in [
        // A press is the key every other terminal sends, and an event type this
        // protocol does not name is taken for one too.
        (b"\x1b[1;1:1A".as_slice(), Key::new(Code::Up)),
        (b"\x1b[1;1:9A", Key::new(Code::Up)),
        (
            b"\x1b[1;1:2A",
            Key {
                repeat: true,
                ..Key::new(Code::Up)
            },
        ),
        (
            b"\x1b[57352;1:2u",
            Key {
                repeat: true,
                ..Key::new(Code::Up)
            },
        ),
        (
            b"\x1b[99;5:2u",
            Key {
                repeat: true,
                ..Key::control('c')
            },
        ),
        (
            b"\x1b[97;1:2u",
            Key {
                repeat: true,
                ..Key::new(Code::Char('a'))
            },
        ),
    ] {
        assert_eq!(decode(bytes), vec![Input::Key(key)], "{bytes:?}");
    }

    // Every key a terminal reports a press of, it reports the coming up of as
    // well: arrows, functional keys and letters, in every form the decoder knows.
    for bytes in [
        b"\x1b[1;1:3A".as_slice(),
        b"\x1b[1;5:3B",
        b"\x1b[57352;1:3u",
        b"\x1b[99;5:3u",
        b"\x1b[97;1:3u",
        b"\x1b[27;1:3u",
        b"\x1b[13;1:3u",
        b"\x1b[9;1:3u",
        b"\x1b[3;1:3~",
        b"\x1b[27;2:3;13~",
    ] {
        assert_eq!(decode(bytes), Vec::<Input>::new(), "{bytes:?}");
    }

    // What a held key sends between its press and its coming up is the one key.
    assert_eq!(
        decode(b"\x1b[1;1:1A\x1b[1;1:3A\x1b[1;1:2A"),
        vec![
            Input::Key(Key::new(Code::Up)),
            Input::Key(Key {
                repeat: true,
                ..Key::new(Code::Up)
            }),
        ]
    );
}

/// The kitty functional block carries the keys an xterm sends as arrow and tilde sequences.
#[test]
fn kitty_functional_keys_decode_as_the_keys_an_xterm_sends() {
    for (code, expected) in [
        (57344, Code::Esc),
        (57345, Code::Enter),
        (57346, Code::Tab),
        (57347, Code::Backspace),
        // Insert has no `Code`, so it stays a key the UI has no use for.
        (57348, Code::Other),
        (57349, Code::Delete),
        (57350, Code::Left),
        (57351, Code::Right),
        (57352, Code::Up),
        (57353, Code::Down),
        (57354, Code::PageUp),
        (57355, Code::PageDown),
        (57356, Code::Home),
        (57357, Code::End),
    ] {
        let kitty = format!("\x1b[{code}u");

        assert_eq!(
            decode(kitty.as_bytes()),
            vec![Input::Key(Key::new(expected))],
            "{code}"
        );
    }
}

/// Ctrl+_ comes as 0x1f, the byte above the letters, and is a key of its own:
/// the draft's undo, where Ctrl+Z keeps the byte the terminal takes to
/// suspend.
#[test]
fn ctrl_underscore_is_a_key_of_its_own_and_ctrl_z_stays_the_terminals() {
    for (bytes, key) in [
        (b"\x1f".as_slice(), Key::control('_')),
        (b"\x1b[95;5u", Key::control('_')),
        (b"\x1a", Key::control('z')),
    ] {
        assert_eq!(decode(bytes), vec![Input::Key(key)], "{bytes:?}");
    }
}

#[test]
fn escape_uses_injected_expiry() {
    let mut decoder = Decoder::default();
    decoder.push(b"\x1b");
    assert!(decoder.next(false).is_none());
    assert!(decoder.waiting());
    assert_eq!(decoder.next(true), Some(Input::Key(Key::new(Code::Esc))));
    assert!(decoder.next(true).is_none());
}

#[test]
fn multiline_paste_is_atomic_and_limit_is_exact() {
    assert_eq!(
        decode(b"\x1b[200~yes\nno\x1b[201~"),
        vec![Input::Paste("yes\nno".into())]
    );
    for length in [decoder::PASTE_LIMIT, decoder::PASTE_LIMIT + 1] {
        let mut decoder = Decoder::default();
        decoder.push(b"\x1b[200~");
        assert!(decoder.next(false).is_none());
        let chunk = [b'x'; 4096];
        for _ in 0..length / chunk.len() {
            decoder.push(&chunk);
            assert!(decoder.next(false).is_none());
        }
        decoder.push(&chunk[..length % chunk.len()]);
        assert!(decoder.next(false).is_none());
        // The end marker may itself cross reads.
        decoder.push(b"\x1b[20");
        assert!(decoder.next(false).is_none());
        decoder.push(b"1~");
        if length == decoder::PASTE_LIMIT {
            assert_eq!(decoder.next(false), Some(Input::Paste("x".repeat(length))));
        } else {
            assert!(decoder.next(false).is_none());
        }
        decoder.push(b"z");
        assert_eq!(
            decoder.next(false),
            Some(Input::Key(Key::new(Code::Char('z'))))
        );
    }
}

#[test]
fn overlong_sequence_drops_through_terminator() {
    let mut decoder = Decoder::default();
    decoder.push(b"\x1b[");
    for _ in 0..128 {
        decoder.push(b"12345678");
        assert!(decoder.next(false).is_none());
    }
    decoder.push(b"uy");
    assert_eq!(
        decoder.next(false),
        Some(Input::Key(Key::new(Code::Char('y'))))
    );
    assert!(decoder.next(false).is_none());
    assert!(decode(format!("\x1b[{}u", "1".repeat(100)).as_bytes()).is_empty());
}

fn frame(size: (u16, u16), texts: &[&str]) -> Frame {
    let lines: Vec<_> = texts
        .iter()
        .map(|text| Line::new(Style::Text, text))
        .collect();
    Frame::new(size, &lines, None, &Theme::default()).unwrap()
}

#[test]
fn painter_minimizes_rows_and_invalidates_on_resize() {
    let old = frame((10, 2), &["alpha", "beta"]);
    assert!(
        frame((10, 2), &["alpha", "beta"])
            .diff(Some(&old))
            .is_empty()
    );
    let bytes = frame((10, 2), &["alpha", "gamma"]).diff(Some(&old));
    let text = String::from_utf8(bytes).unwrap();
    assert!(!text.contains("\x1b[1;1H"));
    assert!(text.contains("\x1b[2;1H"));
    assert!(text.contains("gamma"));
    assert_eq!(text.matches("\x1b[?2026h").count(), 1);
    assert_eq!(text.matches("\x1b[?2026l").count(), 1);
    let text = String::from_utf8(frame((11, 2), &["alpha", "beta"]).diff(Some(&old))).unwrap();
    assert!(text.contains("\x1b[1;1H"));
    assert!(text.contains("\x1b[2;1H"));
}

#[test]
fn a_full_row_keeps_its_last_cell_but_a_short_row_is_cleared() {
    // Autowrap is off while a frame draws: after the last cell of a full row
    // the cursor still stands on it, and an erase from there would take the
    // cell back. A short row has cells after the cursor for the erase.
    let full = String::from_utf8(self::frame((4, 1), &["abcd"]).diff(None)).unwrap();
    assert!(full.contains("abcd"), "{full:?}");
    assert!(!full.contains("\x1b[K"), "{full:?}");
    let short = String::from_utf8(self::frame((4, 1), &["ab"]).diff(None)).unwrap();
    assert!(short.contains("ab"), "{short:?}");
    assert!(short.contains("\x1b[K"), "{short:?}");
}

#[test]
fn painter_sanitizes_even_raw_lines_and_preserves_columns() {
    let lines = [Line::raw(Style::Text, "a\x1b[2J\n\r\t\u{009b}b".into())];
    let frame = Frame::new((80, 1), &lines, None, &Theme::default()).unwrap();
    let text = String::from_utf8(frame.diff(None)).unwrap();
    assert!(!text.contains("\x1b[2J"));
    assert!(!text.contains(['\n', '\r', '\t', '\u{009b}']));
    let text = String::from_utf8(self::frame((4, 1), &["界e\u{301}xy"]).diff(None)).unwrap();
    assert!(text.contains("界e\u{301}x"));
    assert!(!text.contains('y'));
    let text = String::from_utf8(self::frame((1, 1), &["界"]).diff(None)).unwrap();
    assert!(!text.contains('界'));
}

#[test]
fn a_papered_row_states_its_ground_across_the_width() {
    let mut colors = Theme::default();
    colors.set(
        Style::Paper,
        Look {
            fg: Some(Color::Rgb(1, 2, 3)),
            bg: Some(Color::Rgb(4, 5, 6)),
            ..Look::default()
        },
    );
    let lines = [Line::new(Style::Prompt, "hi").on(Some(Style::Paper))];
    let frame = Frame::new((8, 1), &lines, None, &colors).unwrap();
    let text = String::from_utf8(frame.diff(None)).unwrap();

    // The words take the paper's ink, and its background runs to the edge.
    assert!(text.contains("38;2;1;2;3"), "{text:?}");
    assert!(text.contains("48;2;4;5;6m\x1b[K"), "{text:?}");

    // A row that fills the width has nothing to erase: its cells borrow the
    // same ground, to the last one.
    let frame = Frame::new((2, 1), &lines, None, &colors).unwrap();
    let text = String::from_utf8(frame.diff(None)).unwrap();
    assert!(text.contains("48;2;4;5;6m"), "{text:?}");
    assert!(!text.contains("\x1b[K"), "{text:?}");
}

/// Without colors the paper names no ground, so nothing reverses the row
/// under a selection: the selection keeps its underline, which is what keeps
/// it visible where a file sets a paper apart with a background.
#[test]
fn a_selection_on_a_paper_row_stays_visible_without_colors() {
    let theme = Env::new(Some(std::ffi::OsStr::new("1")), None).theme(&Theme::default());
    let lines = [Line {
        spans: vec![
            Span::of(Style::Text, "ab"),
            Span::of(Style::Selection, "cd"),
            Span::of(Style::Text, "ef"),
        ],
        paper: Some(Style::Paper),
        dim: false,
    }];
    let frame = Frame::new((6, 1), &lines, None, &theme).unwrap();
    let text = String::from_utf8(frame.diff(None)).unwrap();

    // Without colors, the paper ground reverses the row, and the selection
    // adds underline so it stays distinct on the reversed paper.
    assert!(
        text.contains("\x1b[0;7mab\x1b[0;4;7mcd\x1b[0;7mef"),
        "{text:?}"
    );
}

#[test]
fn painter_styles_use_palette_and_caret_is_row_column() {
    let mut colors = Theme::default();
    colors.set(
        Style::Heading,
        Look {
            fg: Some(Color::Rgb(1, 2, 3)),
            ..Look::default()
        },
    );
    let lines = [Line {
        spans: vec![
            Span::of(Style::Muted, "s"),
            Span::of(Style::Heading, "a"),
            Span::of(Style::StrongEmphasis, "b"),
        ],
        paper: None,
        dim: false,
    }];
    let frame = Frame::new((8, 2), &lines, Some((1, 3)), &colors).unwrap();
    let text = String::from_utf8(frame.diff(None)).unwrap();
    assert!(text.contains("38;5;8"));
    assert!(text.contains("38;2;1;2;3"));
    assert!(text.contains(";1;3m"));
    assert!(text.contains("\x1b[2;4H\x1b[?25h"));
    let same = Frame::new((8, 2), &lines, None, &colors).unwrap();
    let text = String::from_utf8(same.diff(Some(&frame))).unwrap();
    assert!(!text.contains("\x1b[1;1H"));
    assert!(text.contains("\x1b[?25l"));
}

/// The three steps of the shine are SGR any sixteen-color terminal carries:
/// bright black, white, and bright white bold.
#[test]
fn painter_draws_the_shine_in_the_first_sixteen_colors() {
    let lines = [Line {
        spans: vec![
            Span::of(Style::ShineBase, "b"),
            Span::of(Style::ShineEdge, "e"),
            Span::of(Style::ShineCore, "c"),
        ],
        paper: None,
        dim: false,
    }];
    let frame = Frame::new((3, 1), &lines, None, &Theme::default()).unwrap();
    let text = String::from_utf8(frame.diff(None)).unwrap();

    // 8 is 90, 7 is 37 and 15 is 97: the palette entries of plain ANSI.
    assert!(text.contains("\x1b[0;38;5;8;2mb"), "{text:?}");
    assert!(text.contains("\x1b[0;38;5;7me"), "{text:?}");
    assert!(text.contains("\x1b[0;38;5;15;1mc"), "{text:?}");
}

#[test]
fn painter_applies_sgr_dim_to_dimmed_rows_and_preserves_undimmed_rows() {
    let colors = Theme::default();
    let lines = [
        Line::new(Style::Text, "quiet").dimmed(true),
        Line::new(Style::Prompt, "loud").on(Some(Style::Paper)),
        Line::new(Style::Prompt, "faint")
            .on(Some(Style::Paper))
            .dimmed(true),
    ];
    let frame = Frame::new((10, 3), &lines, None, &colors).unwrap();
    let text = String::from_utf8(frame.diff(None)).unwrap();

    assert!(text.contains("\x1b[1;1H\x1b[0;2mquiet"), "{text:?}");
    assert!(
        text.contains("\x1b[2;1H\x1b[0;38;5;15;48;5;236mloud"),
        "{text:?}"
    );
    assert!(
        text.contains("\x1b[3;1H\x1b[0;38;5;15;48;5;236;2mfaint"),
        "{text:?}"
    );
}

struct Pty {
    master: File,
    slave: File,
}

impl Pty {
    fn new() -> Self {
        let mut master = -1;
        let mut slave = -1;
        let mut size = libc::winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: descriptor pointers and winsize are valid; no name or termios requested.
        assert_eq!(
            // SAFETY: descriptor pointers and winsize are valid.
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    // macOS takes the size as `*mut`, Linux as `*const`: a raw
                    // `mut` pointer is the one spelling both accept.
                    &raw mut size,
                )
            },
            0
        );
        // SAFETY: openpty returned two newly owned descriptors.
        unsafe {
            Self {
                master: File::from_raw_fd(master),
                slave: File::from_raw_fd(slave),
            }
        }
    }

    /// Takes the bytes already written to this terminal, with a fixed output bound.
    fn output(&self) -> String {
        assert_ne!(
            // SAFETY: the master is live; nonblocking reads never wait for future output.
            unsafe { libc::fcntl(self.master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) },
            -1
        );
        let mut bytes = Vec::new();
        let result = (&self.master).take(65_537).read_to_end(&mut bytes);
        if let Err(error) = result {
            assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        }
        assert!(bytes.len() <= 65_536);

        String::from_utf8(bytes).unwrap()
    }

    fn modes(&self) -> libc::termios {
        // SAFETY: storage is filled by tcgetattr before use.
        let mut modes = unsafe { std::mem::zeroed() };
        // SAFETY: slave is live and modes points to writable storage.
        assert_eq!(
            // SAFETY: slave and modes are live.
            unsafe { libc::tcgetattr(self.slave.as_raw_fd(), &mut modes) },
            0
        );
        modes
    }

    fn terminal(&self) -> Terminal {
        Terminal::on_tty(self.slave.try_clone().unwrap(), None, |terminal| {
            terminal.write(ENTER)
        })
        .unwrap()
    }
}

fn same_modes(a: libc::termios, b: libc::termios) {
    // The driver sets PENDIN when canonical input needs reprocessing; it is not a mode.
    assert_eq!(a.c_lflag & !libc::PENDIN, b.c_lflag & !libc::PENDIN);
    assert_eq!(a.c_iflag, b.c_iflag);
    assert_eq!(a.c_oflag, b.c_oflag);
    assert_eq!(a.c_cflag, b.c_cflag);
    assert_eq!(a.c_cc, b.c_cc);
}

/// Each entered mode is left once, in order, including after failed entry or a signal.
fn modes_balanced(pty: &Pty, cycles: usize) {
    let output = pty.output();
    assert!(!output.contains("\x1b[?1003h"));

    for (enter, leave) in [
        ("\x1b[?1049h", "\x1b[?1049l"),
        ("\x1b[?2004h", "\x1b[?2004l"),
        ("\x1b[?1004h", "\x1b[?1004l"),
        ("\x1b[?1000h", "\x1b[?1000l"),
        ("\x1b[?1002h", "\x1b[?1002l"),
        ("\x1b[?1006h", "\x1b[?1006l"),
        ("\x1b[>3u", "\x1b[<1u"),
        ("\x1b[22;0t", "\x1b[23;0t"),
    ] {
        assert_eq!(output.matches(enter).count(), cycles, "{output:?}");
        assert_eq!(output.matches(leave).count(), cycles, "{output:?}");
        let mut rest = output.as_str();
        for _ in 0..cycles {
            let (_, after_enter) = rest.split_once(enter).unwrap();
            let (active, after_leave) = after_enter.split_once(leave).unwrap();
            assert!(!active.contains(enter), "{output:?}");
            rest = after_leave;
        }
    }
}

#[test]
fn drop_and_unwind_restore_pty_modes() {
    let pty = Pty::new();
    let before = pty.modes();
    let terminal = pty.terminal();
    assert_eq!(pty.modes().c_lflag & libc::ICANON, 0);
    drop(terminal);
    same_modes(before, pty.modes());
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            let _terminal = pty.terminal();
            panic!("test unwind");
        }))
        .is_err()
    );
    same_modes(before, pty.modes());
    modes_balanced(&pty, 2);
}

#[test]
fn halfway_enter_failure_restores_pty_modes() {
    let pty = Pty::new();
    let before = pty.modes();
    let result = Terminal::on_tty(pty.slave.try_clone().unwrap(), None, |terminal| {
        assert_eq!(pty.modes().c_lflag & libc::ICANON, 0);
        terminal.write(ENTER)?;
        Err(Error::new("InjectedEnterFailure"))
    });
    assert!(matches!(result, Err(error) if error.name() == "InjectedEnterFailure"));
    same_modes(before, pty.modes());
    modes_balanced(&pty, 1);
}

#[test]
fn discard_drops_kernel_and_decoder_bytes_but_not_later_input() {
    let mut pty = Pty::new();
    let mut terminal = pty.terminal();
    terminal.decoder.push(b"old");
    pty.master.write_all(b"before").unwrap();
    // Synchronize driver delivery before flushing, without a sleep or a clock.
    let mut ready = pollfd(terminal.fd());
    // SAFETY: initialized pollfd, wait for the already-written bytes.
    assert_eq!(unsafe { libc::poll(&mut ready, 1, -1) }, 1);
    terminal.discard_input().unwrap();
    assert!(terminal.decoder.next(false).is_none());
    let mut bytes = [0u8; 32];
    // SAFETY: live nonblocking slave and writable buffer.
    assert_eq!(
        // SAFETY: live nonblocking slave and writable buffer.
        unsafe { libc::read(terminal.fd(), bytes.as_mut_ptr().cast(), bytes.len()) },
        -1
    );
    assert_eq!(io::Error::last_os_error().kind(), io::ErrorKind::WouldBlock);
    pty.master.write_all(b"after").unwrap();
    let (wake, _writer) = std::os::unix::net::UnixStream::pair().unwrap();
    let inputs = terminal.wait(Some(wake.as_fd()), None).unwrap();
    assert_eq!(inputs, decode(b"after"));
}

#[test]
fn wait_reports_wake_and_resize_and_keeps_batch_bounded() {
    let mut pty = Pty::new();
    let mut terminal = pty.terminal();
    let (wake, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
    writer.write_all(b"!").unwrap();
    assert_eq!(
        terminal.wait(Some(wake.as_fd()), None).unwrap(),
        vec![Input::Woken]
    );
    let size = libc::winsize {
        ws_row: 30,
        ws_col: 100,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: live slave and initialized winsize, TIOCSWINSZ reads the value.
    assert_eq!(
        // SAFETY: live slave and initialized winsize.
        unsafe { libc::ioctl(terminal.fd(), libc::TIOCSWINSZ, &size) },
        0
    );
    assert_eq!(
        terminal.wait(Some(wake.as_fd()), None).unwrap(),
        vec![Input::Resize {
            width: 100,
            height: 30
        }]
    );
    pty.master.write_all(&[b'a'; 512]).unwrap();
    // Decoder buffering can be tested independently of OS read chunking.
    terminal.decoder.push(&[b'a'; 512]);
    assert_eq!(
        terminal.wait(Some(wake.as_fd()), None).unwrap().len(),
        MAX_BATCH
    );
}

/// A signal to end gives the terminal back and waits: what the caller holds
/// is kept before the process ends with it, and nothing is dropped for a
/// hangup that arrives while the terminal is still the person's.
#[test]
fn handled_termination_restores_before_forwarding_to_process() {
    use std::sync::atomic::{AtomicI32, Ordering};
    static FORWARDED: AtomicI32 = AtomicI32::new(0);
    extern "C" fn handled(signal: i32) {
        FORWARDED.store(signal, Ordering::SeqCst);
    }
    struct Previous(i32, libc::sighandler_t);
    impl Drop for Previous {
        fn drop(&mut self) {
            // SAFETY: put back the process disposition saved by this test.
            unsafe {
                libc::signal(self.0, self.1);
            }
        }
    }
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: this test alone installs signal handlers in this test binary.
        let previous = Previous(signal, unsafe {
            libc::signal(signal, handled as *const () as usize)
        });
        let pty = Pty::new();
        let before = pty.modes();
        let mut terminal = Terminal::on_tty(
            pty.slave.try_clone().unwrap(),
            Some(Signals::install().unwrap()),
            |terminal| terminal.write(ENTER),
        )
        .unwrap();
        FORWARDED.store(0, Ordering::SeqCst);
        // SAFETY: our signal handler captures this signal for tty-loop dispatch.
        assert_eq!(unsafe { libc::raise(signal) }, 0);
        let (wake, _writer) = std::os::unix::net::UnixStream::pair().unwrap();
        assert!(
            matches!(terminal.wait(Some(wake.as_fd()), None), Err(error) if error.name() == "TerminalInterrupted")
        );
        // The terminal is the shell's again, and the signal has not gone on:
        // whoever holds it keeps what it has first.
        same_modes(before, pty.modes());
        assert_eq!(FORWARDED.load(Ordering::SeqCst), 0);

        terminal.end();
        assert_eq!(FORWARDED.load(Ordering::SeqCst), signal);
        drop(terminal);
        modes_balanced(&pty, 1);
        drop(previous);
    }
}

#[test]
fn painter_line_bound_is_explicit_not_silent_truncation() {
    let limit = 16 * 4;
    let lines = [Line::new(Style::Text, &"x".repeat(limit))];
    assert!(Frame::new((4, 1), &lines, None, &Theme::default()).is_ok());
    let lines = [Line::new(Style::Text, &"x".repeat(limit + 1))];
    assert!(
        matches!(Frame::new((4, 1), &lines, None, &Theme::default()), Err(error) if error.name() == "TerminalLineLimit")
    );
}

/// Focus reports survive read boundaries and do not become keys or escape from a paste.
#[test]
fn focus_reports_are_decoded_as_occurrences_across_every_byte_boundary() {
    let bytes = b"\x1b[Ia\x1b[O\x1b[200~\x1b[I\x1b[O\x1b[201~";
    let expected = vec![
        Input::Focused(true),
        Input::Key(Key::new(Code::Char('a'))),
        Input::Focused(false),
        Input::Paste("\x1b[I\x1b[O".into()),
    ];

    for split in 0..=bytes.len() {
        let mut decoder = Decoder::default();
        decoder.push(&bytes[..split]);
        let mut inputs: Vec<_> = std::iter::from_fn(|| decoder.next(false)).collect();
        decoder.push(&bytes[split..]);
        inputs.extend(std::iter::from_fn(|| decoder.next(false)));

        assert_eq!(inputs, expected, "split {split}");
    }
}

/// Resuming reenters focus reporting and leaving balances both entries.
#[test]
fn resumed_terminal_modes_are_balanced_after_leaving() {
    let pty = Pty::new();
    let before = pty.modes();
    let mut terminal = pty.terminal();
    terminal.restore();
    same_modes(before, pty.modes());
    terminal.resume().unwrap();
    assert_eq!(pty.modes().c_lflag & libc::ICANON, 0);
    drop(terminal);

    same_modes(before, pty.modes());
    modes_balanced(&pty, 2);
}

fn ring(title: &str, body: &str) -> Ring {
    Ring {
        session: None,
        title: title.into(),
        body: body.into(),
    }
}

/// A ring cannot inject terminal controls, exceed 200 characters or be read
/// as another command, and goes through tmux to the terminal outside.
#[test]
fn a_ring_is_a_bell_and_a_bounded_control_free_osc_message() {
    let both = [How::Desktop, How::Bell];
    let text = format!("x\x07\x1b\r\n\u{009b}\u{202e}-{}tail", "界".repeat(194));

    assert_eq!(
        report::ring(&ring("fix", &text), &both, false),
        format!("\x07\x1b]9;fix: x-{}\x1b\\", "界".repeat(193))
    );
    assert_eq!(report::ring(&ring("a", "b"), &[How::Bell], true), "\x07");
    assert_eq!(
        report::ring(&ring("a", "b"), &[How::Desktop], true),
        "\x1bPtmux;\x1b\x1b]9;a: b\x07\x1b\\"
    );
    assert_eq!(
        report::ring(&ring("4;1;50", "b"), &[How::Desktop], false),
        "\x1b]9; 4;1;50: b\x1b\\"
    );
    assert_eq!(report::ring(&ring("a", "b"), &[], false), "");
}

fn record(id: Option<&str>, state: State) -> Record {
    Record {
        id: id.map(str::to_owned),
        state,
        title: "t".into(),
        message: None,
    }
}

/// Status is said once for each change, and leaving takes all of it back.
#[test]
fn a_status_is_reported_when_it_changes_and_cleared_on_the_way_out() {
    let pty = Pty::new();
    let mut terminal = pty.terminal();
    pty.output();

    terminal.report(&[record(None, State::Working)]).unwrap();
    let said = "\x1b]7501;state=working:app=lh:title=dA==\x1b\\";
    assert_eq!(pty.output(), said);
    terminal.report(&[record(None, State::Working)]).unwrap();
    assert!(pty.output().is_empty());

    terminal
        .report(&[
            record(None, State::Working),
            record(Some("a b"), State::Blocked),
        ])
        .unwrap();
    assert_eq!(
        pty.output(),
        "\x1b]7501;state=blocked:kind=permission:app=lh:title=dA==:id=a-b\x1b\\"
    );

    drop(terminal);
    assert!(pty.output().contains("\x1b]7501;state=clear\x1b\\"));
}

/// Clearing a record clears what is beneath it, so what stays is said again.
#[test]
fn a_record_that_outlives_the_one_above_it_is_said_again() {
    let mut told = report::Reported::default();
    let (a, b) = (
        record(Some("a"), State::Done),
        record(Some("a/b"), State::Working),
    );
    told.change(&[a, b.clone()]);

    assert_eq!(
        told.change(&[b]),
        "\x1b]7501;state=clear:id=a\x1b\\\x1b]7501;state=working:app=lh:title=dA==:id=a/b\x1b\\"
    );
}

/// Window titles use OSC 2, cannot inject controls, and count Unicode characters, not bytes.
#[test]
fn titles_are_sanitized_and_bounded_before_being_written() {
    let pty = Pty::new();
    let mut terminal = pty.terminal();
    pty.output();
    let text = format!("fix\x07\x1b\r\n\t\u{009b}\u{009c}-{}tail", "界".repeat(196));

    terminal.title(&text).unwrap();

    assert_eq!(
        pty.output(),
        format!("\x1b]2;fix-{}\x1b\\", "界".repeat(196))
    );
}

/// Identical displayed titles are not rewritten, but a different title is sent at once.
#[test]
fn only_changes_to_the_written_title_emit_an_osc_sequence() {
    let pty = Pty::new();
    let mut terminal = pty.terminal();
    pty.output();
    terminal.title("fix-login · thinking").unwrap();
    assert_eq!(pty.output(), "\x1b]2;fix-login · thinking\x1b\\");

    terminal.title("fix-login · thinking").unwrap();
    terminal.title("fix-login\x07 · thinking").unwrap();
    assert!(pty.output().is_empty());

    terminal.title("(2) fix-login · thinking").unwrap();
    assert_eq!(pty.output(), "\x1b]2;(2) fix-login · thinking\x1b\\");
}

/// Restoring pops the saved title and a resume writes the same application title again.
#[test]
fn resume_rewrites_the_title_after_restoring_the_terminals_own_title() {
    let pty = Pty::new();
    let mut terminal = pty.terminal();
    assert!(pty.output().contains("\x1b[22;0t"));
    terminal.title("fix-login").unwrap();
    pty.output();

    terminal.restore();
    terminal.resume().unwrap();
    terminal.title("fix-login").unwrap();
    let output = pty.output();
    let (_, after_pop) = output.split_once("\x1b[23;0t").unwrap();
    let (_, after_push) = after_pop.split_once("\x1b[22;0t").unwrap();
    assert!(after_push.ends_with("\x1b]2;fix-login\x1b\\"));

    drop(terminal);
    assert!(pty.output().ends_with("\x1b[23;0t\x1b[?1049l"));
}

/// Press, drag, release and wheel survive split reads and use zero-based cell
/// coordinates.
#[test]
fn sgr_mouse_reports_decode_at_every_read_boundary() {
    use lh_front::keys::MouseKind;

    for (report, kind, column, row) in [
        ("\x1b[<0;12;3M", MouseKind::Press, 11, 2),
        ("\x1b[<32;12;3M", MouseKind::Drag, 11, 2),
        ("\x1b[<0;12;3m", MouseKind::Release, 11, 2),
        ("\x1b[<64;1;1M", MouseKind::WheelUp, 0, 0),
        ("\x1b[<65;65535;65535M", MouseKind::WheelDown, 65534, 65534),
        // Shift, Alt and Ctrl say what the person held, not what happened.
        ("\x1b[<4;7;8M", MouseKind::Press, 6, 7),
        ("\x1b[<8;7;8M", MouseKind::Press, 6, 7),
        ("\x1b[<16;7;8M", MouseKind::Press, 6, 7),
        ("\x1b[<4;7;8m", MouseKind::Release, 6, 7),
        ("\x1b[<52;7;8M", MouseKind::Drag, 6, 7),
        ("\x1b[<68;7;8M", MouseKind::WheelUp, 6, 7),
        ("\x1b[<73;7;8M", MouseKind::WheelDown, 6, 7),
    ] {
        for split in 0..=report.len() {
            let mut decoder = Decoder::default();
            decoder.push(&report.as_bytes()[..split]);
            let mut inputs: Vec<_> = std::iter::from_fn(|| decoder.next(false)).collect();
            decoder.push(&report.as_bytes()[split..]);
            inputs.extend(std::iter::from_fn(|| decoder.next(false)));

            assert_eq!(inputs, [Input::Mouse(Mouse { kind, column, row })]);
        }
    }
}

/// Middle, right and extra buttons, a wheel turned sideways, a release of
/// nothing and malformed coordinates never become input.
#[test]
fn unsupported_mouse_reports_are_dropped_without_losing_the_next_key() {
    for report in [
        // A middle button, a right one, and the release of neither.
        "<1;1;1M",
        "<2;1;1M",
        "<3;1;1M",
        "<33;1;1M",
        "<1;1;1m",
        // Buttons past the third, and a wheel turned sideways.
        "<128;1;1M",
        "<66;1;1M",
        "<67;1;1M",
        "<96;1;1M",
        // The wheel does not release, and a motion report is not a release.
        "<64;1;1m",
        "<32;1;1m",
        "<0;0;1M",
        "<0;1;0M",
        "<0;65536;1M",
        "<0;1;65536M",
        "<0;1M",
        "<0;1;1;1M",
        "<0;;1M",
        "<0;+1;1M",
    ] {
        assert_eq!(
            decode(format!("\x1b[{report}x").as_bytes()),
            decode(b"x"),
            "{report}"
        );
    }
    assert_eq!(
        decode(b"\x1b[200~\x1b[<0;1;1M\x1b[201~"),
        [Input::Paste("\x1b[<0;1;1M".into())]
    );
}

/// Clipboard messages encode all UTF-8 and control bytes as data inside OSC 52.
#[test]
fn clipboard_output_is_base64_wrapped_in_one_osc_52_sequence() {
    let pty = Pty::new();
    let mut terminal = pty.terminal();
    pty.output();

    terminal.copy("foo\n\x1b\x07").unwrap();
    assert_eq!(pty.output(), "\x1b]52;c;Zm9vChsH\x1b\\");
    terminal.copy("界").unwrap();
    assert_eq!(pty.output(), "\x1b]52;c;55WM\x1b\\");
}
