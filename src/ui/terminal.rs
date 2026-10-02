//! The terminal: raw mode, frames, and lending it to another program.
use super::{
    line::{Line, Style},
    state::State,
};
use crate::{
    cancel,
    config::{Color, Colors},
    error::{Error, Result},
};
use crossterm::{
    cursor::{Hide, MoveRight, MoveUp, Show},
    event::{
        DisableBracketedPaste, EnableBracketedPaste, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute, queue,
    style::{self, Attribute, Print, SetAttribute, SetBackgroundColor, SetForegroundColor},
    terminal::{self, Clear, ClearType},
};
use std::{
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
};
use unicode_width::UnicodeWidthStr;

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
    pub(super) colors: Colors,
}
impl Terminal {
    pub(super) fn enter(colors: Colors) -> Result<Self> {
        let guard = Self {
            above: Vec::new(),
            column: 0,
            lost: None,
            colors,
        };
        raw()?;
        Ok(guard)
    }
    /// Erase the live area and print the finished lines above it.
    fn finished(&mut self, state: &mut State, width: usize) -> Result<Vec<u8>> {
        let mut frame = Vec::new();
        queue!(frame, Hide, Print('\r'))?;
        let up = rows_up(&self.above, self.column, width);
        if up > 0 {
            queue!(frame, MoveUp(up.min(usize::from(u16::MAX)) as u16))?;
        }
        queue!(frame, Clear(ClearType::FromCursorDown))?;
        self.above.clear();
        self.column = 0;
        for line in state.take() {
            print(&mut frame, &line, &self.colors)?;
            queue!(frame, Print("\r\n"))?;
        }
        Ok(frame)
    }
    pub(super) fn draw(&mut self, state: &mut State) -> Result<()> {
        if let Some(error) = self.lost {
            return Err(error);
        }
        let (width, height) = terminal::size()?;
        // A pathological reported size cannot amplify the frame.
        state.width = usize::from(width.clamp(1, 1000));
        let height = usize::from(height.clamp(2, 500));
        state.height = height;
        let mut frame = self.finished(state, usize::from(width))?;
        let (live, row, column) = state.live(height - 1);
        for (index, line) in live.iter().enumerate() {
            if index > 0 {
                queue!(frame, Print("\r\n"))?;
            }
            print(&mut frame, line, &self.colors)?;
        }
        let up = live.len() - 1 - row;
        if up > 0 {
            queue!(frame, MoveUp(up as u16))?;
        }
        queue!(frame, Print('\r'))?;
        if column > 0 {
            queue!(frame, MoveRight(column as u16))?;
        }
        queue!(frame, Show)?;
        self.above = live[..row].iter().map(|line| line.text().width()).collect();
        self.column = column;
        show(&frame)
    }
    /// Erase the live area and print what is left to print.
    pub(super) fn close(&mut self, state: &mut State) -> Result<()> {
        let (width, _) = terminal::size()?;
        let mut frame = self.finished(state, usize::from(width))?;
        queue!(frame, Show)?;
        show(&frame)
    }
    /// Hand the terminal to `program FILE` and take it back. Fails with the
    /// program's error, `failed`, or the terminal's, which is also kept.
    pub(super) fn lend(
        &mut self,
        state: &mut State,
        program: &str,
        path: &Path,
        failed: &'static str,
    ) -> Result<()> {
        let lent = self.close(state).and_then(|()| {
            restore();
            let status = cancel::Lent::install().map(|_lent| {
                // The variable is shell text, as with git: `code --wait` works.
                std::process::Command::new("/bin/sh")
                    .arg("-c")
                    .arg(format!("{program} \"$1\""))
                    .arg("sh")
                    .arg(path)
                    .status()
            });
            raw()?;
            status
        });
        match lent {
            Err(error) => {
                self.lost = Some(error);
                Err(error)
            }
            Ok(Ok(status)) if status.success() => Ok(()),
            Ok(Ok(_)) => Err(Error::new(failed)),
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
fn show(frame: &[u8]) -> Result<()> {
    let mut out = io::stdout();
    out.write_all(frame)?;
    out.flush()?;
    Ok(())
}
fn raw() -> Result<()> {
    terminal::enable_raw_mode()?;
    // Unambiguous keys (the kitty protocol), so Shift-Enter is not Enter.
    let keys = PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES);
    Ok(execute!(io::stdout(), EnableBracketedPaste, keys)?)
}
pub(super) fn restore() {
    let _ = execute!(
        io::stdout(),
        SetAttribute(Attribute::Reset),
        DisableBracketedPaste,
        PopKeyboardEnhancementFlags,
        Show
    );
    let _ = terminal::disable_raw_mode();
}
impl Drop for Terminal {
    fn drop(&mut self) {
        restore();
    }
}
/// Each span in its style's color. A set background fills the row.
fn print(frame: &mut Vec<u8>, line: &Line, colors: &Colors) -> Result<()> {
    let background = colors.background != Color::Default;
    if background {
        queue!(frame, SetBackgroundColor(color(colors.background)))?;
    }
    for (style, text) in &line.0 {
        let foreground = match style {
            Style::Plain | Style::Bold => colors.foreground,
            Style::Gray => colors.gray,
            Style::Accent => colors.accent,
        };
        queue!(frame, SetForegroundColor(color(foreground)))?;
        match style {
            Style::Bold => queue!(
                frame,
                SetAttribute(Attribute::Bold),
                Print(text),
                SetAttribute(Attribute::NormalIntensity)
            )?,
            _ => queue!(frame, Print(text))?,
        }
    }
    if background {
        queue!(frame, Clear(ClearType::UntilNewLine))?;
    }
    queue!(frame, SetAttribute(Attribute::Reset))?;
    Ok(())
}
fn color(color: Color) -> style::Color {
    match color {
        Color::Default => style::Color::Reset,
        Color::Index(n) => style::Color::AnsiValue(n),
        Color::Rgb(r, g, b) => style::Color::Rgb { r, g, b },
    }
}
/// A private file in the temporary directory, removed on drop.
pub(super) struct Temp(pub(super) PathBuf);
impl Temp {
    pub(super) fn new(text: &str) -> Result<Self> {
        let temp =
            Self(std::env::temp_dir().join(format!("harness-{}.md", crate::file::random()?)));
        crate::file::create_file(&temp.0, text.as_bytes())?;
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
mod tests {
    use super::*;

    #[test]
    fn rows_above_the_cursor_count_as_rewrapped_at_the_width() {
        assert_eq!(rows_up(&[], 5, 80), 0);
        assert_eq!(rows_up(&[79, 0, 10], 2, 80), 3);
        // Narrowed to 40: the 79-column row now takes two, and so does the
        // cursor's own row up to the cursor.
        assert_eq!(rows_up(&[79, 0, 10], 45, 40), 5);
        assert_eq!(rows_up(&[80], 0, 80), 1, "a full row does not wrap");
    }
}
