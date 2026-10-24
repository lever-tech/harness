//! The terminal: raw mode, frames, and lending it to another program.
use super::{
    input::Keys,
    line::{Line, Style, safe},
    state::State,
    width::columns,
};
use crate::{
    cancel,
    config::{Color, Colors},
    error::{Error, Result},
    executor,
};
use std::{
    fmt::Write as _,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

const HIDE: &str = "\x1b[?25l";
const SHOW: &str = "\x1b[?25h";
const TITLE: &str = "\x1b]2;";
const HOME: &str = "\x1b[H";
const CLEAR_LINE: &str = "\x1b[K";
const DOWN: &str = "\x1b[1B";
const RESET: &str = "\x1b[0m";
/// Bracketed paste, and unambiguous keys (the kitty protocol) so Shift-Enter
/// is not Enter.
const ENTER: &str = "\x1b[?2004h\x1b[>1u";
const LEAVE: &str = "\x1b[?2004l\x1b[<1u";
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

/// Raw mode and bracketed paste, restored on drop. The screen holds two kinds
/// of rows: the transcript, printed once and never written again, and the live
/// area below it, which is redrawn every frame. What scrolls off the top of
/// the screen lands in the terminal's own scrollback and stays there, once.
/// Only the area is ever moved over, and only relative to the caret that sits
/// in it, so no frame depends on where a reflow or a scrollleft anything.
/// `lost` is a failure to take the terminal back, which ends the UI at the next
/// draw.
pub(super) struct Terminal {
    /// The screen rows the area took when it was last drawn.
    taken: usize,
    /// The caret's row inside the area, and the column after it.
    caret: (usize, usize),
    /// Whether an area of this view is on the screen. A program that had the
    /// terminal replaces it, and the view replays the log before drawing again.
    shown: bool,
    /// Whether a frame has been drawn. The first one is not a replay: its
    /// startup line is already on stdout, and the screen is not this view's yet.
    started: bool,
    /// A failure to take the terminal back, which ends the UI at the next draw.
    lost: Option<Error>,
    /// The size at the last draw.
    size: (u16, u16),
    /// The window title at the last draw; written only when it changes.
    title: String,
    pub(super) colors: Colors,
    pub(super) keys: Keys,
}
impl Terminal {
    pub(super) fn enter(colors: Colors) -> Result<Self> {
        // The size it already has: the first draw starts from the cursor the
        // startup line left, and a resize it has not seen is not one to handle.
        let size = size().unwrap_or((0, 0));
        raw()?;
        Ok(Self {
            taken: 0,
            caret: (0, 0),
            shown: false,
            started: false,
            lost: None,
            size,
            title: String::new(),
            colors,
            keys: Keys::default(),
        })
    }
    /// Take the area down and leave the cursor where the transcript continues.
    /// Every row and the caret's own row are the ones this view printed last
    /// time, so the moves stay inside them and never reach a row it did not
    /// write: a row above the area belongs to the transcript, and a frame that
    /// moved over one would take it with it. Each row is cleared from column 1
    /// with `CSI K`, since a clear sequence would let tmux keep the erased rows
    /// in its scrollback, and the input would show up there again and again.
    /// Take the area down and leave the cursor where the transcript continues.
    /// Its rows are the ones this view printed last time, reached from the
    /// caret that sits in them, so a frame only ever moves over rows it wrote
    /// itself: a row above the area belongs to the transcript, and a frame that
    /// moved over one would take it with it. Each row is cleared from column 1
    /// with `CSI K`, since a clear sequence would let tmux keep the erased rows
    /// in its scrollback, and the input would show up there again and again.
    fn uptake(&mut self, frame: &mut String) {
        if !self.shown || self.taken == 0 {
            return;
        }
        let up = self.caret.0.min(self.taken - 1);
        if up > 0 {
            let _ = write!(frame, "\x1b[{up}A");
        }
        frame.push('\r');
        for index in 0..self.taken {
            if index > 0 {
                frame.push('\n');
            }
            frame.push_str(CLEAR_LINE);
        }
        if self.taken > 1 {
            let _ = write!(frame, "\x1b[{}A", self.taken - 1);
        }
        frame.push('\r');
        self.shown = false;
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
        // A pathological reported size cannot amplify the frame.
        state.width = usize::from(width.clamp(1, 1000));
        let height = usize::from(height.clamp(2, 500));
        state.height = height;
        // The bell first, as the question it is for appears.
        let mut frame = state.take_notification();
        // The finished rows come out before the area's shape is asked for,
        // since `take` decides whether that keeps a blank row.
        let finished = state.take();
        let (live, row, column) = state.live(height - 1);
        // A replay replaces what the screen holds: the log's rows are read
        // again and written from the top, so a row the conversation dropped
        // leaves it. Native scrollback above stays.
        let replay = state.take_repaint() && self.started;
        frame.push_str(HIDE);
        if replay {
            frame.push_str(&erase_screen(height));
            self.shown = false;
        } else {
            self.uptake(&mut frame);
        }
        let finished = match replay {
            true => fit(
                finished,
                usize::from(width),
                height.saturating_sub(live.len()),
            ),
            false => finished,
        };
        // The transcript continues where the area was. A row printed past the
        // screen's last one scrolls the oldest rows above it into the
        // terminal's scrollback, which is where they belong and stay.
        for line in finished {
            print(&mut frame, &line, &self.colors);
            frame.push_str("\r\n");
        }
        // The area follows the transcript, one row each, the rest of every row
        // cleared.
        for (index, line) in live.iter().enumerate() {
            if index > 0 {
                frame.push_str("\r\n");
            }
            print(&mut frame, line, &self.colors);
            frame.push_str(CLEAR_LINE);
        }
        // The caret goes back onto the input's row, counted up from the area's
        // last row, where the last print left the cursor.
        let last = live.len().saturating_sub(1);
        if last > row {
            let _ = write!(frame, "\x1b[{}A", last - row);
        }
        frame.push('\r');
        if column > 0 {
            let _ = write!(frame, "\x1b[{column}C");
        }
        frame.push_str(SHOW);
        self.taken = live.len();
        self.caret = (row, column);
        self.shown = true;
        self.started = true;
        show(&frame)
    }
    /// Take the area down and print what is left to print, leaving the cursor
    /// where the transcript ends so the shell's own prompt follows it.
    pub(super) fn close(&mut self, state: &mut State) -> Result<()> {
        let mut frame = String::from(HIDE);
        self.uptake(&mut frame);
        for line in state.take() {
            print(&mut frame, &line, &self.colors);
            frame.push_str("\r\n");
        }
        frame.push_str(SHOW);
        self.shown = false;
        self.taken = 0;
        show(&frame)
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
        let lent = self.close(state).and_then(|()| {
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
            raw()?;
            // A sequence cut by the hand-over is not a key, and the title is
            // the program's again. What it left on the screen is not this
            // view's: the next draw, after the view has read the log again,
            // writes the transcript from the top.
            self.keys.clear();
            self.title.clear();
            self.taken = 0;
            self.shown = false;
            state.repaint();
            status
        });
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
}
/// Erase the whole screen a row at a time, from the top, and leave the cursor
/// there. See `Terminal::erase` for why no clear sequence is used.
fn erase_screen(height: usize) -> String {
    let mut frame = String::from(HOME);
    for index in 0..height {
        if index > 0 {
            frame.push_str(DOWN);
        }
        frame.push('\r');
        frame.push_str(CLEAR_LINE);
    }
    frame.push_str(HOME);
    frame
}
/// The last of `lines` whose rows fit `budget` rows at `width`: a repaint
/// replaces what the screen held, so printing more would scroll the newest of
/// them into the terminal's scrollback a second time. A row left to the
/// terminal to wrap counts the rows it is expected to take.
fn fit(lines: Vec<Line>, width: usize, budget: usize) -> Vec<Line> {
    let width = width.max(1);
    let mut used = 0;
    let mut start = lines.len();
    while start > 0 {
        let rows = columns(&lines[start - 1].text()).max(1).div_ceil(width);
        if used + rows > budget {
            break;
        }
        used += rows;
        start -= 1;
    }
    lines.into_iter().skip(start).collect()
}
fn show(frame: &str) -> Result<()> {
    let mut out = io::stdout();
    out.write_all(frame.as_bytes())?;
    out.flush()?;
    Ok(())
}
/// Start the transcript on a blank screen, with what was on it kept in the
/// terminal's own scrollback: go to the bottom, print one screen of newlines
/// so the terminal scrolls its content up, then home.
pub fn clear_screen() -> Result<()> {
    let (_, height) = size()?;
    let mut out = io::stdout();
    // Cleared where it stands, a row at a time: rows scrolled into the
    // terminal's scrollback to make room would show above the startup line as
    // a screen of blanks.
    out.write_all(erase_screen(usize::from(height.max(1))).as_bytes())?;
    out.flush()?;
    Ok(())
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
/// Safe to call at any time, also from the panic hook.
pub(super) fn restore() {
    let saved = TITLE_SAVED.swap(false, Ordering::Relaxed);
    let pop = if saved { POP_TITLE } else { "" };
    let _ = show(&format!("{RESET}{LEAVE}{pop}{SHOW}"));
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
/// Each span in its style's color. The user's text has a secondary
/// background only through its last character; the UI background fills the
/// row. A `Style::Name` span carries its own background instead, the accent, with
/// the text in the row's background color: the badge is set on top of it, so
/// it keeps the row's shade of the accent. With a `default` background,
/// reverse video puts the terminal's own background into the text and the
/// accent behind it. A `default` accent leaves the name plain. A link's URL
/// is set as an OSC 8 hyperlink of its own text, so its target is what the row
/// already shows.
fn print(frame: &mut String, line: &Line, colors: &Colors) {
    let row = match line.0.iter().any(|(style, _)| *style == Style::User) {
        true if colors.secondary != Color::Default => colors.secondary,
        _ => colors.background,
    };
    let background = row != Color::Default;
    if background {
        color(frame, 48, row);
    }
    for (style, text) in &line.0 {
        let foreground = match style {
            Style::Plain
            | Style::User
            | Style::Name
            | Style::Bold
            | Style::Italic
            | Style::BoldItalic => colors.foreground,
            Style::Secondary => colors.secondary,
            Style::Accent | Style::Link => colors.accent,
        };
        color(frame, 38, foreground);
        match style {
            Style::Name if colors.accent != Color::Default => {
                if background {
                    color(frame, 38, row);
                    color(frame, 48, colors.accent);
                    frame.push_str(text);
                    color(frame, 48, row);
                } else {
                    color(frame, 38, colors.accent);
                    let _ = write!(frame, "\x1b[7m{text}\x1b[27m");
                }
            }
            Style::Bold => {
                let _ = write!(frame, "\x1b[1m{text}\x1b[22m");
            }
            Style::Italic => {
                let _ = write!(frame, "\x1b[3m{text}\x1b[23m");
            }
            Style::BoldItalic => {
                let _ = write!(frame, "\x1b[1;3m{text}\x1b[23;22m");
            }
            // The URL is its own text and its own link, so a copy keeps it
            // and a terminal without OSC 8 shows the row as it is.
            Style::Link => {
                let _ = write!(frame, "\x1b]8;;{text}\x1b\\{text}\x1b]8;;\x1b\\");
            }
            _ => frame.push_str(text),
        }
    }
    if colors.background != Color::Default {
        if row != colors.background {
            color(frame, 48, colors.background);
        }
        frame.push_str(CLEAR_LINE);
    }
    frame.push_str(RESET);
}
/// `layer` is 38 for the foreground and 48 for the background.
fn color(frame: &mut String, layer: u8, color: Color) {
    let _ = match color {
        Color::Default => write!(frame, "\x1b[{}m", layer + 1),
        Color::Index(n) => write!(frame, "\x1b[{layer};5;{n}m"),
        Color::Rgb(r, g, b) => write!(frame, "\x1b[{layer};2;{r};{g};{b}m"),
    };
}
/// The line that opens a session, for stdout before the UI takes the screen:
/// the name, glyphs and version included, in the foreground, then the session
/// in secondary, over the configured background, as the finished lines are.
/// When `under` says rows show beneath it, one blank line follows, setting
/// them apart; a session with nothing to show gets the line alone.
pub(super) fn banner(colors: &Colors, id: &str, under: bool) -> String {
    let line = Line::parts([
        (Style::Plain, safe(crate::NAME)),
        (Style::Secondary, safe(id)),
    ]);
    let mut frame = String::new();
    print(&mut frame, &line, colors);
    frame.push('\n');
    if under {
        frame.push('\n');
    }
    frame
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

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A terminal never drawn on, for tests of what commands do. Never
    /// dropped, so it never restores the test runner's terminal.
    pub(in crate::ui) fn quiet() -> std::mem::ManuallyDrop<Terminal> {
        std::mem::ManuallyDrop::new(Terminal {
            taken: 0,
            caret: (0, 0),
            shown: false,
            started: false,
            lost: None,
            size: (0, 0),
            title: String::new(),
            colors: Colors::default(),
            keys: Keys::default(),
        })
    }

    #[test]
    fn finished_tool_logs_leave_wrapping_to_the_terminal() {
        use crate::{
            clock::Clock,
            conversation::{Call as ToolCall, Message, Role, Status, ToolResult},
            session::Record,
            turn::Event,
        };
        let description = "Check phase-event transport compatibility, tool-output detection, cancellation handling, and existing model test support.";
        for width in [1, 20, 70, 120] {
            let mut state = State::new(Default::default(), Clock::test(None));
            state.width = width;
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
            let mut terminal = quiet();
            let mut frame = String::new();
            terminal.uptake(&mut frame);
            for line in state.take() {
                print(&mut frame, &line, &terminal.colors);
                frame.push_str("\r\n");
            }
            assert_eq!(frame.matches("\r\n").count(), 1, "{frame:?}");
            assert!(frame.contains(&format!("$ {description}")), "{frame:?}");
            assert!(frame.contains("0.1s"), "{frame:?}");
        }
    }

    #[test]
    fn the_live_area_is_erased_a_row_at_a_time_and_never_by_a_clear_sequence() {
        let mut terminal = quiet();
        // Rows are addressed absolutely, from where the transcript ended down
        // to the screen's last row, one at a time: a clear sequence would take
        // them with it into the terminal's scrollback.
        // An area of four rows, the caret on the second.
        terminal.shown = true;
        terminal.taken = 4;
        terminal.caret = (1, 0);
        let mut frame = String::new();
        terminal.uptake(&mut frame);
        assert_eq!(frame.matches(CLEAR_LINE).count(), 4, "{frame:?}");
        assert!(frame.starts_with("\x1b[1A"), "{frame:?}");
        assert!(!frame.contains("J"), "no erase-in-display: {frame:?}");
        assert!(frame.ends_with("\x1b[3A\r"), "{frame:?}");
        assert!(!terminal.shown);
        // A screen erase holds no clear sequence either.
        let frame = erase_screen(4);
        assert_eq!(frame.matches(CLEAR_LINE).count(), 4, "{frame:?}");
        assert!(!frame.contains("J"), "{frame:?}");
    }

    fn texts(lines: &[Line]) -> Vec<String> {
        lines.iter().map(Line::text).collect()
    }

    #[test]
    fn a_repaint_keeps_the_rows_that_fit_the_screen() {
        let lines = |texts: &[&str]| texts.iter().map(|t| Line::new(Style::Plain, t)).collect();
        // Room for two rows: the newest two lines, the rest are already above
        // the screen.
        assert_eq!(
            texts(&fit(lines(&["a", "b", "c"]), 10, 2)),
            ["b", "c"],
            "a blank line still takes a row"
        );
        // A row the terminal wraps takes the rows it is expected to.
        assert_eq!(texts(&fit(lines(&["abcdefghijkl", "b"]), 10, 2)), ["b"]);
        assert_eq!(
            texts(&fit(lines(&["abcdefghijkl", "b"]), 10, 3)),
            ["abcdefghijkl", "b"]
        );
        assert_eq!(texts(&fit(lines(&["a", "b"]), 10, 0)), Vec::<String>::new());
    }

    #[test]
    fn a_name_badge_uses_accent_over_the_terminals_default_background() {
        let line = Line::raw(Style::Name, " parser ".into()).and(Style::Secondary, " rest".into());
        let mut frame = String::new();
        print(&mut frame, &line, &Colors::default());
        // Reverse video uses the terminal's own background for the text,
        // without knowing its RGB value. It ends before the next span.
        assert_eq!(
            frame,
            "\x1b[39m\x1b[38;5;3m\x1b[7m parser \x1b[27m\x1b[38;5;8m rest\x1b[0m"
        );
    }

    #[test]
    fn emphasis_combines_and_a_link_sets_its_url_as_its_hyperlink() {
        let line = Line::raw(Style::BoldItalic, "both".into())
            .and(Style::Plain, " see ".into())
            .and(Style::Link, "https://x".into());
        let mut frame = String::new();
        print(&mut frame, &line, &Colors::default());
        assert_eq!(
            frame,
            "\x1b[39m\x1b[1;3mboth\x1b[23;22m\x1b[39m see \x1b[38;5;3m\x1b]8;;https://x\x1b\\https://x\x1b]8;;\x1b\\\x1b[0m"
        );
    }

    #[test]
    fn the_users_background_stops_at_the_last_character() {
        let line = Line::raw(Style::Accent, "› ".into()).and(Style::User, "hi".into());
        let mut frame = String::new();
        print(&mut frame, &line, &Colors::default());
        assert_eq!(frame, "\x1b[48;5;8m\x1b[38;5;3m› \x1b[39mhi\x1b[0m");
        // A `default` secondary leaves the row on the background.
        let colors = Colors {
            secondary: Color::Default,
            ..Colors::default()
        };
        let mut frame = String::new();
        print(&mut frame, &line, &colors);
        assert_eq!(frame, "\x1b[38;5;3m› \x1b[39mhi\x1b[0m");
    }

    #[test]
    fn the_users_background_ends_before_clearing_the_rest_of_the_row() {
        let line = Line::raw(Style::User, "hi".into());
        let colors = Colors {
            background: Color::Rgb(10, 20, 30),
            ..Colors::default()
        };
        let mut frame = String::new();
        print(&mut frame, &line, &colors);
        assert_eq!(
            frame,
            "\x1b[48;5;8m\x1b[39mhi\x1b[48;2;10;20;30m\x1b[K\x1b[0m"
        );
        let colors = Colors {
            secondary: Color::Default,
            ..colors
        };
        let mut frame = String::new();
        print(&mut frame, &line, &colors);
        assert_eq!(frame, "\x1b[48;2;10;20;30m\x1b[39mhi\x1b[K\x1b[0m");
    }

    #[test]
    fn a_default_accent_keeps_the_name_plain() {
        let line = Line::raw(Style::Name, " parser ".into());
        for background in [Color::Default, Color::Rgb(10, 20, 30)] {
            let colors = Colors {
                background,
                accent: Color::Default,
                ..Colors::default()
            };
            let mut frame = String::new();
            print(&mut frame, &line, &colors);
            let expected = if background == Color::Default {
                "\x1b[39m parser \x1b[0m"
            } else {
                "\x1b[48;2;10;20;30m\x1b[39m parser \x1b[K\x1b[0m"
            };
            assert_eq!(frame, expected);
        }
    }

    #[test]
    fn the_banner_reads_the_name_in_the_foreground_and_the_session_in_secondary() {
        assert_eq!(
            banner(&Colors::default(), "abc", true),
            format!(
                "\x1b[39m{}\x1b[38;5;8m \u{b7} \x1b[38;5;8mabc\x1b[0m\n\n",
                crate::NAME
            ),
            "one blank line sets the rows under it apart"
        );
        // Nothing shows under it: the line alone, so the input follows it.
        assert_eq!(
            banner(&Colors::default(), "abc", false),
            format!(
                "\x1b[39m{}\x1b[38;5;8m \u{b7} \x1b[38;5;8mabc\x1b[0m\n",
                crate::NAME
            )
        );
        // The accent does not color the name, whatever it is set to.
        let red = Colors {
            accent: Color::Index(1),
            ..Colors::default()
        };
        for under in [true, false] {
            assert_eq!(
                banner(&red, "abc", under),
                banner(&Colors::default(), "abc", under)
            );
        }
    }
}
