//! The terminal owns the alternate screen, draws one frame per redraw, and lends
//! the screen to another program.
use super::{
    canvas::Canvas,
    input::Keys,
    line::safe,
    palette::Drawn,
    state::{Selection, State},
};
use lh_core::error::{Error, Result};
use lh_host::{cancel, view};
use std::{
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

const HIDE: &str = "\x1b[?25l";
const SHOW: &str = "\x1b[?25h";
const BEGIN: &str = "\x1b[?2026h\x1b[?25l\x1b[?7l";
const END: &str = "\x1b[?7h\x1b[?2026l";
const MARK: &str = "\x1b(B";
const TITLE: &str = "\x1b]2;";
const RESET: &str = "\x1b[0m";
/// The alternate screen, then bracketed paste, unambiguous keys (the kitty protocol) so Shift-Enter
/// is not Enter, and the mouse: the wheel, the clicks and the drags. A drag on a row no click acts
/// on selects its text in the frame, so the terminal's own selection is only needed from the
/// keyboard. A terminal keeps one key-flag stack per screen, so the flags are pushed after the
/// alternate screen is taken and popped before it is left: the shell's screen never keeps them.
const ENTER: &str = "\x1b[?1049h\x1b[?2004h\x1b[>1u\x1b[?1002h\x1b[?1006h";
const LEAVE: &str = "\x1b[?2004l\x1b[<1u\x1b[?1002l\x1b[?1006l\x1b[?1049l";
/// Saves the window title on the terminal's stack, and takes it back again.
const PUSH_TITLE: &str = "\x1b[22;0t";
const POP_TITLE: &str = "\x1b[23;0t";
/// Records whether the title is saved, since a panic restores twice but pops once.
static TITLE_SAVED: AtomicBool = AtomicBool::new(false);
/// Holds the terminal settings from before raw mode, for every restore.
static COOKED: OnceLock<libc::termios> = OnceLock::new();

pub fn require_terminal() -> Result<()> {
    if !io::stdin().is_terminal()
        || !io::stdout().is_terminal()
        || std::env::var("TERM").as_deref() == Ok("dumb")
    {
        return Err(Error::new("TuiRequiresTerminal"));
    }
    Ok(())
}

/// Takes the terminal into raw mode and the alternate screen, which the previous screen
/// comes back from on exit. The screen holds the transcript, the log and the turn's unfinished
/// rows from the top down, with the input and its status line under them; a frame writes only
/// the rows that changed, and a resize or a lend throws the retained paint away.
pub(crate) struct Terminal {
    /// The reader asked for rows older than the ones kept and wants them read back.
    wants: bool,
    lost: Option<Error>,
    size: (u16, u16),
    title: String,
    /// The last frame, kept for the diff and for copying a selection.
    canvas: Option<Canvas>,
    sources: Vec<Option<(u64, usize)>>,
    presented: Option<lh_front::view::Presentation>,
    pub(crate) colors: Drawn,
    pub(crate) keys: Keys,
}
impl Terminal {
    pub(crate) fn enter(colors: Drawn) -> Result<Self> {
        let size = size().unwrap_or((0, 0));
        raw()?;
        // The cursor stays hidden until the first frame places it, since a return to this screen
        // leaves it wherever the program stopped.
        Ok(Self {
            wants: false,
            lost: None,
            size,
            title: String::new(),
            canvas: None,
            sources: Vec::new(),
            presented: None,
            colors,
            keys: Keys::default(),
        })
    }
    /// The reader is at the oldest row and asks for more.
    pub(crate) fn wants(&self) -> bool {
        self.wants
    }
    pub(crate) fn resized(&mut self) -> Result<bool> {
        if !cancel::take_resize() {
            return Ok(false);
        }
        let next = size()?;
        let changed = next != self.size;
        self.size = next;
        if changed {
            self.canvas = None;
        }
        Ok(changed)
    }
    pub(crate) fn draw(&mut self, state: &mut State) -> Result<()> {
        if let Some(error) = &self.lost {
            return Err(error.clone());
        }
        let title = match state.meta.name.as_deref() {
            Some(name) => format!("{} · {name}", lh_host::NAME),
            None => lh_host::NAME.into(),
        };
        let mut out = String::from(BEGIN);
        if title != self.title {
            out.push_str(&format!("{TITLE}{}\x07", safe(&title)));
        }
        let (width, height) = self.size;
        let repaint = state.local.take_repaint();
        let bell = state.take_notification();
        let frame = state.frame(width.into(), height.into());
        // A frame installs its actual dimensions before it checks whether the exact question panel
        // survived clipping, so the capture still precedes painting.
        let presentation = state.view.presentation();
        self.wants = frame.wants;
        self.sources = (0..frame.rows.len())
            .map(|row| {
                let local = &state.local;
                let id = local.row_id(row)?;
                let body = local.ids.iter().position(|held| *held == id)?;
                let absolute = match (local.sticky, row) {
                    (Some(pinned), 0) => pinned,
                    (Some(_), row) => local.shown.0 + row - 1,
                    (None, row) => local.shown.0 + row,
                };
                Some((
                    id,
                    absolute.checked_sub(local.head_rows.len() + local.starts[body])?,
                ))
            })
            .collect();
        let frame = lh_front::grid::Frame::from_lines(
            lh_front::grid::Size {
                width: frame.size.width,
                height: frame.size.height,
            },
            frame.rows,
            frame.cursor,
        );
        let canvas = Canvas::frame(frame, &self.colors, state.local.selection);
        out.push_str(&canvas.ansi(if repaint { None } else { self.canvas.as_ref() }));
        match canvas.cursor() {
            Some((column, row)) => out.push_str(&format!("\x1b[{};{}H{SHOW}", row + 1, column + 1)),
            None => out.push_str(HIDE),
        }
        out.push_str(END);
        // Publish presentation only AFTER the complete synchronized frame was flushed. No key
        // drained while painting can answer an unseen target.
        show(&out)?;
        // Never authorize a fresh target over queued input, even a flood larger than one finite
        // batch. Keep ordinary typing; route it without consent.
        let presentation =
            if presentation.is_some() && presentation != self.presented && self.keys.pending()? {
                None
            } else {
                presentation
            };
        self.presented = presentation.clone();
        state.view.presented(presentation);
        self.title = title;
        self.canvas = Some(canvas);
        // The notification follows publication: a key sent after it rang reaches a question that is
        // already answerable, never the check.
        if !bell.is_empty() {
            show(&bell)?;
        }
        Ok(())
    }
    pub(crate) fn presentation(&self) -> Option<lh_front::view::Presentation> {
        self.presented.clone()
    }
    pub(crate) fn selected(&self, selection: &Selection, state: &State) -> Option<String> {
        let canvas = self.canvas.as_ref()?;
        let ((top, _), (bottom, _)) = selection.ordered();
        let sources: Vec<_> = self
            .sources
            .iter()
            .enumerate()
            .map(|(row, source)| {
                if row >= top && row <= bottom {
                    *source
                } else {
                    None
                }
            })
            .collect();
        let breaks = lh_front::grid::copy_breaks(&state.core.body, canvas.width(), &sources);
        canvas.selected(selection, &breaks)
    }
    /// Puts `text` on the clipboard as OSC 52 carries it: the sequence every terminal with a copy
    /// path reads, and one that needs no program of its own. A view inside tmux hands it the text
    /// too, since OSC 52 stops at the pane tmux holds.
    pub(crate) fn copy(&self, text: &str, tmux: bool) -> Result<()> {
        show(&format!(
            "\x1b]52;c;{}\x1b\\",
            lh_core::base64::standard(text.as_bytes())
        ))?;
        io::stdout().flush()?;
        if tmux {
            // A tmux that refuses is no clipboard of tmux's, and it already has the sequence above:
            // nothing here is worth failing a copy.
            let _ = tmux_copy(text);
        }
        Ok(())
    }
    /// Gives the screen to `program FILE` and takes it again on return. It calls `idle` while the
    /// program runs, until `idle` returns false. It fails with the program's error or `failed`, or
    /// with the terminal's, which it keeps for the next draw.
    pub(crate) fn lend(
        &mut self,
        program: &str,
        path: &Path,
        failed: &'static str,
        mut idle: impl FnMut() -> bool,
    ) -> Result<()> {
        let lent: Result<io::Result<std::process::ExitStatus>> =
            (|| -> Result<io::Result<std::process::ExitStatus>> {
                // The program's screen is not this frame: a reader waiting for
                // a cursor must not take the old one for the new screen's.
                show(MARK)?;
                restore();
                let status = cancel::Lent::install().map(|_lent| {
                    // The variable is shell text, as with git: `code --wait` works.
                    let mut child = std::process::Command::new("/bin/sh")
                        .arg("-c")
                        .arg(format!("{program} \"$1\""))
                        .arg("sh")
                        .arg(path)
                        .spawn()?;
                    while child.try_wait()?.is_none() && idle() {}
                    child.wait()
                });
                self.reenter()?;
                // A sequence cut by the hand-over is not a key, and the title is the program's
                // again. What it left on the screen is not this view's: the next draw, after the
                // view has read the log again, writes the transcript from the top.
                self.keys.clear();
                self.keys.resume();
                self.title.clear();
                status
            })();
        match lent {
            Err(error) => {
                self.lost = Some(error.clone());
                Err(error)
            }
            Ok(Ok(status)) if status.success() => Ok(()),
            Ok(Ok(status)) => Err(view::program_error(failed, status)),
            Ok(Err(error)) => Err(error.into()),
        }
    }
    fn reenter(&mut self) -> Result<()> {
        raw()?;
        show(HIDE)?;
        // A new frame begins here: a test or reader waiting for the previous frame's cursor must
        // not take it for this screen's.
        show(MARK)?;
        self.size = size()?;
        self.canvas = None;
        Ok(())
    }
}
fn show(frame: &str) -> Result<()> {
    let mut out = io::stdout();
    out.write_all(frame.as_bytes())?;
    out.flush()?;
    Ok(())
}
/// Hands `text` to the tmux the view runs in, which keeps it as its newest buffer and, on a
/// tmux that can, writes it to the terminal outside tmux: the clipboard a selection is
/// expected on. `-w` is newer than the pane, so a tmux without it keeps the buffer alone.
fn tmux_copy(text: &str) -> Option<()> {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let attempts: [&[&str]; 2] = [&["load-buffer", "-w", "-"], &["load-buffer", "-"]];
    for flags in attempts {
        let mut child = (Command::new("tmux"))
            .args(flags)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        child.stdin.as_mut()?.write_all(text.as_bytes()).ok()?;
        // Closing the buffer is what tells tmux the text is whole.
        drop(child.stdin.take());
        if child.wait().is_ok_and(|status| status.success()) {
            return Some(());
        }
    }
    None
}

fn size() -> Result<(u16, u16)> {
    // SAFETY: TIOCGWINSZ fills the zeroed winsize it is given.
    unsafe {
        let mut size: libc::winsize = std::mem::zeroed();
        if libc::ioctl(1, libc::TIOCGWINSZ, &mut size) != 0 {
            return Err(Error::new("TerminalFailed"));
        }
        Ok((size.ws_col, size.ws_row))
    }
}
/// Puts the terminal in raw mode: bytes as typed, no echo, no line editing, and no signals
/// from keys.
fn raw() -> Result<()> {
    // SAFETY: termios is plain data that tcgetattr fills.
    unsafe {
        let mut settings: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(0, &mut settings) != 0 {
            return Err(Error::new("TerminalFailed"));
        }
        let cooked = *COOKED.get_or_init(|| settings);
        settings = cooked;
        libc::cfmakeraw(&mut settings);
        if libc::tcsetattr(0, libc::TCSANOW, &settings) != 0 {
            return Err(Error::new("TerminalFailed"));
        }
    }
    let saved = TITLE_SAVED.swap(true, Ordering::Relaxed);
    show(&format!("{ENTER}{}", if saved { "" } else { PUSH_TITLE }))
}
/// Restores the terminal, safely at any time, also from the panic hook: leaving the alternate
/// screen twice prints nothing the second time.
pub(crate) fn restore() {
    let saved = TITLE_SAVED.swap(false, Ordering::Relaxed);
    let pop = if saved { POP_TITLE } else { "" };
    let _ = show(&format!("{RESET}{END}{LEAVE}{pop}{SHOW}"));
    if let Some(cooked) = COOKED.get() {
        // SAFETY: the settings came from tcgetattr.
        unsafe { libc::tcsetattr(0, libc::TCSANOW, cooked) };
    }
}
impl Drop for Terminal {
    fn drop(&mut self) {
        restore();
    }
}
/// Holds `text` in a private directory of the temporary directory, both removed on drop. The
/// directory keeps the file private even when an editor saves by writing a new file with
/// looser modes.
pub(crate) struct Temp(pub(crate) PathBuf);
impl Temp {
    pub(crate) fn new(text: &str) -> Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let dir = std::env::temp_dir().join(format!("lh-{}", lh_host::file::random()?));
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let temp = Self(dir.join("conversation.md"));
        lh_host::file::create_file(&temp.0, text.as_bytes())?;
        Ok(temp)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        if let Some(dir) = self.0.parent() {
            let _ = std::fs::remove_dir(dir);
        }
    }
}
pub(crate) fn program(names: &[&str], default: &str) -> String {
    names
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| default.into())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    // Pure source regressions for the observer used by perf. No PTY, process,
    // wall-clock read, or measured budget: native/test execution stays separate.
    #[test]
    fn perf_observer_waits_for_the_native_synchronized_end_not_cursor_visibility() {
        use lh_testkit::terminal::Observer;
        use std::time::Duration;
        let mut observer = Observer::default();
        let fence = observer.expect(b"P1-tail-sentinel");
        observer.feed(BEGIN.as_bytes(), Duration::ZERO);
        observer.feed(b"P1-tail-sentinel", Duration::ZERO);
        observer.feed(SHOW.as_bytes(), Duration::from_millis(1));
        assert!(
            observer.frame_after(fence).is_none(),
            "cursor show precedes synchronized end"
        );
        assert!(!observer.quiet(Duration::from_secs(1), Duration::from_millis(25)));
        observer.feed(END.as_bytes(), Duration::from_millis(2));
        let frame = observer.frame_after(fence).expect("complete native frame");
        assert_eq!((frame.sequence, frame.at), (1, Duration::from_millis(2)));
        assert!(observer.quiet(Duration::from_millis(27), Duration::from_millis(25)));
    }

    #[test]
    fn perf_observer_fences_every_split_of_literal_synchronized_frames() {
        use lh_testkit::terminal::Observer;
        use std::time::Duration;
        // Independent literal wire, including cursor hide at BEGIN, cursor
        // show before END, and both split DEC2026 markers sharing a prefix.
        let wire = b"\x1b[?2026h\x1b[?25l\x1b[?7lP1-tail-sentinel\x1b[?25h\x1b[?7h\x1b[?2026l";
        for split in 1..wire.len() {
            let mut observer = Observer::default();
            let first = observer.expect(b"P1-tail-sentinel");
            observer.feed(&wire[..split], Duration::ZERO);
            assert!(
                observer.frame_after(first).is_none(),
                "incomplete split {split}"
            );
            observer.feed(&wire[split..], Duration::from_millis(1));
            assert_eq!(
                observer.frame_after(first).unwrap().at,
                Duration::from_millis(1)
            );

            let mut observer = Observer::default();
            observer.feed(&wire[..split], Duration::ZERO);
            let fence = observer.expect(b"P1-tail-sentinel");
            observer.feed(&wire[split..], Duration::from_millis(1));
            assert!(
                observer.frame_after(fence).is_none(),
                "pre-fence split {split}"
            );
            observer.feed(wire, Duration::from_millis(2));
            assert_eq!(
                observer.frame_after(fence).unwrap().sequence,
                2,
                "new frame after split {split}"
            );
        }
        // A partial unrelated CSI must not be confused with a split BEGIN
        // and reserve/skip the first genuinely new frame after the fence.
        let mut observer = Observer::default();
        observer.feed(b"\x1b[?", Duration::ZERO);
        let fence = observer.expect(b"P1-tail-sentinel");
        observer.feed(b"25h", Duration::ZERO);
        observer.feed(wire, Duration::from_millis(1));
        assert_eq!(observer.frame_after(fence).unwrap().sequence, 1);
    }

    #[test]
    fn perf_observer_requires_same_frame_content_and_bounds_failure_capture() {
        use lh_testkit::terminal::{CAPTURE, Observer};
        use std::time::Duration;
        let mut observer = Observer::default();
        let fence = observer.expect(b"P1-tail-sentinel");
        observer.feed(b"P1-tail-sentinel\x1b(B\x1b[?25h", Duration::ZERO);
        assert!(
            observer.frame_after(fence).is_none(),
            "unframed text/legacy markers are not proof"
        );
        observer.feed(b"\x1b[?2026hP1-tail-\x1b[?2026l", Duration::ZERO);
        observer.feed(b"\x1b[?2026hsentinel\x1b[?2026l", Duration::ZERO);
        assert!(
            observer.frame_after(fence).is_none(),
            "sentinel cannot join different frames"
        );
        assert!(observer.quiet(Duration::from_secs(1), Duration::from_millis(25)));
        observer.feed(b"\x1b[?2026h", Duration::from_secs(1));
        assert!(
            !observer.quiet(Duration::from_secs(2), Duration::from_millis(25)),
            "an unfinished frame is not settled"
        );

        let mut observer = Observer::default();
        observer.feed(&vec![b'x'; CAPTURE + 7], Duration::ZERO);
        let (captured, discarded) = observer.captured();
        assert_eq!((captured.len(), discarded), (CAPTURE, 7));
        // The opaque fence continues to work after captured bytes are evicted.
        let fence = observer.expect(b"tail");
        observer.feed(b"\x1b[?2026htail\x1b[?2026l", Duration::from_millis(1));
        assert_eq!(observer.frame_after(fence).unwrap().sequence, 1);
    }

    /// A terminal never drawn on, for tests of what commands do. Its viewport is fixed, so no
    /// size is asked of the test runner's stdout, and it is never dropped, so it never restores the
    /// test runner's terminal.
    pub(crate) fn undrawn() -> std::mem::ManuallyDrop<Terminal> {
        std::mem::ManuallyDrop::new(Terminal {
            wants: false,
            lost: None,
            size: (80, 24),
            title: String::new(),
            canvas: None,
            sources: Vec::new(),
            presented: None,
            colors: Drawn::default(),
            keys: Keys::default(),
        })
    }
}
