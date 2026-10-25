//! The terminal: the alternate screen, a frame per redraw, and lending it to
//! another program.
use super::{
    input::Keys,
    line::{Line, Style, safe},
    state::State,
};
use crate::{
    cancel,
    config::{Color, Colors},
    error::{Error, Result},
    executor,
};
use crossterm::{
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    Terminal as Screen,
    backend::CrosstermBackend,
    layout::Rect,
    style::{Color as Paint, Modifier, Style as Pen},
    text::{Line as Text, Span},
    widgets::Paragraph,
};
use std::{
    collections::VecDeque,
    fmt::Write as _,
    io::{self, IsTerminal, Stdout, Write},
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

const HIDE: &str = "\x1b[?25l";
const SHOW: &str = "\x1b[?25h";
/// A frame boundary no terminal can see: it makes G0 US-ASCII, which the
/// frame's own bytes already are. The cursor hide it replaces made every
/// redraw a blink, and a running turn redraws forty times a second.
const MARK: &str = "\x1b(B";
const TITLE: &str = "\x1b]2;";
const CLEAR_LINE: &str = "\x1b[K";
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
/// Rows the viewport keeps. The log is read back whole only on a repaint, so
/// the oldest rows past this bound are dropped rather than replayed.
const LOG_LIMIT: usize = 4000;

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
    /// ratatui's own, over the alternate screen.
    screen: Screen<CrosstermBackend<Stdout>>,
    /// The rows the log has given so far, oldest first, as they were built.
    log: VecDeque<Line>,
    /// `log` broken into screen rows at the width of the last frame.
    rows: Vec<Text<'static>>,
    /// `rows` is for another width, or the log changed since it was built.
    broken: bool,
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
        let size = size().unwrap_or((0, 0));
        raw()?;
        execute!(io::stdout(), EnterAlternateScreen)?;
        // Hidden until the first frame places it, and hidden on every return to
        // this screen, which leaves the cursor wherever the program stopped.
        show(HIDE)?;
        Ok(Self {
            screen: Screen::new(CrosstermBackend::new(io::stdout()))?,
            log: VecDeque::new(),
            rows: Vec::new(),
            broken: true,
            lost: None,
            size,
            title: String::new(),
            colors,
            keys: Keys::default(),
        })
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
        let resized = (width, height) != self.size;
        self.size = (width, height);
        // A pathological reported size cannot amplify the frame.
        state.width = usize::from(width.clamp(1, 1000));
        let height = usize::from(height.clamp(2, 500));
        state.height = height;
        // The bell first, as the question it is for appears.
        let bell = state.take_notification();
        let finished = state.take();
        // A repaint replaces the log: the transcript was read again, so a row
        // the conversation dropped leaves the screen with it. Every cell of
        // the screen is written again each frame, so no erase is needed, and
        // ratatui's own `clear` is not usable: it asks the terminal for the
        // cursor position, which a pipe or a test's pty never answers.
        if state.take_repaint() {
            self.log.clear();
            self.broken = true;
        }
        self.broken |= resized || !finished.is_empty();
        // The newest rows are the ones a session keeps; the oldest leave.
        for line in finished {
            self.log.push_back(line);
        }
        while self.log.len() > LOG_LIMIT {
            self.log.pop_front();
        }
        // The reply still streaming and the calls still running belong to the
        // transcript, in the place their finished rows will take; only the
        // input and the status line are pinned under it.
        let tail = state.tail();
        let above = !self.log.is_empty() || !tail.is_empty();
        let (below, row, column) = state.input(height, above);
        if self.broken {
            self.rows = self.broken_rows();
            self.broken = false;
        }
        let tail: Vec<Text<'static>> = (tail.iter()).map(|line| text(line, &self.colors)).collect();
        let below: Vec<Text<'static>> =
            (below.iter()).map(|line| text(line, &self.colors)).collect();
        if !bell.is_empty() {
            show(&bell)?;
        }
        // Every frame starts as the last one did, so a reader can tell them
        // apart and no frame is taken for part of another.
        show(MARK)?;
        let Self { screen, rows, .. } = self;
        screen.draw(|frame| {
            let area = frame.area();
            let pinned = u16::try_from(below.len())
                .unwrap_or(u16::MAX)
                .min(area.height);
            let viewport = Rect {
                height: area.height - pinned,
                ..area
            };
            // The transcript starts at the top and grows down: the newest row
            // is its last one, and the input follows the rows until they fill
            // the screen, when it takes the rows under the viewport.
            let total = rows.len() + tail.len();
            let from = total.saturating_sub(usize::from(viewport.height));
            let shown: Vec<Text<'static>> =
                (rows.iter()).skip(from).cloned().chain(tail).collect();
            frame.render_widget(Paragraph::new(shown), viewport);
            let under = Rect {
                y: u16::try_from(total.min(usize::from(viewport.height))).unwrap_or(u16::MAX),
                height: pinned,
                ..area
            };
            frame.render_widget(Paragraph::new(below), under);
            // The caret is on the input's row, which is in the pinned rows.
            if row < usize::from(pinned) {
                let longest = area.height.saturating_sub(1);
                let x = u16::try_from(column).unwrap_or(u16::MAX).min(area.width);
                let y = (under.y + u16::try_from(row).unwrap_or(0)).min(longest);
                frame.set_cursor_position((x, y));
            }
        })?;
        Ok(())
    }
    /// `log` at the width of the last frame, one screen row per row: a row
    /// that does not fit is broken by the view, not by the terminal, so the
    /// viewport can count its own height.
    fn broken_rows(&self) -> Vec<Text<'static>> {
        let width = usize::from(self.size.0).max(1);
        (self.log.iter())
            .flat_map(|line| line.wrap(width))
            .map(|line| text(&line, &self.colors))
            .collect()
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
                self.title.clear();
                state.repaint();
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
        execute!(io::stdout(), EnterAlternateScreen)?;
        show(HIDE)?;
        self.screen = Screen::new(CrosstermBackend::new(io::stdout()))?;
        self.size = size()?;
        self.broken = true;
        Ok(())
    }
}
fn show(frame: &str) -> Result<()> {
    let mut out = io::stdout();
    out.write_all(frame.as_bytes())?;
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
/// Safe to call at any time, also from the panic hook; leaving the alternate
/// screen twice prints nothing the second time.
pub(super) fn restore() {
    let saved = TITLE_SAVED.swap(false, Ordering::Relaxed);
    let pop = if saved { POP_TITLE } else { "" };
    let _ = show(&format!("{RESET}{LEAVE}{pop}{SHOW}"));
    let _ = execute!(io::stdout(), LeaveAlternateScreen);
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
/// One `Line` as ratatui's, each span in its style's color. The user's text
/// has a secondary background only through its last character; the UI
/// background fills the row. A `Style::Name` span carries its own background
/// instead, the accent, with the text in the row's background color: the badge
/// is set on top of it, so it keeps the row's shade of the accent. With a
/// `default` background, reverse video puts the terminal's own background into
/// the text and the accent behind it. A `default` accent leaves the name plain.
/// A link's URL is its own text, so its target is what the row already shows:
/// ratatui has no OSC 8, and a row that carries its target as text copies as a
/// link where the terminal takes one.
fn text(line: &Line, colors: &Colors) -> Text<'static> {
    let row = match line.0.iter().any(|(style, _)| *style == Style::User) {
        true if colors.secondary != Color::Default => colors.secondary,
        _ => colors.background,
    };
    let spans: Vec<Span<'static>> = (line.0.iter())
        .map(|(style, text)| {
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
            let mut pen = Pen::default().fg(paint(foreground)).bg(paint(row));
            match style {
                Style::Name if colors.accent != Color::Default && row != Color::Default => {
                    pen = Pen::default().fg(paint(row)).bg(paint(colors.accent));
                }
                Style::Name if colors.accent != Color::Default => {
                    pen = Pen::default()
                        .fg(paint(colors.accent))
                        .add_modifier(Modifier::REVERSED);
                }
                Style::Bold => pen = pen.add_modifier(Modifier::BOLD),
                Style::Italic => pen = pen.add_modifier(Modifier::ITALIC),
                Style::BoldItalic => {
                    pen = pen.add_modifier(Modifier::BOLD | Modifier::ITALIC);
                }
                _ => {}
            }
            Span::styled(text.clone(), pen)
        })
        .collect();
    Text::from(spans)
}
/// A config color as the terminal's.
fn paint(color: Color) -> Paint {
    match color {
        Color::Default => Paint::Reset,
        Color::Index(n) => Paint::Indexed(n),
        Color::Rgb(r, g, b) => Paint::Rgb(r, g, b),
    }
}
/// Each span in its style's color, for what is printed before the UI takes the
/// screen: the startup line, which the terminal's own scrollback keeps.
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
/// in secondary, over the configured background, as the finished rows are.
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
    use ratatui::{TerminalOptions, Viewport};

    /// A terminal never drawn on, for tests of what commands do. Its viewport
    /// is fixed, so no size is asked of the test runner's stdout, and it is
    /// never dropped, so it never restores the test runner's terminal.
    pub(in crate::ui) fn quiet() -> std::mem::ManuallyDrop<Terminal> {
        let screen = Screen::with_options(
            CrosstermBackend::new(io::stdout()),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 80, 24)),
            },
        )
        .unwrap();
        std::mem::ManuallyDrop::new(Terminal {
            screen,
            log: VecDeque::new(),
            rows: Vec::new(),
            broken: false,
            lost: None,
            size: (80, 24),
            title: String::new(),
            colors: Colors::default(),
            keys: Keys::default(),
        })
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
        // The view draws the same badge with the same reverse video.
        let drawn = text(&line, &Colors::default());
        assert_eq!(drawn.spans[0].style.fg, Some(Paint::Indexed(3)));
        assert_eq!(drawn.spans[0].style.add_modifier, Modifier::REVERSED);
        assert_eq!(drawn.spans[1].style.fg, Some(Paint::Indexed(8)));
        assert_eq!(drawn.spans[1].style.add_modifier, Modifier::empty());
        // Over a row with its own background, the accent is the background
        // and the row's is the text, as the startup line sets it.
        let colors = Colors {
            background: Color::Rgb(10, 20, 30),
            ..Colors::default()
        };
        let drawn = text(&line, &colors);
        assert_eq!(drawn.spans[0].style.fg, Some(Paint::Rgb(10, 20, 30)));
        assert_eq!(drawn.spans[0].style.bg, Some(Paint::Indexed(3)));
    }

    #[test]
    fn emphasis_combines_and_a_link_sets_its_url_as_its_text() {
        let line = Line::raw(Style::BoldItalic, "both".into())
            .and(Style::Plain, " see ".into())
            .and(Style::Link, "https://x".into());
        let mut frame = String::new();
        print(&mut frame, &line, &Colors::default());
        assert_eq!(
            frame,
            "\x1b[39m\x1b[1;3mboth\x1b[23;22m\x1b[39m see \x1b[38;5;3m\x1b]8;;https://x\x1b\\https://x\x1b]8;;\x1b\\\x1b[0m"
        );
        // The view keeps the URL as the row's text, in the accent: the target
        // is what the row shows, though the terminal takes no OSC 8 from it.
        let drawn = text(&line, &Colors::default());
        assert_eq!(drawn.spans[2].style.fg, Some(Paint::Indexed(3)));
        let whole: String = drawn
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(whole, "both see https://x");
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
        // The view reads the same row: the user's span on secondary, the
        // accent before it on the background.
        let drawn = text(&line, &Colors::default());
        assert_eq!(drawn.spans[0].style.fg, Some(Paint::Indexed(3)));
        assert_eq!(drawn.spans[0].style.bg, Some(Paint::Indexed(8)));
        assert_eq!(drawn.spans[1].style.bg, Some(Paint::Indexed(8)));
        let drawn = text(&line, &colors);
        assert_eq!(drawn.spans[1].style.bg, Some(Paint::Reset));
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
