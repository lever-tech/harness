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
    /// `start`, with `env` added to lh's environment.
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
    /// Whether `path` appears while the screen is read.
    fn sees(&mut self, path: &Path) -> bool {
        lh_testkit::until(|| {
            self.read();
            path.is_file()
        })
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
    /// Press the first screen row that contains `text`.
    fn click_row(&mut self, text: &str) {
        let shown = self.shown();
        let row = shown.lines().position(|row| row.contains(text));
        let row = row.unwrap_or_else(|| panic!("no row {text:?}: {shown:?}"));
        self.send(format!("\x1b[<0;2;{}M", row + 1).as_bytes());
    }
    /// The screen as it stands, for an assertion about what is shown.
    pub(super) fn shown(&mut self) -> String {
        self.read();
        self.screen.text()
    }

    /// The background of every cell of screen row `row`, as the SGR
    /// parameters that set it: empty for the terminal's own.
    pub(super) fn ink(&mut self, row: usize) -> Vec<String> {
        self.read();
        self.screen.ink(row).to_vec()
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
    /// Send a prompt from Insert mode and wait for the turn to end on `reply`.
    /// The reply streams before the turn's last records and the phase row
    /// leaves at the response's end, so the stats row that turn wrote is what
    /// says it is over. The view learns from the poll after that one that no
    /// turn runs, and the next command is checked against it.
    fn turn(&mut self, prompt: &str, reply: &str) {
        self.send(format!("{prompt}\r").as_bytes());
        self.until(reply);
        self.until(" in, ");
        self.idle();
    }
    /// Quit with Ctrl-D and check the terminal is restored.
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
    /// Every row, trailing blanks dropped.
    fn text(&self) -> String {
        (self.rows.iter())
            .map(|row| {
                let row: String = row.iter().collect();
                row.trim_end().to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
    /// The rows written after `since`, a byte of the output.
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
    /// The background of every cell of `row`, as the SGR parameters that set
    /// it: empty for the terminal's own.
    fn ink(&self, row: usize) -> &[String] {
        &self.background[row]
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
            super::phone::stop(&self.root);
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
fn termios(file: &File) -> libc::termios {
    // SAFETY: tcgetattr initializes valid termios storage using the owned tty fd.
    unsafe {
        let mut result = std::mem::zeroed();
        assert_eq!(libc::tcgetattr(file.as_raw_fd(), &mut result), 0);
        result
    }
}
pub(super) fn configure(root: &Path, endpoint: &str) {
    let dir = root.join("config/lh");
    fs::create_dir_all(&dir).unwrap();
    write(
        &dir.join("config.yaml"),
        lh_testkit::config(
            json!({"version":1,"endpoint":endpoint,"model":"fixture","allow_http":true,
                   // Commands run through the POSIX shell, as in agent.rs:
                   // only a test that says so needs bash.
                   "environment":["/bin/sh","-c"],
                   "policy":{"shell":{(ALLOW):"allow"}},
                   // The status line measures against the threshold, not the
                   // window: 1.1k of 8k here, a reply this fixture never
                   // reaches, so no compaction runs; the compaction tests set
                   // their own.
                   "context_tokens":10000,"compact_threshold":8000,
                   "cost":{"input_usd_per_million":1.0,"output_usd_per_million":2.0},
                   "colors":{"background":"#000000"}}),
        ),
    );
}
/// A rule for the commands these tests send: a plain command with plain
/// arguments, or one `sh -c` script in quotes.
const ALLOW: &str = r"(mkdir|touch|printf|cat|sleep|pwd|true)( [^;&|<>$`()\n]*)?|sh -c '[^']*'";
/// Replaces the policy of the config `configure` wrote.
fn rules(root: &Path, policy: Value) {
    let (path, mut config) = config_file(root);
    config["policy"] = policy;
    write(&path, config);
}
pub(super) fn chat(command: Option<&str>, text: &str) -> Vec<u8> {
    let delta = match command {
        Some(command) => {
            json!({"content":text,"tool_calls":[{"index":0,"id":"tool-1","type":"function","function":{"name":"shell","arguments":json!({"command":command}).to_string()}}]})
        }
        None => json!({"content":text}),
    };
    response(
        &(events(&[
            json!({"choices":[{"index":0,"delta":delta,"finish_reason":if command.is_some(){"tool_calls"}else{"stop"}}]}),
            json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":100,"total_tokens":1100}}),
        ]) + "data: [DONE]\n\n"),
    )
}

/// A pipe a command waits on: `cat gate`, run in `dir`, blocks until stopped.
fn gate(dir: &Path) {
    let path = std::ffi::CString::new(dir.join("gate").as_os_str().as_bytes()).unwrap();
    // SAFETY: a valid C string and a plain mode.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
}

fn batch(commands: &[(&str, &str)]) -> Vec<u8> {
    let calls: Vec<_> = commands.iter().enumerate().map(|(index, (id, command))| {
        json!({"index":index,"id":id,"type":"function","function":{"name":"shell","arguments":json!({"command":command,"timeout":2}).to_string()}})
    }).collect();
    response(
        &(events(&[
            json!({"choices":[{"index":0,"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]}),
        ]) + "data: [DONE]\n\n"),
    )
}
pub(super) fn session_path(root: &Path) -> PathBuf {
    let mut sessions = fs::read_dir(root.join("state/lh/sessions")).unwrap();
    sessions.next().unwrap().unwrap().path()
}
fn log(path: &Path) -> Vec<Value> {
    lh_testkit::records(&path.join("conversation.jsonl"))
}
/// Each tool result's status and skip reason.
fn statuses(records: &[Value]) -> Vec<(Option<&str>, Option<&str>)> {
    (records.iter().map(|v| &v["message"]["result"]))
        .filter(|r| r.is_object())
        .map(|r| (r["status"].as_str(), r["reason"].as_str()))
        .collect()
}
/// The settings a session's log holds last.
fn settings(path: &Path) -> Value {
    let log = log(path);
    log.into_iter()
        .rev()
        .find(|record| record["type"] == "settings")
        .unwrap()
}

/// Where `text` ends in `output`. Color and style codes between its
/// characters are skipped, unless `text` has escapes of its own.
fn find(output: &str, text: &str) -> Option<usize> {
    if text.contains('\x1b') {
        return output.find(text).map(|at| at + text.len());
    }
    let (mut plain, mut ends) = (String::new(), Vec::new());
    let mut at = 0;
    while let Some(ch) = output[at..].chars().next() {
        let code = output[at..].strip_prefix("\x1b[").and_then(|rest| {
            let length = rest.find(|c: char| !c.is_ascii_digit() && c != ';')?;
            rest[length..].starts_with('m').then_some(length + 3)
        });
        if let Some(length) = code {
            at += length;
            continue;
        }
        at += ch.len_utf8();
        plain.push(ch);
        ends.extend(std::iter::repeat_n(at, ch.len_utf8()));
    }
    plain.find(text).map(|start| ends[start + text.len() - 1])
}
/// The spinner's frames, as the top rule and a running call draw them.
const SPINNER: [char; 7] = ['⢄', '⢂', '⢁', '⡁', '⡈', '⡐', '⡠'];
/// The words a phase shows: this view's request, or a turn it follows.
const PHASES: [&str; 7] = [
    "requested",
    "generating",
    "working",
    "tooling",
    "agenting",
    "compacting",
    "dropping",
];
/// The rule cells before a phase, and the space that sets the phase off from
/// them: no rule row without one has that space.
const RULE: &str = "─── ";
/// A row the phase fills.
fn phase(row: &str) -> bool {
    row.starts_with(RULE) && PHASES.iter().any(|word| row.contains(word))
}

/// A row that says this view's turn runs: the phase, or a call waiting for
/// its result. A running child has a row of its own instead, with the agent
/// spinner and the word for what it does, and a picker's flag marks a running
/// session.
fn running(row: &str) -> bool {
    let call = SPINNER.iter().any(|spin| row.starts_with(*spin));
    row.starts_with(RULE) || (call && !row.contains(" · agenting · "))
}
/// The program and its version, taken from the crate so the tests follow the
/// one value the startup line, the window title, and `--version` share.
const NAME: &str = lh_host::NAME;
/// A fresh TUI is ready once the banner that opens it is out: the program's
/// name and version, on its own or beside the big logo.
pub(super) fn ready() -> String {
    format!("{} v{}", lh_host::TITLE, lh_host::VERSION)
}

#[test]
fn approval_is_explicit_once_only_and_deny_continues_without_changing_config() {
    let tmp = lh_testkit::tempdir();
    let calls = [
        ("one", "mkdir once"),
        ("two", "mkdir once"),
        ("three", "touch never"),
    ];
    let peer = Peer::start(vec![batch(&calls), chat(None, "approval completed")]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    rules(tmp.path(), json!({}));
    let config = tmp.path().join("config/lh/config.yaml");
    let original_config = fs::read(&config).unwrap();
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.send(b"request\r");
    let approval = "\x1b]777;notify;lh;approval waiting (";
    tui.until("? mkdir once");
    tui.until("timeout 2s");
    tui.until("y runs it once");
    // The notification rings once the question shown is answerable.
    tui.until(approval);
    let path = session_path(tmp.path());
    assert!(!path.join("tool-0.bin").exists());
    assert!(!log(&path).iter().any(|v| v["type"] == "policy"));
    // A fresh key answers the flushed question, without advancing any clock.
    // Pretyped batches and paste never acquire consent.
    tui.send(b"y");
    // Every call of the batch is asked about before any runs. Queued calls
    // already show `$ mkdir once` beside the first question. Only a new
    // notification distinguishes the second identical approval from redraws
    // of the first, whose unchanged row the frame does not write again.
    tui.until(approval);
    assert!(tui.shown().contains("? mkdir once"), "{}", tui.shown());
    // No call ran before the batch was decided.
    assert!(!tmp.path().join("once").exists());
    assert!(!log(&path).iter().any(|v| v["type"] == "policy"));
    tui.send(b"n");
    tui.until("? touch never");
    tui.until(approval);
    tui.send(b"n");
    tui.until("approval completed");
    tui.idle();
    // The reply folds the batch; opening it shows the declined call.
    tui.click_row("▸ 3 calls");
    tui.until("$ mkdir once  not run: the user declined");
    tui.quit();
    assert!(tmp.path().join("once").is_dir());
    assert!(path.join("tool-0.bin").is_file());
    // The same command did not reuse the old approval.
    assert!(!path.join("tool-1.bin").exists());
    assert!(!tmp.path().join("never").exists());
    assert_eq!(fs::read(&config).unwrap(), original_config);
    let records = log(&path);
    let policies: Vec<_> = records.iter().filter(|v| v["type"] == "policy").collect();
    assert_eq!(policies.len(), 3);
    assert_eq!(policies[0]["decision"], "ask");
    assert_eq!(policies[0]["approval"], "allow_once");
    assert!(policies[1..].iter().all(|v| v["approval"] == "deny"));
    let no = (Some("skipped"), Some("declined"));
    assert_eq!(statuses(&records), [(Some("exited"), None), no, no]);
    let original = fs::read(path.join("conversation.jsonl")).unwrap();
    let mut reopened = Pty::start(tmp.path(), &["--session", path.to_str().unwrap()]);
    reopened.until(&ready());
    reopened.until("approval completed");
    reopened.idle();
    // History is not a live permission request.
    assert!(!reopened.output.contains("y runs it once"));
    reopened.quit();
    assert_eq!(fs::read(path.join("conversation.jsonl")).unwrap(), original);
    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    let body = String::from_utf8_lossy(&requests[1].body);
    assert!(body.contains("not run: the user declined"));
    // An approved call looks like any other to the model.
    assert!(!body.contains("approv"), "{body}");
}

#[test]
fn explicit_cancel_closes_approval_batch_but_view_loss_requires_reattach_and_cancel() {
    for action in ["ctrl-c", "esc", "exit", "terminate", "hangup"] {
        let tmp = lh_testkit::tempdir();
        let calls = [("one", "touch never"), ("two", "touch later")];
        let peer = Peer::start(vec![batch(&calls)]);
        configure(tmp.path(), &format!("{}/model", peer.url));
        rules(tmp.path(), json!({}));
        let mut tui = Pty::start(tmp.path(), &[]);
        tui.until(&ready());
        tui.send(b"request\r");
        tui.until("y runs it once");
        let path = session_path(tmp.path());
        match action {
            "ctrl-c" | "esc" => {
                // Cancelling an approval needs no consent: Ctrl-C once, or
                // Esc as its default chain says, twice.
                let keys: &[u8] = if action == "esc" {
                    b"\x1b\x1b"
                } else {
                    b"\x03"
                };
                tui.send(keys);
                tui.until("cancelled · ");
                tui.idle();
                tui.quit();
            }
            "exit" => {
                tui.quit();
            }
            _ => {
                // A hangup is a closed terminal or a killed tmux pane.
                let hangup = action == "hangup";
                let signal = if hangup { libc::SIGHUP } else { libc::SIGTERM };
                // SAFETY: the test owns this exact unreaped child PID.
                let result = unsafe { libc::kill(tui.child.id() as i32, signal) };
                assert_eq!(result, 0);
                tui.finish(130);
            }
        }
        if matches!(action, "exit" | "terminate" | "hangup") {
            // Losing the view is neither cancellation nor permission. The
            // accepted turn must still expose the same first approval to a
            // new real view, without policies/results fabricated on exit.
            // It neither ended the work, answered an approval nor closed
            // the batch.
            let waiting = log(&path);
            let kinds: Vec<_> = waiting.iter().map(|record| &record["type"]).collect();
            assert!(
                !kinds
                    .iter()
                    .any(|kind| *kind == "done" || *kind == "policy"),
                "{action}"
            );
            assert!(statuses(&waiting).is_empty(), "{action}");
            assert!(path.is_absolute());
            let mut reattached = Pty::start(tmp.path(), &["--session", path.to_str().unwrap()]);
            reattached.until(&ready());
            reattached.until("? touch never");
            reattached.until("y runs it once");
            assert!(!tmp.path().join("never").exists() && !tmp.path().join("later").exists());
            reattached.send(b"\x03");
            reattached.until("cancelled · ");
            reattached.idle();
            reattached.quit();
        }
        assert!(!tmp.path().join("never").exists());
        assert!(!tmp.path().join("later").exists());
        assert!(!path.join("tool-0.bin").exists());
        let records = log(&path);
        let policies: Vec<_> = records.iter().filter(|v| v["type"] == "policy").collect();
        assert_eq!(policies.len(), 2, "{action}");
        assert_eq!(policies[0]["approval"], "cancelled");
        let not_run = (Some("skipped"), Some("not_run"));
        assert_eq!(statuses(&records), [not_run, not_run], "{action}");
        assert_eq!(peer.finish().len(), 1);
    }
}

/// A click acts on the row it lands on; a drag over text a click cannot act
/// on copies it.
#[test]
fn a_click_acts_on_its_row_and_a_drag_over_plain_text_copies_it() {
    let tmp = lh_testkit::tempdir();
    configure(tmp.path(), "http://127.0.0.1:1/model");
    let mut tui = Pty::start(tmp.path(), &["--name", "parser"]);
    tui.until("session parser \u{b7} ");
    // The bottom rule is the row above the status line, and the session's
    // name ends three cells before the frame's right edge: a press there runs
    // `/session`, which says this unsaved session has no list to show.
    let (column, rule) = (SCREEN.1 - 6, SCREEN.0 - 1);
    tui.send(format!("\x1b[<0;{column};{rule}M").as_bytes());
    tui.until("NoSessions");
    // A press on the rule's own cells, and on the prompt's, asks for nothing.
    let row = SCREEN.0 - 2;
    tui.send(format!("\x1b[<0;3;{rule}M").as_bytes());
    tui.send(format!("\x1b[<0;3;{row}M").as_bytes());
    tui.idle();
    // The prompt's row holds no target, so the primary button held from its
    // first cell across the word, then let go, selects exactly that word.
    tui.send(b"hello");
    tui.until("hello");
    tui.send(format!("\x1b[<0;1;{row}M").as_bytes());
    tui.send(format!("\x1b[<32;5;{row}M").as_bytes());
    tui.send(format!("\x1b[<0;5;{row}m").as_bytes());
    // The terminal's clipboard, as OSC 52 carries it: base64 of `hello`.
    tui.until("\x1b]52;c;aGVsbG8=\x1b\\");
    // Ctrl-D leaves only an empty prompt: the word goes first.
    tui.send(b"\x03");
    tui.quit();
}

#[test]
fn reply_text_arrives_while_the_turn_runs_not_after_it() {
    let tmp = lh_testkit::tempdir();
    // The provider stops after its first delta until the test has seen it on
    // the screen: a reply that only arrives whole never shows the first half
    // with the turn still running.
    let (release, waiting) = std::sync::mpsc::channel();
    let (go, wait) = std::sync::mpsc::channel();
    let gate = std::sync::Arc::new(std::sync::Mutex::new(wait));
    let first =
        events(&[json!({"choices":[{"index":0,"delta":{"content":"first half of the answer"}}]})]);
    let rest = events(&[
        json!({"choices":[{"index":0,"delta":{"content":" and the second half"},"finish_reason":"stop"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":100}}),
    ]) + "data: [DONE]\n\n";
    let body = format!("{first}{rest}");
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let peer = Peer::serve(1, move |_, stream| {
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(first.as_bytes()).unwrap();
        stream.flush().unwrap();
        let _ = release.send(());
        gate.lock().unwrap().recv_timeout(HANG).unwrap();
        stream.write_all(rest.as_bytes()).unwrap();
        stream.flush().unwrap();
    });
    configure(tmp.path(), &format!("{}/model", peer.url));
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.send(b"what is it\r");
    tui.until("first half of the answer");
    // The turn still runs: the phase is in the top rule, and the reply is
    // not finished.
    tui.until_running();
    assert!(
        !tui.shown().contains("and the second half"),
        "the reply was still streaming: {}",
        tui.shown()
    );
    waiting.recv_timeout(HANG).unwrap();
    go.send(()).unwrap();
    tui.until("and the second half");
    tui.idle();
    tui.quit();
}

#[test]
fn a_lost_runtime_keeps_the_draft_and_a_new_one_follows() {
    let tmp = lh_testkit::tempdir();
    let peer = Peer::start(vec![chat(None, "answered by the new runtime")]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    // The first frame does not wait for the runtime; the view connects next.
    assert!(lh_testkit::until(
        || lh_testkit::runtime_socket(tmp.path()).is_some()
    ));
    let socket = lh_testkit::runtime_socket(tmp.path()).expect("the view's runtime");
    let lost = lh_host::socket::runtime_pid(&socket).expect("its process");
    tui.send(b"the kept draft");
    tui.until("the kept draft");
    super::phone::stop_runtime(&socket, libc::SIGKILL);
    tui.until("runtime reconnected");
    let found = lh_testkit::runtime_socket(tmp.path())
        .and_then(|socket| lh_host::socket::runtime_pid(&socket));
    assert!(
        found.is_some_and(|pid| pid != lost),
        "a new runtime serves the view"
    );
    assert!(tui.shown().contains("the kept draft"), "{}", tui.shown());
    tui.send(b"\r");
    tui.until("answered by the new runtime");
    tui.idle();
    tui.quit();
    assert_eq!(peer.finish().len(), 1);
}

/// A prompt file given at start is sent as if typed. One that cannot be read
/// fails before the frame change the flags ask for is recorded.
#[test]
fn a_prompt_file_is_sent_as_if_typed_and_an_unreadable_one_changes_nothing() {
    let tmp = lh_testkit::tempdir();
    let peer = Peer::start(vec![chat(None, "answered at once")]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    fs::write(tmp.path().join("task.md"), "the task\nin two lines").unwrap();
    let mut tui = Pty::start(tmp.path(), &["--prompt-file", "task.md"]);
    tui.until("answered at once");
    tui.idle();
    tui.quit();
    let session = session_path(tmp.path());
    let records = log(&session);
    let prompt = records
        .iter()
        .find(|r| r["message"]["role"] == "user")
        .unwrap();
    assert_eq!(prompt["message"]["content"], "the task\nin two lines");
    let conversation = session.join("conversation.jsonl");
    let before = fs::read(&conversation).unwrap();
    let at = session.to_str().unwrap();
    let args = [
        "--session",
        at,
        "--model",
        "other",
        "--prompt-file",
        "missing.md",
    ];
    let mut tui = Pty::start(tmp.path(), &args);
    tui.until("FileNotFound");
    assert_eq!(tui.wait_code(), 1);
    assert_eq!(fs::read(&conversation).unwrap(), before);
    assert_eq!(peer.finish().len(), 1);
}

#[test]
fn default_flow_streams_shows_output_edits_continues_and_restores_terminal() {
    let tmp = lh_testkit::tempdir();
    let command = "sh -c 'for w in top b c d; do echo $w-row; done'";
    let peer = Peer::start(vec![
        chat(Some(command), "Checking."),
        chat(None, "**plain reply**"),
        chat(None, "second reply"),
    ]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    // Ctrl-Z in raw mode is a key that does nothing, never SIGTSTP; Ctrl-U
    // then erases the line.
    tui.send(b"x");
    tui.until("x");
    tui.send(b"\x1a\x15");
    // Bracketed paste must not submit the embedded newline.
    tui.send(b"\x1b[200~hello\nworld\x1b[201~");
    // Shift-Enter, as the kitty keyboard protocol sends it, adds a newline.
    tui.send(b"\x1b[13;2u!");
    tui.until("!");
    assert!(
        !tmp.path()
            .join("state/lh/sessions")
            .read_dir()
            .unwrap()
            .any(|_| true)
    );
    tui.send(b"\r");
    // The prompt keeps its own lines once sent, so each arrives on its own;
    // the request body below is what checks its bytes.
    tui.until("hello");
    tui.until("world");
    tui.until("Checking.");
    // The finished call is the row the reply folds: `$` and its metadata
    // while it stands, `▸ 1 call · …` once the text below it arrives. Either
    // way its output never comes with it.
    tui.until("sh -c 'for w in top");
    tui.until("plain reply");
    // Each turn ends with its time, tokens, and cost.
    // A cost rounds up: 2k in and 200 out is $0.0024, shown as $0.003.
    // The status row may be drawn before the turn's row or after it: once
    // the turn is over, both stand.
    tui.until("s · 2k in, 200 out · $0.003");
    tui.idle();
    let shown = tui.shown();
    assert!(shown.contains("1.1k/8k ctx · $0.003"), "{shown}");
    // Output is never printed to the chat; it stays in the session's file.
    assert!(!tui.output.contains("top-row"));
    // Ctrl-G edits the conversation and the prompt in $VISUAL; Enter sends.
    tui.send(b"\x07");
    tui.until("from editor");
    tui.idle();
    tui.send(b"\r");
    tui.until("second reply");
    tui.until("s · 1k in, 100 out · $0.002");
    tui.idle();
    let shown = tui.shown();
    assert!(shown.contains("ctx · $0.004"), "{shown}");
    let session = session_path(tmp.path());
    tui.quit();
    let id = session.file_name().unwrap().to_str().unwrap();
    let resume = format!("Resume: lh --session {id} · $0.004\r\n");
    assert!(tui.output.contains(&resume));
    let bodies = bodies(peer);
    assert_eq!(bodies.len(), 3);
    assert!(bodies[0].contains("\"hello\\nworld\\n!\""));
    assert!(bodies[2].contains("plain reply") && bodies[2].contains("\"from editor\""));
    let before = fs::read(session.join("conversation.jsonl")).unwrap();
    let mut reopened = Pty::start(tmp.path(), &["--session", id]);
    reopened.until("hello");
    reopened.until("second reply");
    reopened.until("$0.004");
    reopened.idle();
    reopened.quit();
    // Opening history did not write to it.
    assert_eq!(
        before,
        fs::read(session.join("conversation.jsonl")).unwrap()
    );
}

#[test]
fn a_block_of_calls_folds_into_one_row_a_click_opens() {
    let tmp = lh_testkit::tempdir();
    let peer = Peer::start(vec![
        chat(Some("printf one"), "Running it."),
        chat(None, "all done"),
    ]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    // The fold comes with the turn's records, after the reply streamed.
    tui.turn("go", "all done");
    // The reply that follows the call folds it into one row, which answers
    // with the call it holds rather than the command's own row.
    let shown = tui.shown();
    assert!(
        !shown.lines().any(|row| row.starts_with("$ printf one")),
        "{shown:?}"
    );
    // A press on that row opens it: the rows it folded come back under it.
    tui.click_row("▸ 1 call · printf one");
    tui.until("▾ 1 call · printf one");
    tui.until("$ printf one");
    tui.idle();
    // A press on the opened row folds it again.
    tui.click_row("▾ 1 call · printf one");
    tui.until("▸ 1 call · printf one");
    tui.idle();
    tui.quit();
    // Opening a row asks the model nothing.
    assert_eq!(peer.finish().len(), 2);
}

#[test]
fn a_turn_goes_on_while_the_editor_has_the_terminal() {
    let tmp = lh_testkit::tempdir();
    let many: Vec<_> = (0..12).map(|n| (format!("c{n}"), "true")).collect();
    let many: Vec<_> = many.iter().map(|(id, c)| (id.as_str(), *c)).collect();
    // A newline releases a known running command; no EOF or pending-row
    // timing assumption decides whether execution reached its gate.
    let command = "sh -c 'printf entered > tool-entered; IFS= read -r message < gate; printf received > tool-finished'";
    let peer = Peer::start(vec![
        batch(&[("one", command)]),
        batch(&many),
        chat(None, "final words"),
    ]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    gate(tmp.path());
    let fifo = tmp.path().join("editor-gate");
    let editor_gate = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: one valid owned fixture pathname and a plain private mode.
    let created = unsafe { libc::mkfifo(editor_gate.as_ptr(), 0o600) };
    assert_eq!(created, 0);
    fs::write(
        tmp.path().join("editor.sh"),
        r#"printf 'go\n' > "$HOME/gate"
printf entered > "$HOME/editor-entered"
IFS= read -r release < "$HOME/editor-gate"
printf waited > "$1"
"#,
    )
    .unwrap();
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    use std::os::unix::fs::OpenOptionsExt;
    struct Release(File);
    impl Drop for Release {
        fn drop(&mut self) {
            let _ = self.0.write_all(b"cleanup\n");
        }
    }
    let mut open = fs::OpenOptions::new();
    open.read(true).write(true).custom_flags(libc::O_NONBLOCK);
    let mut release = Release(open.open(&fifo).unwrap());
    // The tool reaches its gate, then the editor releases it.
    tui.send(b"first\r");
    assert!(tui.sees(&tmp.path().join("tool-entered")));
    let session = session_path(tmp.path());
    tui.send(b"\x07");
    assert!(tui.sees(&tmp.path().join("editor-entered")));
    // Keep the editor lent while the authority publishes more events than
    // the view's bounded display channel. Only the durable final reply is
    // the completion barrier, not an elapsed-time sleep or recursive grep.
    assert!(
        lh_testkit::until(|| {
            tui.read();
            fs::read_to_string(session.join("conversation.jsonl"))
                .is_ok_and(|log| log.contains("final words"))
        }),
        "work stopped behind the lent editor"
    );
    assert_eq!(
        fs::read(tmp.path().join("tool-finished")).unwrap(),
        b"received"
    );
    release.0.write_all(b"return\n").unwrap();
    tui.until("final words");
    tui.until("waited");
    tui.idle();
    tui.send(b"\x15\x04");
    tui.finish(0);
    assert_eq!(peer.finish().len(), 3);
}

/// The config file `configure` wrote under `root`, and its contents.
pub(super) fn config_file(root: &Path) -> (PathBuf, Value) {
    let path = root.join("config/lh/config.yaml");
    let config = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    (path, config)
}

/// The bodies of the requests `peer` saw.
fn bodies(peer: Peer) -> Vec<String> {
    let requests = peer.finish();
    requests
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .collect()
}

/// An executable `path` holding the shell text `body`.
fn script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn an_executable_snippet_inserts_what_it_prints_and_ctrl_c_stops_it() {
    const KEY: &str = "sk-fixture-synthetic-snippet";
    let tmp = lh_testkit::tempdir();
    let peer = Peer::start(vec![chat(None, "seen")]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let snips = tmp.path().join("snips");
    fs::create_dir_all(&snips).unwrap();
    let vars = "\"$(pwd -P)\" \"${FIXTURE_API_KEY:-unset}\" \"${LH_SESSION_DIR:-unset}\"";
    script(
        &snips.join("where"),
        &format!("printf 'at=%s key=%s session=%s\\n\\n' {vars}\n"),
    );
    script(&snips.join("slow"), "sleep 600\n");
    let (path, mut config) = config_file(tmp.path());
    config["snippets"] = json!([snips]);
    write(&path, config);
    let hijack = ("LH_SESSION_DIR", "/tmp/hijack");
    let mut tui = Pty::with_env(tmp.path(), &[], &[("FIXTURE_API_KEY", KEY), hijack]);
    tui.until(&ready());
    // It runs in the working directory, without the key or a session
    // directory.
    let root = tmp.path().canonicalize().unwrap();
    let inserted = format!("at={} key=unset session=unset", root.display());
    tui.send(b"see $where\t");
    tui.until(&format!("see {inserted}"));
    tui.idle();
    let sessions = tmp.path().join("state/lh/sessions");
    assert!(!sessions.exists() || fs::read_dir(&sessions).unwrap().next().is_none());
    // Ctrl-C stops a slow one and leaves its word as typed.
    tui.send(b" $slow\t");
    tui.until("running the snippet; Ctrl-C stops it");
    tui.send(b"\x03");
    tui.until("Cancelled");
    tui.idle();
    tui.send(b"\r");
    tui.until("seen");
    tui.idle();
    tui.quit();
    let requests = peer.finish();
    assert_eq!(requests.len(), 1);
    let body = String::from_utf8_lossy(&requests[0].body);
    assert!(body.contains(&format!("see {inserted} $slow")), "{body}");
    assert!(!body.contains(KEY), "{body}");
}

/// Ctrl-G edits the whole conversation in $VISUAL: before the first prompt
/// only the system message, then every message.
#[test]
fn ctrl_g_edits_the_whole_conversation() {
    let tmp = lh_testkit::tempdir();
    let replies = ["alpha reply", "beta reply", "gamma reply"];
    let peer = Peer::start(replies.iter().map(|reply| chat(None, reply)).collect());
    configure(tmp.path(), &format!("{}/model", peer.url));
    let shown = tmp.path().join("shown");
    let editor = tmp.path().join("editor.sh");
    let frame = "sed 's/^# SYSTEM INSTRUCTIONS$/# FRAMED CHAT/' \"$1\" > \"$1.new\"";
    let copy = format!(
        "cp \"$1\" '{}'\n{frame}\nmv \"$1.new\" \"$1\"\n",
        shown.display()
    );
    fs::write(&editor, copy).unwrap();
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    // Before the first prompt the editor holds the system message and the
    // prompt, and no message to edit.
    tui.send(b"\x07");
    tui.until("edited: 1 changed");
    let text = fs::read_to_string(&shown).unwrap();
    assert!(
        text.starts_with("::: system 0\n# SYSTEM INSTRUCTIONS\n"),
        "{text}"
    );
    assert!(!text.contains("::: user"), "{text}");
    assert!(text.trim_end().ends_with("::: prompt"), "{text}");
    // Nothing of the edit is written yet: a chat not started has no log.
    let sessions = fs::read_dir(tmp.path().join("state/lh/sessions"));
    assert!(
        sessions
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(true)
    );
    tui.turn("alpha", "alpha reply");
    tui.turn("beta", "beta reply");
    // Text without blocks is discarded, even when the editor repeats it.
    fs::write(&editor, "printf 'nothing\\n' > \"$1\"\n").unwrap();
    // ctrl-g edits the whole conversation only once the view holds no turn:
    // the reader's word on that comes a poll after the phase row leaves.
    tui.idle();
    tui.send(b"\x07");
    tui.until("edit discarded");
    // A mistake reopens the text with the problem on top; the same text
    // again gives up.
    fs::write(&editor, "printf '::: user 1\\n' > \"$1\"\n").unwrap();
    tui.idle();
    tui.send(b"\x07");
    tui.until("edit discarded");
    let session = session_path(tmp.path());
    assert!(!log(&session).iter().any(|r| r["type"] == "edit"));
    let sed = "sed -e 's/^alpha$/ALPHA/' -e 's/^beta reply$/BETA/' \
        -e 's/^# FRAMED CHAT$/# EDITED INSTRUCTIONS/' \"$1\" > \"$1.new\"";
    let edit = format!("{sed}\nmv \"$1.new\" \"$1\"\nprintf 'gamma\\n' >> \"$1\"\n");
    fs::write(&editor, edit).unwrap();
    tui.idle();
    tui.send(b"\x07");
    // The instructions are the session's frame: an edit records a new one.
    tui.until("edited: 3 changed; re-reads");
    tui.idle();
    tui.send(b"\r");
    tui.until("gamma reply");
    tui.idle();
    tui.quit();
    let requests = peer.finish();
    let body = |at: usize| serde_json::from_slice::<Value>(&requests[at].body).unwrap();
    // The chat started framed: its first turn sent the edited system message.
    let system = &body(0)["messages"][0]["content"];
    assert!(
        system.as_str().unwrap().starts_with("# FRAMED CHAT\n"),
        "{system}"
    );
    let messages = body(2)["messages"].as_array().unwrap().clone();
    let contents: Vec<_> = messages[1..]
        .iter()
        .map(|m| m["content"].as_str().unwrap())
        .collect();
    assert_eq!(contents, ["ALPHA", "alpha reply", "beta", "BETA", "gamma"]);
    let system = messages[0]["content"].as_str().unwrap();
    assert!(system.starts_with("# EDITED INSTRUCTIONS\n"), "{system}");
    // One editor transaction: the new frame rides in the edit itself.
    let records = log(&session);
    assert_eq!(records.iter().filter(|r| r["type"] == "frame").count(), 1);
    let edit = records.into_iter().find(|r| r["type"] == "edit").unwrap();
    let edited = edit["frame"]["instructions"].as_str().unwrap();
    assert!(edited.starts_with("# EDITED INSTRUCTIONS\n"), "{edited}");
    assert_eq!(edit["messages"][0], 0);
    assert_eq!(edit["messages"][1]["content"], "ALPHA");
    assert_eq!(edit["messages"][2], 2);
}

#[test]
fn a_name_given_while_a_call_runs_survives_quitting_then() {
    use std::os::unix::fs::OpenOptionsExt;

    // Two reads distinguish a post-disconnect liveness probe from the final
    // release. Open the FIFO before publishing readiness so neither token can
    // disappear before the shell has its own reader.
    let command = "exec 3< gate; printf started > call-started; \
        IFS= read -r token <&3; printf live > call-live; \
        IFS= read -r token <&3; printf finished > call-finished";
    let tmp = lh_testkit::tempdir();
    let finished = chat(None, "renamed work finished after quitting");
    let provider = shared::Provider::start(vec![batch(&[("one", command)]), finished]);
    configure(tmp.path(), &provider.url());
    rules(tmp.path(), json!({"shell":{(command):"allow"}}));
    gate(tmp.path());
    struct Release {
        pipe: File,
        root: PathBuf,
        dispatched: bool,
    }
    impl Drop for Release {
        fn drop(&mut self) {
            if self.dispatched {
                let _ = self.pipe.write_all(b"cleanup\ncleanup\n");
                // Keep the writer alive until a dispatched shell can open its
                // reader and consume both tokens, including on an early panic.
                let _ = lh_testkit::until(|| self.root.join("call-finished").is_file());
            }
        }
    }
    let mut open = fs::OpenOptions::new();
    open.read(true).write(true).custom_flags(libc::O_NONBLOCK);
    let pipe = open.open(tmp.path().join("gate")).unwrap();
    let (root, dispatched) = (tmp.path().into(), false);
    let mut release = Release {
        pipe,
        root,
        dispatched,
    };
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.send(b"run it\r");
    provider.arrived(0, &mut [&mut tui]);
    release.dispatched = true;
    provider.reply();
    assert!(lh_testkit::until(|| tmp
        .path()
        .join("call-started")
        .is_file()));
    let session = session_path(tmp.path());
    tui.send(b"/name during\r");
    tui.until(&format!("\x1b]2;{NAME} · during\x07"));
    tui.quit();

    // A positive handshake after the only view exited proves the shell still
    // runs; absence of a Done record alone would not establish liveness.
    release.pipe.write_all(b"probe\n").unwrap();
    assert!(lh_testkit::until(|| tmp.path().join("call-live").is_file()));
    assert!(!tmp.path().join("call-finished").exists());
    let active = log(&session);
    assert_eq!(active.iter().filter(|r| r["type"] == "started").count(), 1);
    assert!(!active.iter().any(|r| r["type"] == "done"));
    release.pipe.write_all(b"finish\n").unwrap();
    assert!(lh_testkit::until(|| tmp
        .path()
        .join("call-finished")
        .is_file()));
    release.dispatched = false;
    provider.arrived(1, &mut []);
    provider.reply();
    // The detached turn completes and persists its accepted rename.
    assert!(lh_testkit::until(|| {
        let text = fs::read_to_string(session.join("conversation.jsonl")).unwrap();
        let records: Vec<Value> = text
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        let named = records.iter().rev().find(|r| r["type"] == "settings");
        let done = records
            .iter()
            .any(|r| r["type"] == "done" && r["outcome"] == "completed");
        done && named.is_some_and(|r| r["name"] == "during")
    }));
    assert_eq!(settings(&session)["name"], "during");
    let records = log(&session);
    let done: Vec<_> = records.iter().filter(|r| r["type"] == "done").collect();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["outcome"], "completed");
    assert!(done[0]["error"].is_null());
    assert_eq!(statuses(&records), [(Some("exited"), None)]);
    // Renaming starts no inference.
    let requests = provider.finish();
    assert_eq!(requests.len(), 2);
    for request in requests {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let users = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "user");
        assert_eq!(
            users.map(|m| m["content"].clone()).collect::<Vec<_>>(),
            ["run it"]
        );
    }
}

/// The index of the screen row that is exactly `text`.
fn row_of(rows: &[&str], text: &str) -> usize {
    let at = rows.iter().position(|row| *row == text);
    at.unwrap_or_else(|| panic!("no row {text:?}: {rows:?}"))
}

/// One session as the screen lays it out: the input on the last rows, filled
/// prompts with an unfilled separator, aligned tables, and a rewind repaint.
#[test]
fn the_screen_lays_out_prompts_replies_and_tables_and_a_rewind_repaints_it() {
    let tmp = lh_testkit::tempdir();
    let table = "before\n\n| a | bbbb |\n|---|:---:|\n| cc | d |\n\nafter";
    let replies = vec![
        chat(None, "an answer"),
        chat(None, table),
        chat(None, "done"),
    ];
    let peer = Peer::start(replies);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.turn("one", "an answer");
    let shown = tui.shown();
    let rows: Vec<&str> = shown.lines().collect();
    // The status line is the last row; above it the bottom rule, which
    // carries the session's name, an empty one-row prompt and the top rule.
    // A short transcript leaves blank rows above the input.
    assert_eq!(rows.len(), 24, "{shown:?}");
    assert!(rows[23].contains(" ctx"), "{shown:?}");
    assert!(rows[22].ends_with("───"), "{shown:?}");
    let named = |ch: char| ch == '─' || ch == ' ' || ch.is_ascii_alphanumeric();
    assert!(rows[22].chars().all(named), "{shown:?}");
    assert!(rows[21].is_empty(), "{shown:?}");
    assert!(rows[20].chars().all(|ch| ch == '─'), "{shown:?}");
    assert!(rows[9..20].iter().all(|row| row.is_empty()), "{shown:?}");
    // The prompt's row is filled; the blank row before its reply is not part
    // of the message, so it is not.
    let at = row_of(&rows, "one");
    assert_eq!(rows[at + 1], "", "{shown:?}");
    assert!(tui.ink(at + 1).iter().all(String::is_empty), "{shown:?}");
    let ink = tui.ink(at);
    assert_eq!(ink[0], ink[SCREEN.1 - 1], "{shown:?}");
    // A reply's table reaches the screen as a closed box with its columns
    // aligned, and the row that spells the alignment is consumed.
    tui.turn("table please", "after");
    let shown = tui.shown();
    let rows: Vec<&str> = shown.lines().collect();
    let head = row_of(&rows, "│ a  │ bbbb │");
    let boxed = [
        "┌────┬──────┐",
        "│ a  │ bbbb │",
        "├────┼──────┤",
        "│ cc │ d    │",
        "└────┴──────┘",
    ];
    assert_eq!(rows[head - 1..head + 4], boxed, "{shown:?}");
    assert!(!shown.contains(":---:"), "{shown:?}");
    // A rewind repaints the whole screen from the log, without the rows of
    // the prompt it dropped, and returns that prompt to the input: clear it.
    tui.send(b"/rewind 1\r");
    tui.until("rewound 1 prompt");
    tui.idle();
    let shown = tui.shown();
    assert!(
        shown.contains("an answer") && !shown.contains("bbbb"),
        "{shown:?}"
    );
    tui.send(b"\x03");
    // A prompt of several paragraphs is one rectangle: each of its rows
    // carries the message's background to the screen's last column. Bracketed
    // paste keeps the newlines.
    tui.send(b"\x1b[200~first\n\nsecond\n\nthird\x1b[201~");
    tui.send(b"\r");
    tui.until("done");
    tui.idle();
    let shown = tui.shown();
    let rows: Vec<&str> = shown.lines().collect();
    let first = row_of(&rows, "first");
    assert_eq!(rows[first + 4], "third", "{shown:?}");
    for at in first..first + 5 {
        let ink = tui.ink(at);
        assert_eq!(ink[0], ink[SCREEN.1 - 1], "row {at}: {shown:?}");
        assert!(!ink[0].is_empty(), "row {at}: {shown:?}");
    }
    tui.quit();
    assert_eq!(peer.finish().len(), 3);
}

/// NO_COLOR turns every color the terminal's own: no row sets one.
#[test]
fn no_color_leaves_every_row_in_the_terminal_colors() {
    let tmp = lh_testkit::tempdir();
    configure(tmp.path(), "http://127.0.0.1:1/model");
    let mut tui = Pty::with_env(tmp.path(), &["--name", "parser"], &[("NO_COLOR", "1")]);
    tui.until(&ready());
    // The banner opens the transcript, so its row can follow the ready rows.
    assert!(
        lh_testkit::until(|| tui.shown().contains("parser")),
        "the banner shows the name: {:?}",
        tui.shown()
    );
    assert!(
        !tui.output.contains("\x1b[38;5;") && !tui.output.contains("\x1b[48;"),
        "{:?}",
        tui.output
    );
    tui.quit();
}

/// The default background still gives the session name an accent badge.
#[test]
fn the_name_has_an_accent_badge_with_the_terminal_default_background() {
    let tmp = lh_testkit::tempdir();
    configure(tmp.path(), "http://127.0.0.1:1/model");
    let (path, mut config) = config_file(tmp.path());
    config["colors"]["background"] = json!("default");
    write(&path, config);
    let mut tui = Pty::start(tmp.path(), &["--name", "parser"]);
    // The badge closes the rule under the input; the banner names it too.
    tui.until(" parser ───");
    // The badge is the name in reverse video, so the terminal's own background
    // shows through it; the unit tests check which rows take it.
    assert!(tui.output.contains("\x1b[7m"), "the badge is reverse video");
    tui.quit();
}

/// The row that opens a session, the window title, and the name's badge.
#[test]
fn the_banner_the_title_and_the_badge_show_the_session() {
    let tmp = lh_testkit::tempdir();
    // Nothing is sent, so no request reaches this endpoint.
    configure(tmp.path(), "http://127.0.0.1:1/model");
    let mut tui = Pty::with_env(
        tmp.path(),
        &["--name", "parser"],
        &[("COLORTERM", "truecolor")],
    );
    tui.until("session parser \u{b7} ");
    // The banner is a blank row, then the screen's next three rows: the logo
    // and the program and version, then the session with its id, eight
    // characters, then the launcher, inset two cells from each side.
    let shown = tui.shown();
    let rows: Vec<&str> = shown.lines().collect();
    assert_eq!(rows.first().copied(), Some(""), "{shown:?}");
    let banner = rows.get(1).copied().unwrap_or_default();
    assert!(
        banner.ends_with("lever harness v0.0.0"),
        "the program and version open it: {banner:?}"
    );
    assert!(banner.starts_with("  "), "the logo is inset: {banner:?}");
    let session = rows.get(2).copied().unwrap_or_default();
    let id = session.rsplit_once(" \u{b7} ").unwrap().1;
    assert_eq!(id.len(), 8, "{session:?}");
    assert!(
        rows.get(3)
            .is_some_and(|row| row.ends_with("environment /bin/sh -c")),
        "the launcher is the third row: {shown:?}"
    );
    // The name is in the title, which the frame writes before its rows, and
    // on the badge: the row's background sets its text, and the accent the
    // badge.
    assert!(
        tui.output.contains(&format!("\x1b]2;{NAME} · parser\x07")),
        "the title names the session"
    );
    let shown = tui.shown();
    assert!(shown.contains(" parser "), "{shown}");
    // Over a row with its own background, the accent is the badge's
    // background and the row's is its text. The accent is one of the pool's
    // bright colors, picked by the session's own id.
    let accent = (9..=14).find(|index| tui.output.contains(&format!("48;5;{index}")));
    assert!(
        accent.is_some(),
        "the badge carries an accent of the pool as its background"
    );
    // The empty prompt is blank, with no hint of keys; a draft shows, and
    // erasing it leaves the prompt blank again.
    tui.send(b"a draft");
    tui.until("a draft");
    tui.send(&[8; 7]);
    tui.idle();
    assert!(!tui.output.contains("enter sends"));
    // Clearing the name takes the title back to plain.
    tui.send(b"/name\r");
    tui.until(&format!("\x1b]2;{NAME}\x07"));
    tui.quit();
}

/// H2: every drawing interval is synchronized, with cursor hiding and
/// autowrap suppression inside it. One 100-key input batch makes at most two
/// frames; a resized/lent screen still forces a fresh full frame.
#[test]
fn synchronized_frames_batch_keys_and_keep_terminal_modes_balanced() {
    let tmp = lh_testkit::tempdir();
    configure(tmp.path(), "http://127.0.0.1:1/model");
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.idle();
    let before = tui.output.len();
    tui.send(&[b'x'; 100]);
    tui.until(&"x".repeat(100));
    tui.idle();
    let frames = synchronized_frames(&tui.output[before..]);
    assert!((1..=2).contains(&frames.len()), "{} frames", frames.len());
    for frame in frames {
        frame_cell_writing_rows(frame);
    }
    let alternate = tui.output.find("\x1b[?1049h").unwrap();
    let kitty = tui.output.find("\x1b[>1u").unwrap();
    assert!(alternate < kitty);
    tui.send(b"\x15");
    tui.quit();
}

/// H2's real spinner frame, not a hand-built Canvas. Hold the provider at its
/// existing request gate so no reply mutates the document. Advance only the
/// shared test clock and use the existing bounded text/closing-frame barriers.
#[test]
fn a_complete_spinner_tick_writes_at_most_three_cell_rows() {
    let tmp = lh_testkit::tempdir();
    let provider = shared::Provider::start(vec![chat(None, "finished")]);
    configure(tmp.path(), &provider.url());
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.send(b"spinner frame\r");
    provider.arrived(0, &mut [&mut tui]);
    tui.until("⢄ requested 0s");
    tui.until("\x1b[?2026l");
    for spinner in ['⢂', '⢁', '⡁'] {
        let before = tui.output.len();
        lh_testkit::advance(tmp.path(), Duration::from_millis(80));
        let label = format!("{spinner} requested 0s");
        tui.until(&label);
        tui.until("\x1b[?2026l");
        let frames = synchronized_frames(&tui.output[before..]);
        // The advanced spinner is in a complete synchronized frame.
        let frame = frames
            .into_iter()
            .find(|frame| find(frame, &label).is_some())
            .unwrap();
        let rows = frame_cell_writing_rows(frame);
        assert!((1..=3).contains(&rows), "{rows} rows: {frame:?}");
    }
    provider.reply();
    tui.until("finished");
    tui.idle();
    tui.quit();
    assert_eq!(provider.finish().len(), 1);
}

/// Paging back reads older rows and leaves the input taking keys; `esc`
/// returns to the newest row, and the old row leaves the screen with it.
#[test]
fn paging_up_shows_older_rows_and_keeps_the_input_live() {
    let tmp = lh_testkit::tempdir();
    let reply = |n| chat(None, &format!("reply {n}\n\none\n\ntwo\n\nthree"));
    let replies = (0..3).map(reply).collect();
    let peer = Peer::start(replies);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    // Three turns, each read to its own end: the stats row is a race of its
    // own, and this test is about the rows above the input.
    for n in 0..3 {
        tui.send(format!("prompt {n}\r").as_bytes());
        tui.until(&format!("reply {n}"));
        // The view learns the turn ended from its next poll, and only then
        // takes another prompt.
        tui.idle();
    }
    // Three turns fill more rows than the transcript has: the first is gone.
    assert!(!tui.shown().contains("reply 0"));
    // A page back, twice, reaches it, with the rows between.
    tui.send(b"\x1b[5~");
    tui.send(b"\x1b[5~");
    tui.until("reply 0");
    assert!(tui.shown().contains("three"), "{:?}", tui.shown());
    // The input still takes keys while the reader looks back.
    tui.send(b"typing");
    tui.until("typing");
    // The badge says which key returns to the newest row, and it does: the
    // row in sight leaves the screen.
    let shown = tui.shown();
    assert!(shown.contains("↓ latest message · ctrl+down"), "{shown:?}");
    tui.send(b"\x1b[1;5B");
    tui.absent("reply 0");
    // Clear the draft, then quit with Ctrl-D.
    tui.send(b"\x03");
    tui.quit();
    peer.finish();
}

/// The launcher a session's commands run through, as a program `/environment`
/// points the session at: it names itself in `dir/ran`, then runs the command.
fn launcher(dir: &Path, name: &str, tag: &str) -> String {
    let path = dir.join(name);
    let ran = dir.join("ran").display().to_string();
    script(
        &path,
        &format!("printf '{tag}\\n' >> '{ran}'\nexec /bin/sh \"$@\"\n"),
    );
    path.to_str().unwrap().into()
}

/// `/environment` shows the launcher in effect in `$EDITOR`, one word per
/// line, and keeps what comes back: before the first turn the header records
/// it, and a `/profile` writes that profile's launcher to the record instead.
#[test]
fn environment_edits_the_launcher_this_sessions_commands_run_through() {
    let tmp = lh_testkit::tempdir();
    let (one, two) = (
        batch(&[("one", "printf done")]),
        batch(&[("two", "printf again")]),
    );
    let (second, third) = (chat(None, "second reply"), chat(None, "third reply"));
    let peer = Peer::start(vec![chat(None, "first reply"), one, second, two, third]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let first = launcher(tmp.path(), "launcher-first", "first");
    let edited = launcher(tmp.path(), "launcher-edited", "edited");
    let there = launcher(tmp.path(), "launcher-there", "there");
    let (path, mut config) = config_file(tmp.path());
    config["profiles"]["fixture"]["environment"] = json!([first.clone(), "-c"]);
    // A second place, the same provider and model, so a switch asks nothing.
    config["default"] = json!("fixture");
    config["profiles"]["there"] = json!({"endpoint": format!("{}/model", peer.url),
        "model": "fixture", "environment": [there.clone(), "-c"]});
    // The view says when it learns a turn ended, which a switch waits for.
    config["notify"] = json!(true);
    write(&path, config);
    // What the editor was shown, and what it leaves: one word per line.
    let shown = tmp.path().join("shown");
    let copy = format!("cp \"$1\" '{}'\n", shown.display());
    let editor = format!("{copy}printf '%s\\n-c\\n' '{edited}' > \"$1\"\n");
    fs::write(tmp.path().join("editor.sh"), editor).unwrap();
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.send(b"/environment\r");
    tui.until("launcher-edited");
    tui.idle();
    // The editor shows the launcher in effect.
    assert_eq!(
        fs::read_to_string(&shown).unwrap(),
        format!("{first}\n-c\n")
    );
    // The edit alone writes nothing: a session not yet started has no log.
    let sessions = fs::read_dir(tmp.path().join("state/lh/sessions"));
    assert!(
        sessions
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(true)
    );
    // The first turn records the launcher the session now runs through, and
    // the next turn's call runs through it.
    tui.send(b"first prompt\r");
    tui.until("first reply");
    // The turn's end, not its last reply: the view learns idle from its next
    // poll.
    tui.idle();
    tui.send(b"second prompt\r");
    tui.until("second reply");
    tui.idle();
    let session = session_path(tmp.path());
    assert_eq!(log(&session)[0]["environment"], json!([edited, "-c"]));
    let ran = || fs::read_to_string(tmp.path().join("ran")).unwrap();
    assert_eq!(ran(), "edited\n");
    // The header took the launcher, so no settings record overrides it.
    assert_eq!(settings(&session)["environment"], Value::Null);
    // A switch is the user's too, and replaces the edit with its own profile's
    // launcher: the record says so and the next call runs through it. A
    // command that changes the session needs a view that holds no turn, and
    // the view learns that from its next poll, then says so.
    tui.idle();
    tui.send(b"/profile there\r");
    tui.until("profile there");
    tui.idle();
    let launcher = json!([there, "-c"]);
    assert!(lh_testkit::until(
        || settings(&session)["environment"] == launcher
    ));
    tui.send(b"third prompt\r");
    tui.until("third reply");
    tui.idle();
    assert_eq!(ran(), "edited\nthere\n");
    tui.quit();
    peer.finish();
}

/// A call that is already running keeps the launcher the turn froze: the
/// edit is the next turn's.
#[test]
fn a_running_call_keeps_the_launcher_the_turn_froze() {
    let tmp = lh_testkit::tempdir();
    let go = tmp.path().join("go");
    let hold = format!(
        "sh -c 'until [ -e {} ]; do sleep 0.05; done; printf held'",
        go.display()
    );
    let peer = Peer::start(vec![batch(&[("one", &hold)]), chat(None, "held reply")]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let first = launcher(tmp.path(), "launcher-first", "first");
    let edited = launcher(tmp.path(), "launcher-edited", "edited");
    let (path, mut config) = config_file(tmp.path());
    config["profiles"]["fixture"]["environment"] = json!([first, "-c"]);
    write(&path, config);
    let editor = format!("printf '%s\\n-c\\n' '{edited}' > \"$1\"\n");
    fs::write(tmp.path().join("editor.sh"), editor).unwrap();
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.send(b"hold prompt\r");
    tui.until("printf held");
    tui.send(b"/environment\r");
    tui.until("launcher-edited");
    fs::write(&go, "").unwrap();
    tui.until("held reply");
    // The running call kept the launcher the turn froze.
    assert_eq!(
        fs::read_to_string(tmp.path().join("ran")).unwrap(),
        "first\n"
    );
    tui.quit();
    peer.finish();
}

#[test]
fn failures_before_the_screen_is_taken_leave_the_terminal_alone() {
    let tmp = lh_testkit::tempdir();
    let output = crate::lh(tmp.path()).output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("TuiRequiresTerminal"));
    // No config, then an unknown session id: neither touches the network,
    // the sessions, or the terminal.
    for (args, error) in [
        (&[][..], "MissingConfiguration"),
        (&["--session", "missing"][..], "UnknownSession"),
    ] {
        let mut tui = Pty::start(tmp.path(), args);
        tui.until(error);
        assert_eq!(tui.wait_code(), 1);
        assert!(!tui.output.contains("\x1b[?2004h"));
        assert!(!tmp.path().join("state").exists());
        configure(tmp.path(), "http://127.0.0.1:1/model");
    }
}

/// The newest readable session's profile and effort return on the next
/// start, unless the config names a default or a flag says otherwise.
#[test]
fn the_effort_used_last_returns_on_the_next_start() {
    let tmp = lh_testkit::tempdir();
    let root = tmp.path();
    let sessions = root.join("state/lh/sessions");
    fs::create_dir(root.join("sub")).unwrap();
    let peer = Peer::start(vec![chat(None, "one"), chat(None, "two")]);
    let config = root.join("config/lh/config.yaml");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    // No `cwd`: a new session starts where lh is launched.
    let profile = |model| json!({"endpoint": format!("{}/model", peer.url), "model": model, "reasoning_efforts": ["low", "high"]});
    let file = json!({"default": "first", "allow_http": true,
        "profiles": {"first": profile("one"), "second": profile("two")}});
    write(&config, file);
    // The status line leads with the profile and the effort.
    let head = |args: &[&str], expected: &str| {
        let mut tui = Pty::start(root, args);
        tui.until(&format!("{expected} \u{b7} HTTP allowed"));
        tui
    };
    head(&[], "first").quit();
    // A headless run, in another directory, is remembered too; the profile
    // is the file's to pick.
    let run = |profile: &str, effort: &str| {
        let session = sessions.join(format!("{profile}-{effort}"));
        let (config, at) = (config.to_str().unwrap(), session.to_str().unwrap());
        let mut command = crate::lh(root);
        command
            .current_dir(root.join("sub"))
            .args(["run", "--config", config]);
        command.args(["--prompt", "hi", "--session", at]);
        command.args(["--profile", profile, "--effort", effort]);
        lh_testkit::succeeded(&lh_testkit::output(&mut command));
        session
    };
    run("second", "high");
    head(&[], "first high").quit();
    head(&["--profile", "second"], "second high").quit();
    head(&["--effort", "low"], "first low").quit();
    // A newer session that does not load is no memory: the one before it is.
    let newest = run("first", "low");
    head(&[], "first low").quit();
    fs::write(newest.join("conversation.jsonl"), "not json\n").unwrap();
    head(&[], "first high").quit();
    peer.finish();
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

#[path = "shared.rs"]
pub(super) mod shared;

#[path = "scripted.rs"]
mod scripted;

// Live control is another real CLI view; reuse the gated provider and PTY.
