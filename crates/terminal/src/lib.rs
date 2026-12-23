//! A session-independent tty: bytes to keys, lines to rows, scoped restoration.
#![deny(unreachable_pub, clippy::pub_use)]

mod decoder;
mod painter;
mod palette;
mod report;
mod signals;

use decoder::Decoder;
use lh_core::error::{Error, Result};
use lh_front::Line;
use lh_front::keys::{Key, Mouse};
use lh_front::notify::{How, Record, Ring};
use lh_front::theme::Theme;
use painter::Frame;
use palette::Env;
use signals::Signals;
use std::{
    ffi::{CStr, OsStr},
    fs::{File, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, BorrowedFd, RawFd},
        unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    },
    time::{Duration, Instant},
};

/// Kitty's disambiguated keys, and the event types that tell a press from the
/// one key held down. A terminal that knows neither ignores the flags and sends
/// keys as it always did.
const ENTER: &[u8] =
    b"\x1b[22;0t\x1b[?1049h\x1b[?2004h\x1b[?1004h\x1b[?1000h\x1b[?1002h\x1b[?1006h\x1b[>3u";
const LEAVE: &[u8] =
    b"\x1b[0m\x1b[?25h\x1b[?7h\x1b[?2026l\x1b[?2004l\x1b[?1004l\x1b[?1002l\x1b[?1000l\x1b[?1006l\x1b[<1u\x1b[23;0t\x1b[?1049l";
const ESC_WAIT: Duration = Duration::from_millis(30);
/// How long leaving waits for the terminal to take what restores it.
const LEAVE_WAIT: Duration = Duration::from_secs(1);
const MAX_BATCH: usize = 256;

/// An occurrence at the tty boundary, never an application action.
#[derive(Debug, PartialEq, Eq)]
pub enum Input {
    Key(Key),
    Paste(String),
    /// A pointer event on a terminal cell.
    Mouse(Mouse),
    /// The terminal gained or lost the person's focus.
    Focused(bool),
    Resize {
        width: u16,
        height: u16,
    },
    Woken,
    Resumed,
}

/// Owns one tty; dropping it restores modes before closing its descriptor.
/// The process must continue calling wait to dispatch handled signals.
/// Install process signal handlers before enter; their dispositions are saved and forwarded.
/// A caret is (row, column), each from 0.
pub struct Terminal {
    tty: File,
    cooked: libc::termios,
    original_flags: i32,
    active: bool,
    screen: bool,
    size: (u16, u16),
    decoder: Decoder,
    escape_at: Option<Instant>,
    frame: Option<Frame>,
    /// The last title written during this entry into the terminal.
    title: Option<String>,
    /// What the terminal was told this client is doing, during this entry.
    reported: report::Reported,
    theme: Theme,
    signals: Option<Signals>,
    /// The signal that ended the loop, if one did: the terminal is given
    /// back first and the process ends with it once whoever holds it has
    /// finished, which is how what is typed is kept before a hangup takes
    /// the client.
    ended: Option<i32>,
}

impl Terminal {
    /// Takes raw mode, alternate screen, bracketed paste, focus reports and kitty
    /// keys with their event types. The restore guard exists before the first
    /// mode change.
    pub fn enter() -> Result<Self> {
        // SAFETY: isatty only inspects these standard descriptors.
        if unsafe { libc::isatty(0) != 1 || libc::isatty(1) != 1 }
            || std::env::var("TERM").as_deref() == Ok("dumb")
        {
            return Err(Error::new("TerminalRequiresTty"));
        }
        let signals = Signals::install()?;
        // Opened by its own name, never as `/dev/tty`, which macOS cannot
        // poll. A second open, so nonblocking mode is not put on the
        // descriptors the parent shares.
        let mut name = [0u8; 256];
        // SAFETY: the buffer is writable for the length given; a name that fits ends in NUL.
        let named = unsafe { libc::ttyname_r(0, name.as_mut_ptr().cast(), name.len()) };
        if named != 0 {
            return Err(io::Error::from_raw_os_error(named).into());
        }
        let name =
            CStr::from_bytes_until_nul(&name).map_err(|_| Error::new("TerminalRequiresTty"))?;
        let tty = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(OsStr::from_bytes(name.to_bytes()))?;
        Self::on_tty(tty, Some(signals), |terminal| terminal.write(ENTER))
    }

    fn on_tty(
        tty: File,
        signals: Option<Signals>,
        enter: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<Self> {
        // SAFETY: zeroed storage is filled by tcgetattr before it is used.
        let mut cooked = unsafe { std::mem::zeroed() };
        // SAFETY: tty is live and cooked is writable termios storage.
        check(unsafe { libc::tcgetattr(tty.as_raw_fd(), &mut cooked) })?;
        // SAFETY: F_GETFL takes no third argument and tty is live.
        let original_flags = check(unsafe { libc::fcntl(tty.as_raw_fd(), libc::F_GETFL) })?;
        let mut terminal = Self {
            tty,
            cooked,
            original_flags,
            active: true,
            screen: false,
            size: (0, 0),
            decoder: Decoder::default(),
            escape_at: None,
            frame: None,
            title: None,
            reported: report::Reported::default(),
            theme: Env::from_env().theme(&Theme::default()),
            signals,
            ended: None,
        };
        terminal.raw()?;
        terminal.size = terminal.dimensions()?;
        terminal.screen = true;
        enter(&mut terminal)?;
        Ok(terminal)
    }

    /// Last observed tty size; wait reports subsequent changes.
    pub fn size(&self) -> (u16, u16) {
        self.size
    }

    /// Waits for input, a readable wake descriptor if one is given, or until `timeout` passes.
    /// Returns at most 256 occurrences, feeding bounded 4 KiB chunks to the decoder.
    /// The caller owns and drains the wake descriptor.
    pub fn wait(
        &mut self,
        wake: Option<BorrowedFd<'_>>,
        timeout: Option<Duration>,
    ) -> Result<Vec<Input>> {
        if !self.active {
            return Err(Error::new("TerminalClosed"));
        }
        // A timeout is relative so a caller never mixes its own clock with the real one.
        let deadline = timeout.map(|timeout| Instant::now() + timeout);

        let mut batch = Vec::new();
        loop {
            if let Some(flags) = self.signals.as_ref().map(Signals::take) {
                self.ended(flags)?;

                if signals::has(flags, libc::SIGTSTP) {
                    self.suspend()?;
                    batch.push(Input::Resumed);
                } else if signals::has(flags, libc::SIGCONT) {
                    self.restore();
                    self.resume()?;
                    batch.push(Input::Resumed);
                }
            }

            let size = self.dimensions()?;
            if size != self.size {
                self.size = size;
                self.frame = None;
                batch.push(Input::Resize {
                    width: size.0,
                    height: size.1,
                });
            }
            let now = Instant::now();
            let expired = self.escape_at.is_some_and(|at| at <= now);
            while batch.len() < MAX_BATCH {
                let Some(input) = self.decoder.next(expired) else {
                    break;
                };
                if input == Input::Key(Key::control('z')) {
                    self.suspend()?;
                    batch.push(Input::Resumed);
                } else {
                    batch.push(input);
                }
            }
            if self.decoder.waiting() {
                self.escape_at.get_or_insert(now + ESC_WAIT);
            } else {
                self.escape_at = None;
            }
            if !batch.is_empty() || deadline.is_some_and(|at| at <= now) {
                return Ok(batch);
            }
            let until = match (deadline, self.escape_at) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            let mut fds = [
                pollfd(self.fd()),
                pollfd(wake.map_or(-1, |wake| wake.as_raw_fd())),
                pollfd(self.signals.as_ref().map_or(-1, Signals::fd)),
            ];
            poll(&mut fds, until)?;
            if fds[1].revents & libc::POLLNVAL != 0 {
                return Err(Error::new("TerminalInvalidWake"));
            }
            if fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                batch.push(Input::Woken);
            }
            if fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                return Err(Error::new("TerminalClosed"));
            }
            if fds[0].revents & libc::POLLIN != 0 {
                let mut bytes = [0u8; 4096];
                // SAFETY: fd is live and bytes is writable; raw input is nonblocking.
                let count =
                    unsafe { libc::read(self.fd(), bytes.as_mut_ptr().cast(), bytes.len()) };
                if count < 0 {
                    let error = io::Error::last_os_error();
                    if !matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) {
                        return Err(error.into());
                    }
                } else if count == 0 {
                    return Err(Error::new("TerminalClosed"));
                } else {
                    self.decoder.push(&bytes[..count as usize]);
                }
            }
        }
    }

    /// Draws from here on in `theme`, as far as this terminal can show it.
    pub fn dress(&mut self, theme: &Theme) {
        self.theme = Env::from_env().theme(theme);
    }

    /// Paints rows top-to-bottom in one synchronized update, diffing the last flush.
    /// Rejects a row above min(16 * width, 16384) source characters, never silently truncating it.
    pub fn paint(&mut self, lines: &[Line], caret: Option<(u16, u16)>) -> Result<()> {
        if !self.active {
            return Err(Error::new("TerminalClosed"));
        }
        let frame = Frame::new(self.size, lines, caret, &self.theme)?;
        let bytes = frame.diff(self.frame.as_ref());
        if let Err(error) = self.write(&bytes) {
            self.frame = None;
            return Err(error);
        }
        self.frame = Some(frame);
        Ok(())
    }

    /// Sends UTF-8 text to the clipboard with OSC 52 and base64 encoding.
    pub fn copy(&mut self, text: &str) -> Result<()> {
        if !self.active {
            return Err(Error::new("TerminalClosed"));
        }
        let encoded = lh_core::base64::standard(text.as_bytes());

        self.write(format!("\x1b]52;c;{encoded}\x1b\\").as_bytes())
    }

    /// Writes a bounded, control-free window title only when it changes.
    pub fn title(&mut self, text: &str) -> Result<()> {
        if !self.active {
            return Err(Error::new("TerminalClosed"));
        }
        let text = report::plain(text);
        if self.title.as_ref() == Some(&text) {
            return Ok(());
        }

        self.write(format!("\x1b]2;{text}\x1b\\").as_bytes())?;
        self.title = Some(text);
        Ok(())
    }

    /// Tells the person what `ring` says, in the ways asked for.
    pub fn ring(&mut self, ring: &Ring, how: &[How]) -> Result<()> {
        if !self.active {
            return Err(Error::new("TerminalClosed"));
        }
        let tmux = std::env::var_os("TMUX").is_some_and(|tmux| !tmux.is_empty());

        self.write(report::ring(ring, how, tmux).as_bytes())
    }

    /// Tells the terminal what each of `records` is doing, where it has not
    /// been told that already, and that the others are no more.
    pub fn report(&mut self, records: &[Record]) -> Result<()> {
        if !self.active {
            return Err(Error::new("TerminalClosed"));
        }
        let bytes = self.reported.change(records);

        if bytes.is_empty() {
            return Ok(());
        }
        self.write(bytes.as_bytes())
    }

    /// Says one operating system command the caller wrote whole.
    pub fn command(&mut self, body: &str) -> Result<()> {
        if !self.active {
            return Err(Error::new("TerminalClosed"));
        }
        debug_assert!(!body.contains(char::is_control));

        self.write(format!("\x1b]{body}\x1b\\").as_bytes())
    }

    /// Lends the terminal to a program of the person's while `run` runs it:
    /// their editor. It gets the terminal as lh found it, and lh takes it
    /// again after. A stop asked of that program stops lh with it, as a
    /// shell expects of a job, and what was typed to it is not lh's.
    pub fn lend<T>(&mut self, run: impl FnOnce() -> T) -> Result<T> {
        if !self.active {
            return Err(Error::new("TerminalClosed"));
        }
        self.restore();

        // SAFETY: save and replace SIGTSTP disposition for native job control.
        let old = unsafe { libc::signal(libc::SIGTSTP, libc::SIG_DFL) };
        let result = run();
        // SAFETY: reinstall the saved disposition once the program is gone.
        unsafe {
            libc::signal(libc::SIGTSTP, old);
        }

        // An interrupt typed to the program was the program's.
        if let Some(signals) = &self.signals {
            signals.forget(&[libc::SIGINT, libc::SIGTSTP, libc::SIGCONT]);
        }
        self.resume()?;
        Ok(result)
    }

    /// Discards decoded and kernel-buffered input at this instant.
    pub fn discard_input(&mut self) -> Result<()> {
        if !self.active {
            return Err(Error::new("TerminalClosed"));
        }
        self.decoder = Decoder::default();
        self.escape_at = None;
        // SAFETY: tty is live; TCIFLUSH discards input only, including queued driver bytes.
        check(unsafe { libc::tcflush(self.fd(), libc::TCIFLUSH) })?;
        Ok(())
    }

    fn fd(&self) -> RawFd {
        self.tty.as_raw_fd()
    }

    fn raw(&mut self) -> Result<()> {
        let mut raw = self.cooked;
        // SAFETY: raw is a valid local termios; tty is live.
        unsafe {
            libc::cfmakeraw(&mut raw);
        }
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        self.active = true;
        // SAFETY: flags and termios are valid for this owned tty.
        check(unsafe {
            libc::fcntl(
                self.fd(),
                libc::F_SETFL,
                self.original_flags | libc::O_NONBLOCK,
            )
        })?;
        // SAFETY: raw points to initialized termios for the live tty.
        check(unsafe { libc::tcsetattr(self.fd(), libc::TCSANOW, &raw) })?;
        Ok(())
    }

    fn dimensions(&self) -> Result<(u16, u16)> {
        // SAFETY: winsize is filled by ioctl on success.
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        // SAFETY: ioctl expects a writable winsize for TIOCGWINSZ.
        check(unsafe { libc::ioctl(self.fd(), libc::TIOCGWINSZ, &mut size) })?;
        let size = (size.ws_col.max(1), size.ws_row.max(1));
        if usize::from(size.0) * usize::from(size.1) > 1_048_576 {
            return Err(Error::new("TerminalSizeLimit"));
        }
        Ok(size)
    }

    /// A signal to end among `flags`: the terminal is given back, and the
    /// signal waits for whoever holds it, which ends the process with
    /// [`Terminal::end`] once it has kept what it holds. Nothing of a person's
    /// is dropped for a hangup that arrives with the terminal still theirs.
    fn ended(&mut self, flags: u64) -> Result<()> {
        for signal in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
            if signals::has(flags, signal) {
                self.restore();
                self.signals.as_mut().expect("installed signals").restore();
                self.ended = Some(signal);
                return Err(Error::new("TerminalInterrupted"));
            }
        }

        Ok(())
    }

    /// Gives the terminal back, and leaves the signal that ended the loop
    /// waiting for [`Terminal::end`]: a client that has something to say of
    /// what it kept says it with the screen the person's again, and the
    /// signal goes on after that.
    pub fn give_back(&mut self) {
        self.restore();
    }

    /// Ends the process with the signal that ended the loop, if one did: the
    /// signal goes on to what the process had for it, as ending always has.
    /// A signal that was not dispatched by `wait` is no part of this.
    pub fn end(&mut self) {
        let signal = self.ended.take();

        self.restore();
        if let Some(signal) = signal {
            // SAFETY: the terminal is given back, and the disposition the
            // process had for this signal is the one restored above.
            unsafe {
                libc::raise(signal);
            }
        }
    }

    /// Writes all of `bytes`. A terminal that takes nothing for a while (a
    /// stalled link, a stopped emulator) is waited for, as every terminal
    /// program waits for its terminal: leaving would cost the person their
    /// place. A signal to end ends the wait.
    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.send(bytes, None)
    }

    /// Writes all of `bytes`, by `deadline` if there is one. Only a write
    /// without one looks at signals: the one with is the answer to them.
    fn send(&mut self, mut bytes: &[u8], deadline: Option<Instant>) -> Result<()> {
        while !bytes.is_empty() {
            if deadline.is_some_and(|at| at <= Instant::now()) {
                return Err(Error::new("TerminalWriteTimeout"));
            }

            let signals = match (deadline, &self.signals) {
                (None, Some(signals)) => signals.fd(),
                _ => -1,
            };
            let mut fds = [
                libc::pollfd {
                    fd: self.fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                },
                pollfd(signals),
            ];
            poll(&mut fds, deadline)?;

            if fds[1].revents & libc::POLLIN != 0 {
                let flags = self.signals.as_ref().expect("its descriptor").peek();
                self.ended(flags)?;
            }
            if fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                return Err(Error::new("TerminalClosed"));
            }
            if fds[0].revents & libc::POLLOUT == 0 {
                continue;
            }

            // SAFETY: bytes remains readable for its length and tty is live/nonblocking.
            let written = unsafe { libc::write(self.fd(), bytes.as_ptr().cast(), bytes.len()) };
            if written < 0 {
                let error = io::Error::last_os_error();
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) {
                    continue;
                }
                return Err(error.into());
            }
            if written == 0 {
                return Err(Error::new("TerminalClosed"));
            }
            bytes = &bytes[written as usize..];
        }

        Ok(())
    }

    fn restore(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        self.title = None;
        // Restore the driver even when the output is broken or blocked.
        // SAFETY: cooked and original_flags were saved from this live tty.
        unsafe {
            libc::tcsetattr(self.fd(), libc::TCSANOW, &self.cooked);
        }
        if std::mem::take(&mut self.screen) {
            // A shell or an editor has the terminal next, and what lh was
            // doing is not what they do.
            let mut bytes = std::mem::take(&mut self.reported).clear().into_bytes();
            bytes.extend_from_slice(LEAVE);
            let _ = self.send(&bytes, Some(Instant::now() + LEAVE_WAIT));
        }
        // SAFETY: restore the descriptor's original file status flags.
        unsafe {
            libc::fcntl(self.fd(), libc::F_SETFL, self.original_flags);
        }
    }

    fn resume(&mut self) -> Result<()> {
        self.raw()?;
        self.screen = true;
        self.write(ENTER)?;
        self.discard_input()?;
        self.size = self.dimensions()?;
        self.frame = None;
        Ok(())
    }

    fn suspend(&mut self) -> Result<()> {
        self.restore();
        // SAFETY: save and replace SIGTSTP disposition for native job control.
        let old = unsafe { libc::signal(libc::SIGTSTP, libc::SIG_DFL) };
        // SAFETY: raise the default stop signal only after restoring the tty.
        unsafe {
            libc::raise(libc::SIGTSTP);
        }
        // SAFETY: reinstall the saved disposition after continuation.
        unsafe {
            libc::signal(libc::SIGTSTP, old);
        }
        if let Some(signals) = &self.signals {
            signals.forget(&[libc::SIGCONT]);
        }
        self.resume()
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // A caller that went without ending is ended as it would have been:
        // a signal is never swallowed by the terminal being given back.
        self.end();
    }
}

fn check(value: i32) -> Result<i32> {
    if value < 0 {
        Err(io::Error::last_os_error().into())
    } else {
        Ok(value)
    }
}

fn pollfd(fd: RawFd) -> libc::pollfd {
    libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }
}

fn poll(fds: &mut [libc::pollfd], deadline: Option<Instant>) -> Result<()> {
    loop {
        let wait = deadline.map_or(-1, |at| {
            let left = at.saturating_duration_since(Instant::now());
            left.as_millis()
                .saturating_add(u128::from(left.subsec_nanos() % 1_000_000 != 0))
                .min(i32::MAX as u128) as i32
        });
        // SAFETY: fds contains initialized writable pollfd values.
        let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, wait) };
        if result >= 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error.into());
        }
        // A signal's self-pipe is readable; retry to dispatch it in the caller.
    }
}

#[cfg(test)]
mod tests;
