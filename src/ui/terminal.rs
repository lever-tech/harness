//! The terminal: the alternate screen, a frame per redraw, and lending it to
//! another program.
use super::{
    canvas::Canvas,
    input::Keys,
    line::{Line, safe},
    palette::Drawn,
    state::{Selection, State},
};
use crate::{
    cancel,
    error::{Error, Result},
    executor,
};
use lh_core::state::Frame;
use std::{
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};
use termion::screen::{ToAlternateScreen, ToMainScreen};

const HIDE: &str = "\x1b[?25l";
const SHOW: &str = "\x1b[?25h";
/// A frame boundary no terminal can see: it makes G0 US-ASCII, which the
/// frame's own bytes already are. The cursor hide it replaces made every
/// redraw a blink, and a running turn redraws forty times a second.
const MARK: &str = "\x1b(B";
const TITLE: &str = "\x1b]2;";
const RESET: &str = "\x1b[0m";
/// Bracketed paste, unambiguous keys (the kitty protocol) so Shift-Enter is
/// not Enter, and the mouse: the wheel, the clicks, and the drags. A drag on
/// a row no click acts on selects its text in the frame, so the terminal's
/// own selection is only needed from the keyboard.
const ENTER: &str = "\x1b[?2004h\x1b[>1u\x1b[?1002h\x1b[?1006h";
const LEAVE: &str = "\x1b[?2004l\x1b[<1u\x1b[?1002l\x1b[?1006l";
/// Save the window title on the terminal's stack, and take it back.
const PUSH_TITLE: &str = "\x1b[22;0t";
const POP_TITLE: &str = "\x1b[23;0t";
/// Whether the title is saved: popped once, though a panic restores twice.
static TITLE_SAVED: AtomicBool = AtomicBool::new(false);
/// The terminal settings before raw mode, for every restore.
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

/// Raw mode, and the alternate screen, which the previous screen comes back
/// from on exit. The screen holds two regions: the transcript, the log and the
/// turn's unfinished rows, from the top down, and the input with the status
/// line under its last row. Every frame draws both from scratch, so nothing
/// depends on where a reflow or a scroll left the cursor.
/// `lost` is a failure to take the terminal back, which ends the UI at the next
/// draw.
pub(super) struct Terminal {
    /// The reader asked for rows older than the ones kept, and asked the
    /// frame to read them back.
    wants: bool,
    /// A failure to take the terminal back, which ends the UI at the next draw.
    lost: Option<Error>,
    /// The size at the last draw.
    size: (u16, u16),
    /// What the last frame showed of the transcript: the row it started at,
    /// counted back from the newest, and how many rows it had. A click in the
    /// transcript is resolved through them.
    shown: (usize, usize),
    /// The row the frame pinned to the top of the transcript, when it had
    /// one: it takes the first of the rows `shown` counts.
    pinned: Option<usize>,
    /// How many of the rows `shown` counts are the banner's, and how many are
    /// the transcript's: a click resolves through both.
    head_rows: usize,
    body_rows: usize,
    /// The window title at the last draw; written only when it changes.
    title: String,
    /// The cells of the last frame, one character a cell and `None` for the
    /// half of a wide one that shows nothing, while a drag covers them: the
    /// text a release copies.
    drawn: Vec<Vec<Option<char>>>,
    pub(super) colors: Drawn,
    pub(super) keys: Keys,
}
impl Terminal {
    pub(super) fn enter(colors: Drawn) -> Result<Self> {
        let size = size().unwrap_or((0, 0));
        raw()?;
        write!(io::stdout(), "{}", ToAlternateScreen)?;
        // Hidden until the first frame places it, and hidden on every return to
        // this screen, which leaves the cursor wherever the program stopped.
        show(HIDE)?;
        Ok(Self {
            wants: false,
            lost: None,
            size,
            shown: (0, 0),
            pinned: None,
            head_rows: 0,
            body_rows: 0,
            title: String::new(),
            drawn: Vec::new(),
            colors,
            keys: Keys::default(),
        })
    }
    /// The reader is at the oldest row and asked to go on.
    pub(super) fn wants(&self) -> bool {
        self.wants
    }
    /// Whether the size changed since the last draw.
    pub(super) fn resized(&self) -> Result<bool> {
        Ok(size()? != self.size)
    }
    pub(super) fn draw(&mut self, state: &mut State) -> Result<()> {
        if let Some(error) = &self.lost {
            return Err(error.clone());
        }
        // The session's name in the window title is how a pane is found when
        // the status line is not visible; an unnamed session shows the program
        // alone. Written only when it changes, so no redraw the terminal does
        // not need.
        let title = match state.meta.name.as_deref() {
            Some(name) => format!("{} \u{b7} {name}", crate::NAME),
            None => crate::NAME.into(),
        };
        if title != self.title {
            show(&format!("{TITLE}{}\x07", safe(&title)))?;
            self.title = title;
        }
        let (width, height) = size()?;
        self.size = (width, height);
        state.local.width = usize::from(width.clamp(1, 1000));
        state.local.height = usize::from(height.clamp(2, 500));
        // A repaint says the transcript was read again: the view already
        // dropped what it kept, so the rows it holds are the rows to draw.
        // Every cell of the screen is written again each frame, so no erase
        // is needed.
        let _ = state.local.take_repaint();
        state.banner();
        // The bell first, as the question it is for appears.
        let bell = state.take_notification();
        // The frame is assembled from the core's window and the portable
        // scene; the terminal knows only cells, selection, and ANSI.
        let frame = state.frame(width.into(), height.into());
        self.shown = frame.shown;
        self.pinned = frame.sticky;
        self.head_rows = frame.head_rows;
        self.body_rows = frame.body_rows;
        self.wants = frame.wants;
        let scene = frame.scene();
        if !bell.is_empty() {
            show(&bell)?;
        }
        let selection = state.local.selection;
        let Self { drawn, colors, .. } = self;
        let mut canvas = Canvas::new(
            usize::from(scene.size.width),
            usize::from(scene.size.height),
        );
        canvas.scene(&scene, colors);
        // A drag over cells no click acts on is the reader's selection:
        // they show reversed, and the frame's own characters are kept.
        if let Some(selection) = selection {
            let ((top, left), (bottom, right)) = selection.ordered();
            canvas.select(top, left, bottom, right);
        }
        *drawn = canvas.drawn();
        // One write a frame, opening with the mark that tells frames apart and
        // ending where the cursor is, or with the hide that says the frame has
        // none. A hide of its own is not written before the paint: the
        // terminal reads it alone and leaves the cursor gone for a render, and
        // a running turn repaints forty times a second, so that is a blink.
        let mut out = String::from(MARK);
        out.push_str(&canvas.ansi());
        match canvas.cursor() {
            Some((column, row)) => {
                out.push_str(&format!("\x1b[{};{}H{SHOW}", row + 1, column + 1));
            }
            None => out.push_str(HIDE),
        }
        show(&out)?;
        Ok(())
    }
    /// The text a selection covers: the cells of the last frame, from one
    /// end of it to the other. `None` when they hold nothing to copy.
    pub(super) fn selected(&self, selection: &Selection) -> Option<String> {
        selected_text(&self.drawn, selection)
    }
    /// Put `text` on the clipboard, as OSC 52 carries it: the sequence every
    /// terminal with a copy path reads, and one that needs no program of its
    /// own. A view inside tmux hands it the text too, since OSC 52 stops at
    /// the pane tmux holds.
    pub(super) fn copy(&self, text: &str, tmux: bool) -> Result<()> {
        show(&format!(
            "\x1b]52;c;{}\x1b\\",
            crate::base64::standard(text.as_bytes())
        ))?;
        io::stdout().flush()?;
        if tmux {
            // A tmux that refuses is no clipboard of tmux's, and it already
            // has the sequence above: nothing here is worth failing a copy.
            let _ = tmux_copy(text);
        }
        Ok(())
    }
    /// The text of the drawn row `row` of the screen, counted from the top,
    /// when a click landed in the transcript.
    pub(super) fn transcript_row(&self, rows: &[Line], row: usize) -> Option<String> {
        // The index is one of the rows the view keeps: the banner's rows and
        // the live tail have none, and answer nothing.
        let index = Frame::index_at(self.shown, self.pinned, self.head_rows, self.body_rows, row)?;
        let line = rows.get(index)?;
        Some((line.0.iter()).map(|(_, text)| text.as_str()).collect())
    }
    /// Give the screen back, before anything is printed on it.
    pub(super) fn close(&mut self) {
        restore();
    }
    /// Hand the terminal to `program FILE` and take it back. While it runs,
    /// `idle` is called until it returns false; each call waits a little.
    /// Fails with the program's error, `failed`, or the terminal's, which is
    /// also kept.
    pub(super) fn lend(
        &mut self,
        state: &mut State,
        program: &str,
        path: &Path,
        failed: &'static str,
        mut idle: impl FnMut(&mut State) -> bool,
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
                    while child.try_wait()?.is_none() && idle(state) {}
                    child.wait()
                });
                self.reenter()?;
                // A sequence cut by the hand-over is not a key, and the title is
                // the program's again. What it left on the screen is not this
                // view's: the next draw, after the view has read the log again,
                // writes the transcript from the top.
                self.keys.clear();
                self.keys.resume();
                self.title.clear();
                state.local.repaint();
                status
            })();
        match lent {
            Err(error) => {
                self.lost = Some(error.clone());
                Err(error)
            }
            Ok(Ok(status)) if status.success() => Ok(()),
            Ok(Ok(status)) => Err(executor::exit_error(failed, Some(status))),
            Ok(Err(error)) => Err(error.into()),
        }
    }
    /// Take the screen again, every row of it drawn again.
    fn reenter(&mut self) -> Result<()> {
        raw()?;
        write!(io::stdout(), "{}", ToAlternateScreen)?;
        show(HIDE)?;
        // A new frame begins here: a test or reader waiting for the previous
        // frame's cursor must not take it for this screen's.
        show(MARK)?;
        self.size = size()?;
        Ok(())
    }
}
fn show(frame: &str) -> Result<()> {
    let mut out = io::stdout();
    out.write_all(frame.as_bytes())?;
    out.flush()?;
    Ok(())
}
/// Hand `text` to the tmux the view runs in, which keeps it as its newest
/// buffer and, on a tmux that can, writes it to the terminal outside tmux:
/// the clipboard a selection is expected on. `-w` is newer than the pane, so
/// a tmux without it keeps the buffer alone.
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

/// Columns and rows.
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
/// Raw input and output: bytes as typed, no echo, no line editing, and no
/// signals from keys.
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
/// Safe to call at any time, also from the panic hook; leaving the alternate
/// screen twice prints nothing the second time.
pub(super) fn restore() {
    let saved = TITLE_SAVED.swap(false, Ordering::Relaxed);
    let pop = if saved { POP_TITLE } else { "" };
    let _ = show(&format!("{RESET}{LEAVE}{pop}{SHOW}"));
    let _ = write!(io::stdout(), "{}", ToMainScreen);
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
/// A file holding `text` in a private directory of the temporary
/// directory, both removed on drop. The directory keeps the file private
/// even when an editor saves by writing a new file with looser modes.
pub(super) struct Temp(pub(super) PathBuf);
impl Temp {
    pub(super) fn new(text: &str) -> Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let dir = std::env::temp_dir().join(format!("lh-{}", crate::file::random()?));
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let temp = Self(dir.join("conversation.md"));
        crate::file::create_file(&temp.0, text.as_bytes())?;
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
/// The first set variable, else `default`.
pub(super) fn program(names: &[&str], default: &str) -> String {
    names
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| default.into())
}

/// What a selection copies: the frame's cells from one end of it to the
/// other, one line a row, the padding past the text of a row dropped.
fn selected_text(cells: &[Vec<Option<char>>], selection: &Selection) -> Option<String> {
    let ((top, left), (bottom, right)) = selection.ordered();
    let mut lines: Vec<String> = Vec::new();
    for row in top..=bottom.min(cells.len().saturating_sub(1)) {
        let line = cells.get(row)?;
        let from = if row == top { left.min(line.len()) } else { 0 };
        let to = if row == bottom {
            (right + 1).min(line.len())
        } else {
            line.len()
        };
        let text: String = (line.get(from..to.max(from)).unwrap_or_default().iter())
            .flatten()
            .collect();
        lines.push(text.trim_end().to_string());
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    let text = lines.join("\n");
    (!text.trim().is_empty()).then_some(text)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A terminal never drawn on, for tests of what commands do. Its viewport
    /// is fixed, so no size is asked of the test runner's stdout, and it is
    /// never dropped, so it never restores the test runner's terminal.
    pub(in crate::ui) fn undrawn() -> std::mem::ManuallyDrop<Terminal> {
        std::mem::ManuallyDrop::new(Terminal {
            wants: false,
            lost: None,
            size: (80, 24),
            shown: (0, 0),
            pinned: None,
            head_rows: 0,
            body_rows: 0,
            title: String::new(),
            drawn: Vec::new(),
            colors: Drawn::default(),
            keys: Keys::default(),
        })
    }

    #[test]
    fn a_selection_copies_the_cells_it_covers_and_no_padding() {
        let cells = |lines: &[&str]| -> Vec<Vec<Option<char>>> {
            (lines.iter())
                .map(|line| line.chars().map(Some).collect())
                .collect()
        };
        let rows = cells(&["hello world", "second row"]);
        let down = Selection {
            start: (0, 6),
            end: (1, 5),
        };
        assert_eq!(
            selected_text(&rows, &down).as_deref(),
            Some("world\nsecond")
        );
        // A drag upward, or to the left, covers the same cells.
        let back = Selection {
            start: (1, 5),
            end: (0, 6),
        };
        assert_eq!(selected_text(&rows, &back), selected_text(&rows, &down));
        // A row is copied to its text, never to the frame's width.
        let whole = Selection {
            start: (0, 0),
            end: (0, 40),
        };
        assert_eq!(selected_text(&rows, &whole).as_deref(), Some("hello world"));
        // The half of a wide character that shows nothing is not a character,
        // and blank cells are nothing to copy.
        let wide = vec![vec![Some('字'), None, Some('x')]];
        let half = Selection {
            start: (0, 0),
            end: (0, 1),
        };
        assert_eq!(selected_text(&wide, &half).as_deref(), Some("字"));
        let blank = cells(&["  "]);
        assert_eq!(selected_text(&blank, &half), None);
    }

    #[test]
    fn the_newest_user_messages_first_row_is_the_one_the_top_pins() {
        use lh_core::line::Style;
        use lh_core::{Core, Local, RowKind, Spacing};
        let row = |text: &str| Line::raw(Style::Plain, text.into());
        let ask = |text: &str| Line::raw(Style::User, text.into());
        let mut core = Core::default();
        let mut local = Local {
            width: 40,
            height: 24,
            ..Local::default()
        };
        core.row(row("first"));
        core.row(Line(Vec::new()));
        core.block_row(Spacing::User, RowKind::User, ask("one"));
        core.block_row(Spacing::User, RowKind::User, ask("one more line"));
        core.block_row(Spacing::Text, RowKind::Paragraph, row("reply"));
        local.wrap(&core);
        // The message's first row, not its last: a two-line message is one
        // message, and its second line is not where it begins.
        assert_eq!(core.user_row, Some(2));
        assert_eq!(local.user_screen, Some(2));
        // Nothing to pin while the row is in sight.
        assert_eq!(lh_core::state::sticky_at(Some(2), 5, 5, 0), None);
        assert_eq!(lh_core::state::sticky_at(Some(2), 5, 3, 0), None);
        // Once it is above the viewport, the frame pins it.
        assert_eq!(lh_core::state::sticky_at(Some(2), 5, 2, 0), Some(2));
        // A view of one row has no room to pin anything over it.
        assert_eq!(lh_core::state::sticky_at(Some(2), 5, 1, 0), None);
        // A later message takes its place, and a new one after it again.
        core.row(Line(Vec::new()));
        core.block_row(Spacing::User, RowKind::User, ask("two"));
        core.block_row(Spacing::Text, RowKind::Paragraph, row("reply"));
        local.wrap(&core);
        assert_eq!(core.user_row, Some(7), "the new message, after its blank");
        assert_eq!(local.user_screen, Some(7));
        // A width change wraps the rows again and finds it there.
        local.width = 20;
        local.wrap(&core);
        assert_eq!(local.user_screen, Some(7));
        assert_eq!(local.rows.len(), 10);
        // A row the budget pushes out takes its message with it.
        let mut core = Core::default();
        core.window = 2;
        let mut local = Local {
            width: 40,
            height: 24,
            ..Local::default()
        };
        core.block_row(Spacing::User, RowKind::User, ask("gone"));
        local.wrap(&core);
        assert_eq!(local.user_screen, Some(0));
        core.block_row(Spacing::Text, RowKind::Paragraph, row("next"));
        local.wrap(&core);
        assert_eq!(core.user_row, None, "the message left with its row");
        assert_eq!(local.user_screen, None);
    }

    #[test]
    fn a_changed_banner_replaces_the_rows_the_view_opens_with() {
        use lh_core::line::Style;
        use lh_core::{Core, Local, RowKind, Spacing};
        let row = |text: &str| Line::new(Style::Plain, text);
        let texts = |rows: &[Line]| -> Vec<String> { rows.iter().map(Line::text).collect() };
        let mut core = Core::default();
        core.block_row(Spacing::Text, RowKind::Paragraph, row("q0"));
        core.block_row(Spacing::Text, RowKind::Paragraph, row("q1"));
        let mut local = Local {
            width: 40,
            height: 24,
            ..Local::default()
        };
        // The one-row banner gives way to the three-row form, and the
        // transcript under it keeps its place.
        local.head = vec![row("small"), Line(Vec::new())];
        local.wrap(&core);
        assert_eq!(local.head_rows.len(), 2);
        assert_eq!(
            local.rows.len(),
            2,
            "the body is the core's, not the banner's"
        );
        local.head = vec![row("a"), row("b"), row("c"), Line(Vec::new())];
        local.wrap(&core);
        assert_eq!(texts(&local.head_rows), ["a", "b", "c", ""]);
        assert_eq!(texts(&local.rows), ["q0", "q1"]);
    }

    #[test]
    fn two_chunks_meet_with_one_blank_row() {
        use lh_core::line::{Row, Style};
        use lh_core::{Core, RowKind, Spacing};
        let row = |text: &str| Line::raw(Style::Plain, text.into());
        let body = |text: &str| Row::new(0, RowKind::Paragraph, row(text));
        let texts = |core: &Core| -> Vec<String> { (core.body.iter()).map(Row::text).collect() };
        let mut core = Core::default();
        core.block_row(Spacing::Text, RowKind::Paragraph, Line(Vec::new()));
        core.block_row(Spacing::Text, RowKind::Paragraph, row("a0"));
        core.prepend(vec![body("q0")], 20);
        assert_eq!(texts(&core), ["q0", "", "a0"]);
        // A chunk that ends blank gives its own blank row up, so the join
        // keeps one, never two.
        let mut core = Core::default();
        core.block_row(Spacing::Text, RowKind::Paragraph, Line(Vec::new()));
        core.block_row(Spacing::Text, RowKind::Paragraph, row("a0"));
        core.prepend(vec![body("q0"), body("")], 20);
        assert_eq!(texts(&core), ["q0", "", "a0"]);
        // A chunk whose fold ended blank and a row that opens one: one blank.
        let mut core = Core::default();
        for text in ["", "", "a0"] {
            core.block_row(Spacing::Text, RowKind::Paragraph, row(text));
        }
        core.prepend(vec![body("q0"), body("")], 20);
        assert_eq!(texts(&core), ["q0", "", "", "a0"]);
    }

    #[test]
    fn finished_tool_logs_leave_wrapping_to_the_view() {
        use crate::{
            clock::Clock,
            conversation::{Call as ToolCall, Message, Role, Status, ToolResult},
            session::Record,
            turn::Event,
        };
        let description = "Check phase-event transport compatibility, tool-output detection, cancellation handling, and existing model test support.";
        for width in [1, 20, 70, 120] {
            let mut state = State::new(Default::default(), Default::default(), Clock::test(None));
            state.local.width = width;
            state.meta.described = true;
            let mut reply = Message::text(Role::Assistant, String::new());
            reply.tool_calls.push(ToolCall::shell(
                "one".into(),
                serde_json::json!({"command":"true", "description": description}).to_string(),
            ));
            state.update(Event::Record(Record::Message { message: reply }));
            let result = ToolResult {
                exit_code: Some(0),
                elapsed_ms: Some(100),
                ..ToolResult::new(Status::Exited)
            };
            state.update(Event::Record(Record::Message {
                message: Message::tool("one".into(), result, String::new()),
            }));
            // The row is one line whatever the width: the view breaks it, not
            // the log.
            let finished = state.take();
            assert_eq!(finished.len(), 1, "{width}");
            let line = finished[0].text();
            assert!(line.contains(&format!("$ {description}")), "{line:?}");
            assert!(line.contains("0.1s"), "{line:?}");
            assert!(finished[0].wrap(width).len() > 1 || width == 120, "{width}");
        }
    }
}
