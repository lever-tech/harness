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
const CLEAR_DOWN: &str = "\x1b[J";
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

/// Raw mode and bracketed paste, restored on drop. `above` holds the widths
/// of the live rows above the cursor and `column` its column, so the next
/// redraw can find the top of the live area. `lost` is a failure to take
/// the terminal back, which ends the UI at the next draw.
pub(super) struct Terminal {
    above: Vec<usize>,
    column: usize,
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
        let guard = Self {
            above: Vec::new(),
            column: 0,
            lost: None,
            size: (0, 0),
            title: String::new(),
            colors,
            keys: Keys::default(),
        };
        raw()?;
        Ok(guard)
    }
    /// Erase the live area and print the finished lines above it.
    fn finished(&mut self, state: &mut State, width: usize) -> String {
        let mut frame = format!("{HIDE}\r");
        let up = rows_up(&self.above, self.column, width);
        if up > 0 {
            let _ = write!(frame, "\x1b[{}A", up.min(usize::from(u16::MAX)));
        }
        frame.push_str(CLEAR_DOWN);
        self.above.clear();
        self.column = 0;
        for line in state.take() {
            print(&mut frame, &line, &self.colors);
            frame.push_str("\r\n");
        }
        frame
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
        frame += &self.finished(state, usize::from(width));
        let (live, row, column) = state.live(height - 1);
        for (index, line) in live.iter().enumerate() {
            if index > 0 {
                frame.push_str("\r\n");
            }
            print(&mut frame, line, &self.colors);
        }
        let up = live.len() - 1 - row;
        if up > 0 {
            let _ = write!(frame, "\x1b[{up}A");
        }
        frame.push('\r');
        if column > 0 {
            let _ = write!(frame, "\x1b[{column}C");
        }
        frame.push_str(SHOW);
        self.above = live[..row]
            .iter()
            .map(|line| columns(&line.text()))
            .collect();
        self.column = column;
        show(&frame)
    }
    /// Erase the live area and print what is left to print.
    pub(super) fn close(&mut self, state: &mut State) -> Result<()> {
        let (width, _) = size()?;
        let mut frame = self.finished(state, usize::from(width));
        frame.push_str(SHOW);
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
            // the program's again.
            self.keys.clear();
            self.title.clear();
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
/// How far the cursor is below the top of the live area, in screen rows at
/// `width`. A resize rewraps the rows above, as most terminals do, so a row
/// may now take several.
fn rows_up(above: &[usize], column: usize, width: usize) -> usize {
    let width = width.max(1);
    let rows: usize = above.iter().map(|w| w.max(&1).div_ceil(width)).sum();
    rows + column / width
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
/// Each span in its style's color. A set background fills the row; a
/// `Style::Name` span carries its own background instead, the accent, with
/// the text in the background color: the badge is set on top of it, so it
/// keeps the row's shade of the accent. With a `default` background the
/// badge has no background color to name in, and a `default` accent none
/// to fill with: both read in the foreground plain.
fn print(frame: &mut String, line: &Line, colors: &Colors) {
    let background = colors.background != Color::Default;
    if background {
        color(frame, 48, colors.background);
    }
    for (style, text) in &line.0 {
        let foreground = match style {
            Style::Plain | Style::Bold | Style::Name => colors.foreground,
            Style::Gray => colors.gray,
            Style::Accent => colors.accent,
        };
        color(frame, 38, foreground);
        match style {
            Style::Bold => {
                let _ = write!(frame, "\x1b[1m{text}\x1b[22m");
            }
            Style::Name if background && colors.accent != Color::Default => {
                color(frame, 38, colors.background);
                color(frame, 48, colors.accent);
                frame.push_str(text);
                color(frame, 48, colors.background);
            }
            _ => frame.push_str(text),
        }
    }
    if background {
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
/// the name, glyphs and version included, in the accent, then the session in
/// gray, over the configured background, as the finished lines are.
pub(super) fn banner(colors: &Colors, id: &str) -> String {
    let mut colors = *colors;
    // A `default` accent has no color of its own to name, and the name has no
    // badge to read plain in: it takes the accent the harness itself
    // defaults to (palette 3, yellow), the one a config without `colors`
    // already shows.
    if colors.accent == Color::Default {
        colors.accent = Colors::default().accent;
    }
    let line = Line::parts([(Style::Accent, safe(crate::NAME)), (Style::Gray, safe(id))]);
    let mut frame = String::new();
    print(&mut frame, &line, &colors);
    frame.push('\n');
    frame
}

/// A private file in the temporary directory, removed on drop.
pub(super) struct Temp(pub(super) PathBuf);
impl Temp {
    pub(super) fn new(text: &str) -> Result<Self> {
        Self::from_parts(&[text.as_bytes()])
    }
    /// A temporary file holding `parts` in order: the header text, then the
    /// raw command output.
    pub(super) fn from_parts(parts: &[&[u8]]) -> Result<Self> {
        let temp = Self(std::env::temp_dir().join(format!("lh-{}.md", crate::file::random()?)));
        let mut bytes = Vec::new();
        for part in parts {
            bytes.extend_from_slice(part);
        }
        crate::file::create_file(&temp.0, &bytes)?;
        Ok(temp)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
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
            above: Vec::new(),
            column: 0,
            lost: None,
            size: (0, 0),
            title: String::new(),
            colors: Colors::default(),
            keys: Keys::default(),
        })
    }

    #[test]
    fn rows_above_the_cursor_count_as_rewrapped_at_the_width() {
        assert_eq!(rows_up(&[], 5, 80), 0);
        assert_eq!(rows_up(&[79, 0, 10], 2, 80), 3);
        // Narrowed to 40: the 79-column row now takes two, and so does the
        // cursor's own row up to the cursor.
        assert_eq!(rows_up(&[79, 0, 10], 45, 40), 5);
        assert_eq!(rows_up(&[80], 0, 80), 1, "a full row does not wrap");
    }

    #[test]
    fn the_banner_reads_the_name_in_the_accent_and_the_session_in_gray() {
        assert_eq!(
            banner(&Colors::default(), "abc"),
            format!(
                "\x1b[38;5;3m{}\x1b[38;5;8m \u{b7} \x1b[38;5;8mabc\x1b[0m\n",
                crate::NAME
            )
        );
        // A `default` accent has no color of its own: the name takes the
        // harness's own accent, and a configured one is left alone.
        let plain = Colors {
            accent: Color::Default,
            ..Colors::default()
        };
        assert_eq!(banner(&plain, "abc"), banner(&Colors::default(), "abc"));
        let red = Colors {
            accent: Color::Index(1),
            ..Colors::default()
        };
        assert_eq!(
            banner(&red, "abc"),
            format!(
                "\x1b[38;5;1m{}\x1b[38;5;8m \u{b7} \x1b[38;5;8mabc\x1b[0m\n",
                crate::NAME
            )
        );
    }
}
