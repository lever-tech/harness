use lh_testkit::{HANG, Peer, events, response, write};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::fd::{AsRawFd, FromRawFd},
    os::unix::{ffi::OsStrExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Stdio},
    time::Duration,
};

pub(super) struct Pty {
    root: PathBuf,
    master: File,
    /// Held so the terminal outlives the child and stays readable.
    _slave: File,
    pub(super) child: Child,
    before: libc::termios,
    pub(super) output: String,
    /// The bytes of a character the last read cut in two, kept for the next:
    /// the output holds whole characters, as the terminal shows them.
    cut: Vec<u8>,
    /// What that output left on the screen: the rows an assertion reads when
    /// the child writes cell by cell rather than as one run of text.
    screen: Screen,
    /// Output before this offset has been matched; `until` searches after it.
    mark: usize,
    /// The screen's write count when `until` last matched.
    seen: usize,
}
impl Pty {
    pub(super) fn start(root: &Path, args: &[&str]) -> Self {
        Self::with_env(root, args, &[])
    }
    fn with_env(root: &Path, args: &[&str], env: &[(&str, &str)]) -> Self {
        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize {
            ws_row: 24,
            ws_col: 120,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: writable descriptor storage and a valid winsize. openpty returns
        // two new owned descriptors; no name buffer or termios input is supplied.
        assert_eq!(
            // SAFETY: descriptor outputs and optional winsize are valid; see above.
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    // `winsize` is mutable on some platforms and const on others;
                    // a raw pointer coerces to either without tripping lints.
                    &raw mut size,
                )
            },
            0
        );
        // SAFETY: successful openpty transferred ownership of these descriptors.
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        // SAFETY: valid owned descriptors, no pointer arguments. Do not inherit
        // the parent's master or spare slave across exec.
        unsafe {
            assert_eq!(
                libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC),
                0
            );
            assert_eq!(
                libc::fcntl(slave.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC),
                0
            );
            assert_eq!(
                libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK),
                0
            );
        }
        let editor = root.join("editor.sh");
        if !editor.exists() {
            fs::write(&editor, "printf 'from editor\\n' >> \"$1\"\n").unwrap();
        }
        let before = termios(&master);
        let mut command = crate::lh(root);
        command
            .args(args)
            .envs(env.iter().copied())
            .env("TERM", "xterm-256color")
            // The editor is shell text that receives the file as `$1`.
            .env("VISUAL", "sh \"$HOME/editor.sh\"")
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave.try_clone().unwrap()));
        // Give the child its own session and make the pty its controlling
        // terminal. Otherwise a program that opens `/dev/tty` reaches the test
        // runner's terminal.
        let slave_fd = slave.as_raw_fd();
        // SAFETY: setsid and TIOCSCTTY are async-signal-safe and allocate
        // nothing; `slave_fd` stays open across the fork until exec.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = crate::forked(&mut command);
        Self {
            root: root.to_owned(),
            master,
            _slave: slave,
            child,
            before,
            output: String::new(),
            cut: Vec::new(),
            screen: Screen::default(),
            mark: 0,
            seen: 0,
        }
    }
    pub(super) fn send(&mut self, input: &[u8]) {
        self.master.write_all(input).unwrap();
    }
    pub(super) fn read(&mut self) {
        let mut bytes = [0; 65536];
        loop {
            match self.master.read(&mut bytes) {
                Ok(0) => break,
                Ok(n) => {
                    self.cut.extend_from_slice(&bytes[..n]);
                    let whole = self.cut.len() - incomplete(&self.cut);
                    let text = String::from_utf8_lossy(&self.cut[..whole]).into_owned();
                    self.cut.drain(..whole);
                    // The screen reads the text the output holds, so its
                    // offsets are the output's.
                    let base = self.output.len();
                    self.output.push_str(&text);
                    self.screen.feed(text.as_bytes(), base);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                // Linux reports EIO once the child closed the terminal.
                Err(error) if error.raw_os_error() == Some(libc::EIO) => break,
                Err(error) => panic!("PTY read: {error}"),
            }
        }
    }
    /// The output's last 2048 characters, for a failure message.
    pub(super) fn tail(&self) -> &str {
        let at = self
            .output
            .char_indices()
            .rev()
            .nth(2047)
            .map_or(0, |(at, _)| at);
        &self.output[at..]
    }
    fn click_row(&mut self, text: &str) {
        let shown = self.shown();
        let row = shown.lines().position(|row| row.contains(text));
        let row = row.unwrap_or_else(|| panic!("no row {text:?}: {shown:?}"));
        self.send(format!("\x1b[<0;2;{}M", row + 1).as_bytes());
    }
    pub(super) fn shown(&mut self) -> String {
        self.read();
        self.screen.text()
    }

    /// Wait for `text` after the last match and move past it. The child writes
    /// a cell at a time, so a phrase it draws is not one run of bytes: an
    /// assertion about what is shown reads `shown` instead.
    #[track_caller]
    pub(super) fn until(&mut self, text: &str) {
        self.until_while(text, || {});
    }
    /// `until`, reading other terminals meanwhile with `pump`: a view whose
    /// terminal nobody reads stops at its next frame, before it reads a key.
    #[track_caller]
    pub(super) fn until_while(&mut self, text: &str, mut pump: impl FnMut()) {
        let mut matched = false;
        let found = lh_testkit::until(|| {
            pump();
            self.read();
            if !matched && let Some(end) = find(&self.output[self.mark..], text) {
                self.mark += end;
                self.seen = self.mark;
                matched = true;
            }
            // What the child drew a cell at a time is on one row whole, as
            // long as the row was written after the last match, which is the
            // byte the output had reached then: a row drawn in the same frame
            // as the match, after the matched text, is a new one.
            if !matched && self.screen.text_since(self.seen).contains(text) {
                self.seen = self.output.len();
                matched = true;
            }
            // The frame that drew it is read whole: the terminal hands it over
            // in pieces, and what the test checks next is the rest of it.
            matched && self.framed()
        });
        assert!(
            found,
            "missing {text:?}: {:?}\nscreen:\n{}",
            &self.output[self.mark..],
            self.screen.text()
        );
    }

    /// Wait until the top rule shows a phase: this view's own request, or a
    /// turn it follows. The spinner turns and the seconds move, so the row
    /// that carries the word is what a test names.
    pub(super) fn until_running(&mut self) {
        let running = lh_testkit::until(|| {
            self.read();
            self.screen.text().lines().any(phase)
        });
        assert!(running, "no phase: {:?}", self.screen.text());
        self.mark = self.output.len();
        self.seen = self.mark;
    }

    /// Whether the output ends outside a synchronized frame.
    fn framed(&self) -> bool {
        self.output
            .rsplit_once("\x1b[?2026h")
            .is_none_or(|(_, frame)| frame.contains("\x1b[?2026l"))
    }

    /// Wait until the whole screen holds no `text`: not that no frame wrote
    /// it, but that no row shows it any more, so a blanked row counts.
    pub(super) fn absent(&mut self, text: &str) {
        let gone = lh_testkit::until(|| {
            self.read();
            !self.screen.text().contains(text)
        });
        assert!(gone, "still shows {text:?}: {:?}", self.screen.text());
    }

    /// Wait until no turn of this view runs: no phase in the top rule and no
    /// call waiting for its result. A child's own row keeps its spinner, and
    /// a picker's flag says a session runs, without either.
    pub(super) fn idle(&mut self) {
        let idle = lh_testkit::until(|| {
            self.read();
            let frame = self.output.rsplit("\x1b[?2026h").next().unwrap_or("");
            let shown = self.screen.text();
            frame.contains("\x1b[?2026l")
                && frame.contains("\x1b[?25h")
                && !shown.contains("starting runtime…")
                && !shown.lines().any(running)
        });
        assert!(idle, "still busy: {:?}", self.screen.text());
        self.mark = self.output.len();
        self.seen = self.mark;
    }
    pub(super) fn quit(&mut self) {
        self.send(b"\x04");
        self.finish(0);
    }
    fn finish(&mut self, code: i32) {
        assert_eq!(self.wait_code(), code, "{}", self.output);
        let after = termios(&self.master);
        assert_eq!(after.c_lflag, self.before.c_lflag, "raw mode not restored");
        assert_eq!(after.c_iflag, self.before.c_iflag);
        assert_eq!(after.c_oflag, self.before.c_oflag);
        assert!(
            self.output.contains("\x1b[?2004l"),
            "bracketed paste not restored"
        );
        assert!(
            self.output.contains("\x1b[<1u"),
            "keyboard protocol not restored"
        );
        let (saved, restored) = (
            self.output.rfind("\x1b[22;0t"),
            self.output.rfind("\x1b[23;0t"),
        );
        assert!(
            saved.is_some() && restored > saved,
            "window title not restored"
        );
        let (entered, left) = (
            self.output.find("\x1b[?1049h"),
            self.output.rfind("\x1b[?1049l"),
        );
        assert!(
            entered.is_some() && left > entered,
            "the UI must take the alternate screen and give the previous screen back"
        );
        let (pushed, popped) = (self.output.find("\x1b[>1u"), self.output.rfind("\x1b[<1u"));
        assert!(
            pushed > entered && popped.is_some() && popped < left,
            "keyboard flags belong to the alternate screen"
        );
    }
    /// Wait for exit and return the code. Terminal restoration is not implied:
    /// a failure before raw mode never changed it.
    fn wait_code(&mut self) -> i32 {
        let mut status = None;
        let exited = lh_testkit::until(|| {
            self.read();
            status = self.child.try_wait().unwrap();
            status.is_some()
        });
        assert!(exited, "TUI did not exit");
        self.read();
        status.unwrap().code().unwrap_or(-1)
    }
}
/// What the child left on the alternate screen: rows of cells, as many as
/// the pty was given, from the moves it wrote and the text between them. The
/// same text in the order it was written is kept apart, since a phrase the
/// child wrote a cell at a time is still one phrase there.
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
/// The rows and columns `Pty::with_env` gives its terminal.
const SCREEN: (usize, usize) = (24, 120);

impl Screen {
    fn text(&self) -> String {
        (self.rows.iter())
            .map(|row| {
                let row: String = row.iter().collect();
                row.trim_end().to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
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
fn synchronized_frames(output: &str) -> Vec<&str> {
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
fn frame_cell_writing_rows(frame: &str) -> usize {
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

impl Drop for Pty {
    fn drop(&mut self) {
        if std::thread::panicking() {
            // A failed fixture must not orphan an authority paused for an
            // approval. Normal quit/detach deliberately does not stop it.
            crate::command::stop(&self.root);
        }
        let _ = self.child.kill();
        // A process exits only once its terminal output is read.
        lh_testkit::until(|| {
            self.read();
            !matches!(self.child.try_wait(), Ok(None))
        });
    }
}
/// How many bytes at the end of `bytes` begin a character they do not finish.
fn incomplete(bytes: &[u8]) -> usize {
    for back in 1..=bytes.len().min(3) {
        let byte = bytes[bytes.len() - back];
        if byte & 0xc0 == 0x80 {
            continue;
        }
        let length = match byte {
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf7 => 4,
            _ => 1,
        };
        return if length > back { back } else { 0 };
    }
    0
}
