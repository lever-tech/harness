/// A bounded terminal model for validating actual cell writes in frames.
#[derive(Default)]
struct Screen {
    rows: Vec<Vec<char>>,
    /// The background each cell was last written in, as the SGR parameters
    /// that set it: empty for the terminal's own.
    background: Vec<Vec<String>>,
    /// The background the next cell written takes.
    pen: String,
    row: usize,
    column: usize,
    /// A sequence the last read cut in two.
    pending: Vec<u8>,
    /// Where in the output each row was last written, one past its first
    /// byte, so 0 says never: a row an earlier match already saw is not new.
    written: Vec<usize>,
}
/// Bounds of the frame oracle.
const SCREEN: (usize, usize) = (24, 120);

impl Screen {
    fn text_since(&self, since: usize) -> String {
        let rows: Vec<String> = (self.rows.iter().zip(&self.written))
            .filter(|(_, written)| **written > since)
            .map(|(row, _)| {
                let row: String = row.iter().collect();
                row.trim_end().to_owned()
            })
            .collect();
        rows.join("\n")
    }
    fn touch(&mut self, row: usize, at: usize) {
        self.written[row] = at + 1;
    }
    fn feed(&mut self, bytes: &[u8], base: usize) {
        self.rows.resize(SCREEN.0, vec![' '; SCREEN.1]);
        self.background
            .resize(SCREEN.0, vec![String::new(); SCREEN.1]);
        self.written.resize(SCREEN.0, 0);
        let mut all = std::mem::take(&mut self.pending);
        // The bytes a cut sequence left over began before this chunk.
        let start = base.saturating_sub(all.len());
        all.extend_from_slice(bytes);
        let mut at = 0;
        while at < all.len() {
            let Some(end) = sequence(&all[at..]) else {
                break;
            };
            match all[at] {
                0x1b => self.apply(&all[at..at + end], start + at),
                b'\r' => self.column = 0,
                b'\n' => self.row = (self.row + 1).min(SCREEN.0 - 1),
                0x08 => self.column = self.column.saturating_sub(1),
                0..=0x1f => {}
                _ => {
                    let text = std::str::from_utf8(&all[at..at + end]);
                    if let Some(ch) = text.ok().and_then(|s| s.chars().next()) {
                        let row = self.row;
                        let column = &mut self.column;
                        if *column < SCREEN.1 {
                            self.rows[row][*column] = ch;
                            self.background[row][*column] = self.pen.clone();
                            *column += 1;
                            self.touch(row, start + at);
                        }
                    }
                }
            }
            at += end;
        }
        self.pending = all[at..].to_vec();
    }
    /// A sequence at the start of the row: a move, a blank, a mode. `at` is
    /// where in the output it began.
    fn apply(&mut self, sequence: &[u8], at: usize) {
        let body = String::from_utf8_lossy(sequence);
        let Some(rest) = body.strip_prefix("\x1b[") else {
            return;
        };
        let (parameters, last) = match rest.char_indices().last() {
            Some((at, last)) => (&rest[..at], last),
            None => return,
        };
        let numbers: Vec<usize> = (parameters.split(';'))
            .filter_map(|number| number.parse().ok())
            .collect();
        match last {
            'H' | 'f' => {
                self.row = numbers.first().copied().unwrap_or(1).saturating_sub(1);
                self.column = numbers.get(1).copied().unwrap_or(1).saturating_sub(1);
                self.row = self.row.min(SCREEN.0 - 1);
                self.column = self.column.min(SCREEN.1 - 1);
            }
            'K' => {
                // Erasing takes the background the pen holds, as xterm does.
                let pen = self.pen.clone();
                let row = self.row;
                for column in self.column..SCREEN.1 {
                    self.rows[row][column] = ' ';
                    self.background[row][column] = pen.clone();
                }
                self.touch(row, at);
            }
            'J' => {
                let pen = self.pen.clone();
                for row in &mut self.rows {
                    row.fill(' ');
                }
                for row in &mut self.background {
                    row.fill(pen.clone());
                }
                for row in 0..SCREEN.0 {
                    self.touch(row, at);
                }
            }
            // A style: the background is what a row of the user's message is
            // read by.
            'm' => {
                let mut at = 0;
                while at < numbers.len() {
                    match numbers[at] {
                        0 | 49 => self.pen.clear(),
                        40..=47 | 100..=107 => self.pen = numbers[at].to_string(),
                        48 => {
                            let end = match numbers.get(at + 1) {
                                Some(5) => (at + 2).min(numbers.len() - 1),
                                Some(2) => (at + 4).min(numbers.len() - 1),
                                _ => at,
                            };
                            self.pen = numbers[at..=end]
                                .iter()
                                .map(usize::to_string)
                                .collect::<Vec<_>>()
                                .join(";");
                            at = end;
                        }
                        _ => {}
                    }
                    at += 1;
                }
            }
            'A' => {
                self.row = self
                    .row
                    .saturating_sub(numbers.first().copied().unwrap_or(1))
            }
            'B' => {
                self.row = (self.row + numbers.first().copied().unwrap_or(1)).min(SCREEN.0 - 1);
            }
            'C' => {
                self.column =
                    (self.column + numbers.first().copied().unwrap_or(1)).min(SCREEN.1 - 1);
            }
            'D' => {
                self.column = self
                    .column
                    .saturating_sub(numbers.first().copied().unwrap_or(1))
            }
            // Leaving the alternate screen gives the other one back, which
            // this model does not keep: the rows it held stay.
            _ => {}
        }
    }
}

/// How many bytes the sequence at the start of `bytes` takes, or none when it
/// is not all there yet: a control sequence ends at its final byte, an operating
/// sequence at the bell, a character at its length.
fn sequence(bytes: &[u8]) -> Option<usize> {
    match *bytes.first()? {
        0x1b => match bytes.get(1)? {
            b'[' => (2..bytes.len())
                .find(|at| (0x40..=0x7e).contains(&bytes[*at]))
                .map(|at| at + 1),
            b']' => {
                let mut at = 2;
                while at < bytes.len() {
                    if bytes[at] == 0x07 {
                        return Some(at + 1);
                    }
                    if bytes[at] == 0x1b && bytes.get(at + 1) == Some(&b'\\') {
                        return Some(at + 2);
                    }
                    at += 1;
                }
                None
            }
            0x20..=0x2f => (2..bytes.len())
                .find(|at| (0x30..=0x7e).contains(&bytes[*at]))
                .map(|at| at + 1),
            _ => Some(2),
        },
        byte => {
            let length = match byte {
                0x00..=0x7f => 1,
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                _ => 4,
            };
            (bytes.len() >= length).then_some(length)
        }
    }
}

/// Complete synchronized intervals only. Call after an existing bounded PTY
/// barrier has observed the closing marker; never time or poll for a frame.
pub(crate) fn synchronized_frames(output: &str) -> Vec<&str> {
    const BEGIN: &str = "\x1b[?2026h";
    const END: &str = "\x1b[?2026l";
    let mut remaining = output;
    let mut frames = Vec::new();
    while let Some(start) = remaining.find(BEGIN) {
        remaining = &remaining[start..];
        let end = remaining.find(END).expect("complete synchronized frame") + END.len();
        frames.push(&remaining[..end]);
        remaining = &remaining[end..];
    }
    frames
}

/// Reuse the terminal parser's actual cell/erase writes. Cursor movement,
/// SGR, OSC and mode commands cannot inflate the distinct written-row count.
/// Mode presence is insufficient: EVERY cell write must be synchronized,
/// hidden and autowrap-disabled, before restoration and the closing marker.
pub(crate) fn frame_cell_writing_rows(frame: &str) -> usize {
    let mut screen = Screen::default();
    let (mut began, mut synchronized, mut hidden, mut wrap, mut restored) =
        (false, false, false, true, false);
    let bytes = frame.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        let length = sequence(&bytes[at..]).expect("complete frame token");
        let token = &bytes[at..at + length];
        match token {
            b"\x1b[?2026h" => {
                assert!(!began && !synchronized, "one synchronization start");
                began = true;
                synchronized = true;
            }
            b"\x1b[?25l" => {
                assert!(synchronized, "cursor hide is inside synchronization");
                hidden = true;
            }
            b"\x1b[?25h" => {
                assert!(synchronized, "final cursor state is inside synchronization");
                hidden = false;
            }
            b"\x1b[?7l" => {
                assert!(
                    synchronized && hidden && wrap && !restored,
                    "disable autowrap before drawing"
                );
                wrap = false;
            }
            b"\x1b[?7h" => {
                assert!(
                    synchronized && !wrap && !restored,
                    "restore autowrap after drawing"
                );
                wrap = true;
                restored = true;
            }
            b"\x1b[?2026l" => {
                assert!(
                    synchronized && wrap && restored,
                    "restore autowrap before closing synchronization"
                );
                synchronized = false;
            }
            _ => {}
        }
        screen.feed(token, at);
        if screen.written.iter().any(|written| *written == at + 1) {
            assert!(
                synchronized && hidden && !wrap && !restored,
                "cell write outside drawing modes at byte {at}"
            );
        }
        at += length;
    }
    assert!(
        began && !synchronized && wrap && restored,
        "complete balanced frame"
    );
    screen
        .written
        .iter()
        .filter(|written| **written != 0)
        .count()
}

#[test]
fn synchronized_frame_oracle_counts_cell_writes_not_cursor_positions_and_rejects_bad_order() {
    let valid = "\x1b[?2026h\x1b[?25l\x1b[?7l\x1b[2;1Hsame\x1b[2;1Hagain\x1b[3;1H\x1b[4;1H\x1b[?25h\x1b[?7h\x1b[?2026l";
    assert_eq!(
        frame_cell_writing_rows(valid),
        1,
        "repeated writes count once; cursor-only rows never count"
    );
    for invalid in [
        valid.replace("\x1b[?25l\x1b[?7l", "\x1b[?7l\x1b[?25l"),
        valid
            .replace("\x1b[?7l", "")
            .replace("\x1b[3;1H", "\x1b[?7l\x1b[3;1H"),
        valid
            .replace("\x1b[?7h", "")
            .replace("\x1b[2;1Hagain", "\x1b[?7h\x1b[2;1Hagain"),
        valid.replace("\x1b[?7h\x1b[?2026l", "\x1b[?2026l\x1b[?7h"),
        valid.replace("\x1b[?2026l", ""),
    ] {
        assert!(
            std::panic::catch_unwind(|| frame_cell_writing_rows(&invalid)).is_err(),
            "bad ordering must fail, not merely contain both modes"
        );
    }
    let erased = "\x1b[?2026h\x1b[?25l\x1b[?7l\x1b[5;1H\x1b[K\x1b[?25h\x1b[?7h\x1b[?2026l";
    assert_eq!(
        frame_cell_writing_rows(erased),
        1,
        "erasing cells is also a row write"
    );
}

#[cfg(test)]
mod grid {
    use super::*;

    /// A row written twice is new the second time: `until` reads from the
    /// byte its last match ended at, so a note drawn again is not the one
    /// already seen.
    #[test]
    fn a_note_written_twice_is_matched_twice() {
        let mut screen = Screen::default();
        screen.feed(b"note\r\n", 0);
        assert_eq!(screen.text_since(0), "note");
        // The match ended after the row's last cell: the row it saw is old.
        assert_eq!(screen.text_since(4), "");
        screen.feed(b"note\r\n", 6);
        assert_eq!(screen.text_since(4), "note", "the row written again is new");
        // A frame's rows are new together, and a row an earlier match saw is
        // not new again.
        let mut frame = Screen::default();
        frame.feed(b"\x1b[1;1Hone\x1b[2;1Htwo", 0);
        assert_eq!(frame.text_since(0), "one\ntwo");
        assert_eq!(frame.text_since(frame.written[0]), "two");
    }
}
