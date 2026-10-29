//! The terminal: the alternate screen, a frame per redraw, and lending it to
//! another program.
use super::{
    input::Keys,
    line::{Line, Style, safe},
    palette::Drawn,
    state::{Selection, State},
    width::columns,
};
use crate::{
    cancel,
    config::Color,
    error::{Error, Result},
    executor,
};
use ratatui::{
    Terminal as Screen,
    backend::TermionBackend,
    layout::Rect,
    style::{Color as Paint, Modifier, Style as Pen},
    text::{Line as Text, Span},
    widgets::Paragraph,
};
use std::{
    collections::VecDeque,
    io::{self, IsTerminal, Stdout, Write},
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
/// The rendered rows the view keeps. Past this, the oldest leave and are read
/// again from the log when the reader scrolls back to them (D19).
pub(super) const ROW_BUDGET: usize = 16 * 1024 * 1024;

/// The rendered rows a view keeps, oldest first, and the log length each began
/// at: where a read back continues from, and what leaving costs in bytes.
struct Log {
    rows: VecDeque<Line>,
    starts: VecDeque<u64>,
    bytes: usize,
    /// What `bytes` may reach before the oldest row leaves.
    budget: usize,
    /// Nothing older is left to read.
    exhausted: bool,
    /// The log row where the newest user message begins, when the view holds
    /// one, and that row's place among the wrapped rows the frame draws.
    user: Option<usize>,
    user_screen: Option<usize>,
}
impl Default for Log {
    fn default() -> Self {
        Self {
            rows: VecDeque::new(),
            starts: VecDeque::new(),
            bytes: 0,
            budget: ROW_BUDGET,
            exhausted: false,
            user: None,
            user_screen: None,
        }
    }
}
impl Log {
    fn len(&self) -> usize {
        self.rows.len()
    }
    fn iter(&self) -> impl Iterator<Item = &Line> {
        self.rows.iter()
    }
    /// Add rows that began at `at`; true when the budget pushed the oldest out.
    fn push(&mut self, rows: impl IntoIterator<Item = Line>, at: u64) -> bool {
        for line in rows {
            // The newest user message's first row is the one the top of the
            // transcript pins: a row that follows another of the user's is
            // the same message's next line, or its wrapped rest.
            if is_user(&line) && !self.rows.back().is_some_and(is_user) {
                self.user = Some(self.rows.len());
                self.user_screen = None;
            }
            self.bytes += line.text().len();
            self.rows.push_back(line);
            self.starts.push_back(at);
        }
        // What the reader sees is the newest rows; the oldest go first, one
        // row staying so a viewport always has one.
        let mut evicted = false;
        while self.bytes > self.budget && self.rows.len() > 1 {
            let line = self.rows.pop_front().unwrap();
            self.starts.pop_front();
            self.bytes -= line.text().len();
            evicted = true;
            // What the row the view pins began at moves up with it, and a
            // row that leaves takes its message with it.
            self.user = match self.user {
                Some(0) | None => None,
                Some(index) => Some(index - 1),
            };
            self.user_screen = None;
        }
        evicted
    }
    /// Put older rows in front. When the row after the chunk is blank
    /// already, the chunk's last blank row goes, so two chunks meet with one
    /// blank row, as one fold would make them.
    fn prepend(&mut self, mut rows: Vec<Line>, at: u64) {
        if rows.last().is_some_and(|line| line.text().is_empty())
            && self.rows.front().is_some_and(|line| line.text().is_empty())
        {
            rows.pop();
        }
        for line in rows.into_iter().rev() {
            self.bytes += line.text().len();
            self.rows.push_front(line);
            self.starts.push_front(at);
        }
    }
    fn start(&self) -> u64 {
        self.starts.front().copied().unwrap_or(0)
    }
    /// Take the newest `rows` rows back: a block of calls they showed folded
    /// into one row, which takes their place. The row a user message is
    /// pinned by leaves with its message.
    fn take_back(&mut self, rows: usize) {
        for _ in 0..rows.min(self.rows.len()) {
            let Some(line) = self.rows.pop_back() else {
                break;
            };
            self.starts.pop_back();
            self.bytes -= line.text().len();
        }
        self.user = self.user.filter(|index| *index < self.rows.len());
        self.user_screen = None;
    }
}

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
    screen: Screen<TermionBackend<Stdout>>,
    /// The rows the log has given so far, oldest first, as they were built.
    log: Log,
    /// The banner at the log's front, as the frame drew it: its form depends
    /// on the size, and a name or launcher can change as the session runs.
    head: Vec<Line>,
    /// The reader asked for rows older than the ones kept.
    wants: bool,
    /// `log` broken into screen rows at the width of the last frame, and how
    /// many of its rows that covers, so a push wraps only what it adds.
    rows: Vec<Text<'static>>,
    wrapped: usize,
    wrapped_width: usize,
    /// `rows` is for another width, or the log changed since it was built.
    broken: bool,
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
            screen: Screen::new(TermionBackend::new(io::stdout()))?,
            log: Log::default(),
            head: Vec::new(),
            wants: false,
            rows: Vec::new(),
            wrapped: 0,
            wrapped_width: 0,
            broken: true,
            lost: None,
            size,
            shown: (0, 0),
            pinned: None,
            title: String::new(),
            drawn: Vec::new(),
            colors,
            keys: Keys::default(),
        })
    }
    /// Whether the size changed since the last draw.
    pub(super) fn resized(&self) -> Result<bool> {
        Ok(size()? != self.size)
    }
    pub(super) fn draw(&mut self, state: &mut State, read: u64) -> Result<()> {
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
        // The banner takes a form its rows fit: three beside the logo, or one
        // after its glyphs. Rebuilt here, where the size is known.
        state.banner();
        let head: Vec<Line> = state.head().to_vec();
        // The bell first, as the question it is for appears.
        let bell = state.take_notification();
        let finished = state.take();
        // A block of calls folds: the rows it showed leave the log, and the
        // one row that says how many takes their place.
        let back = state.take_retract();
        if back > 0 {
            self.take_back(back);
        }
        // A repaint replaces the log: the transcript was read again, so a row
        // the conversation dropped leaves the screen with it. Every cell of
        // the screen is written again each frame, so no erase is needed, and
        // ratatui's own `clear` is not usable: it asks the terminal for the
        // cursor position, which a pipe or a test's pty never answers.
        if state.take_repaint() {
            self.log = Log::default();
            // The wrapped rows are of the transcript that just went: the
            // width says so, so the next draw builds them again.
            self.rows.clear();
            self.wrapped = 0;
            self.wrapped_width = 0;
            self.broken = true;
            // The banner is the log's first row: one place writes it, at
            // open, on a switch, and on every repaint.
            self.push(head.clone(), 0);
            self.head = head;
        } else if head != self.head {
            self.replace_head(head);
        }
        self.broken |= resized || !finished.is_empty();
        self.push(finished, read);
        // The reply still streaming and the calls still running belong to the
        // transcript, in the place their finished rows will take; only the
        // input and the status line are pinned under it.
        let tail = state.tail();
        let pinned = state.pinned(height);
        let (below, row, column) = (pinned.rows, pinned.row, pinned.column);
        if self.broken {
            self.refresh();
            self.broken = false;
        }
        self.wants = false;
        // A reader at the oldest row asks for the log before it; nothing
        // older is read again.
        let pinned = below.len().min(height);
        let total = self.rows.len() + tail.len();
        // The newest user message's first row stays at the top of the
        // transcript once it scrolls off it, the way the input stays at the
        // bottom: it takes a row of its own, so the rows under it are one
        // fewer.
        let mut viewport = height.saturating_sub(pinned);
        let mut scroll = state.scroll.min(total.saturating_sub(viewport));
        let mut sticky = self.sticky(total, viewport, scroll);
        // The pinned row is one of the transcript's own: the body is the rows
        // under it, and no row of theirs goes blank for it.
        let mut head = 0;
        if sticky.is_some() {
            viewport -= 1;
            head = 1;
            scroll = scroll.min(total.saturating_sub(viewport));
            sticky = self.sticky(total, viewport, scroll);
        }
        // What the wheel and the page keys may reach: neither walks past the
        // newest row, so no row says "latest message" over nothing.
        state.scroll_max = total.saturating_sub(viewport);
        state.scroll = scroll;
        self.wants = scroll > 0 && scroll + viewport >= total;
        let from = total.saturating_sub(viewport + scroll);
        self.shown = (from, viewport);
        self.pinned = sticky;
        let width = usize::from(self.size.0).max(1);
        let tail: Vec<Text<'static>> = (tail.iter())
            .map(|line| text(line, &self.colors, width))
            .collect();
        let below: Vec<Text<'static>> = (below.iter())
            .map(|line| text(line, &self.colors, width))
            .collect();
        if !bell.is_empty() {
            show(&bell)?;
        }
        // Every frame starts as the last one did, so a reader can tell them
        // apart and no frame is taken for part of another.
        show(MARK)?;
        let selection = state.selection;
        let Self {
            screen,
            rows,
            drawn,
            ..
        } = self;
        screen.draw(|frame| {
            let area = frame.area();
            let pinned = u16::try_from(below.len())
                .unwrap_or(u16::MAX)
                .min(area.height);
            // The transcript fills the rows above the pinned block from the
            // top down; the reader's offset counts back from the newest row
            // and cannot pass the oldest one the view holds.
            let height = u16::try_from(viewport).unwrap_or(u16::MAX).min(area.height);
            let head = u16::try_from(head).unwrap_or(u16::MAX);
            // The pinned row keeps the first row, and the body fills every
            // row the pinned block leaves above it.
            let viewport = Rect {
                y: area.y + head,
                height,
                ..area
            };
            // A frame takes the rows it shows and no more: the whole log is
            // kept, so cloning it would grow with the session.
            let shown: Vec<Text<'static>> = (rows.iter())
                .skip(from)
                .take(usize::from(viewport.height))
                .cloned()
                .chain(tail)
                .collect();
            if let Some(index) = sticky {
                let row = rows.get(index).cloned().unwrap_or_default();
                let top = Rect { height: 1, ..area };
                frame.render_widget(Paragraph::new(vec![row]), top);
            }
            frame.render_widget(Paragraph::new(shown), viewport);
            // The pinned rows are the screen's last ones, whatever the
            // transcript holds: a short log leaves blank rows above them.
            let under = Rect {
                y: area.height.saturating_sub(pinned),
                height: pinned,
                ..area
            };
            frame.render_widget(Paragraph::new(below), under);
            // A drag over cells no click acts on is the reader's selection:
            // they show reversed, and the frame's own characters are kept.
            if let Some(selection) = selection {
                let cells = frame.buffer_mut();
                let area = cells.area;
                *drawn = (0..area.height)
                    .map(|row| {
                        (0..area.width)
                            .map(|column| {
                                cells
                                    .cell((column, row))
                                    .and_then(|cell| cell.symbol().chars().next())
                            })
                            .collect()
                    })
                    .collect();
                let ((top, left), (bottom, right)) = selection.ordered();
                let last = usize::from(area.height).saturating_sub(1);
                let end = usize::from(area.width).saturating_sub(1);
                for row in top..=bottom.min(last) {
                    let from = if row == top { left.min(end) } else { 0 };
                    let to = if row == bottom { right.min(end) } else { end };
                    for column in from..=to {
                        let (x, y) = (
                            u16::try_from(column).unwrap_or(u16::MAX),
                            u16::try_from(row).unwrap_or(u16::MAX),
                        );
                        if let Some(cell) = cells.cell_mut((x, y)) {
                            cell.modifier.insert(Modifier::REVERSED);
                        }
                    }
                }
            }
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
    /// The text a selection covers: the cells of the last frame, from one
    /// end of it to the other. `None` when they hold nothing to copy.
    pub(super) fn selected(&self, selection: &Selection) -> Option<String> {
        selected_text(&self.drawn, selection)
    }
    /// Put `text` on the terminal's clipboard, as OSC 52 carries it: the
    /// sequence every terminal with a copy path reads, and one that needs no
    /// program of its own.
    pub(super) fn copy(&self, text: &str) -> Result<()> {
        show(&format!("\x1b]52;c;{}\x1b\\", base64(text)))?;
        io::stdout().flush()?;
        Ok(())
    }
    /// The text of the drawn row `row` of the screen, counted from the top,
    /// when a click landed in the transcript.
    pub(super) fn transcript_row(&self, row: usize) -> Option<String> {
        let (from, viewport) = self.shown;
        if row >= viewport {
            return None;
        }
        // The pinned row is the first of the transcript's, and the one it was
        // taken from is not drawn below it.
        let index = match self.pinned {
            Some(pinned) => match row {
                0 => pinned,
                row => from + row - 1,
            },
            None => from + row,
        };
        let line = self.rows.get(index)?;
        Some(
            (line.spans.iter())
                .map(|span| span.content.as_ref())
                .collect(),
        )
    }
    /// The row the frame pins to the top of the transcript, when the newest
    /// user message's first row is above what the viewport shows: the row
    /// itself, so nothing about it changes as it goes and comes back.
    fn sticky(&self, total: usize, viewport: usize, scroll: usize) -> Option<usize> {
        let index = self.log.user_screen?;
        let from = total.saturating_sub(viewport + scroll);
        (viewport > 1 && index < from).then_some(index)
    }
    /// Add rows the log gave, each beginning at `at`. The oldest leave when
    /// the budget is passed, so what the view holds is bounded by bytes.
    pub(super) fn push(&mut self, rows: impl IntoIterator<Item = Line>, at: u64) {
        let before = self.log.len();
        let evicted = self.log.push(rows, at);
        if self.log.len() == before {
            return;
        }
        self.broken = true;
        if evicted {
            self.rows.clear();
            self.wrapped = 0;
            self.head.clear();
        }
    }
    /// Swap the banner the log opens with for `head`, when a resize or a
    /// name or launcher change gives it another form. Once the row budget
    /// has pushed the old banner out, the log begins after it and the new
    /// one is not put back: the reader is past it.
    fn replace_head(&mut self, head: Vec<Line>) {
        let old = std::mem::take(&mut self.head);
        let shown = !old.is_empty()
            && old.len() <= self.log.len()
            && (self.log.rows.iter().take(old.len())).eq(old.iter());
        if !shown {
            return;
        }
        for _ in 0..old.len() {
            let line = self.log.rows.pop_front().unwrap();
            self.log.starts.pop_front();
            self.log.bytes -= line.text().len();
        }
        self.log.bytes += (head.iter()).map(|line| line.text().len()).sum::<usize>();
        for line in head.iter().rev() {
            self.log.rows.push_front(line.clone());
            self.log.starts.push_front(0);
        }
        if let Some(index) = self.log.user {
            self.log.user = Some(index.saturating_sub(old.len()) + head.len());
        }
        self.log.user_screen = None;
        self.head = head;
        self.rows.clear();
        self.wrapped = 0;
        self.wrapped_width = 0;
        self.broken = true;
    }
    /// The oldest row kept began at `at`: what a read back that added no row
    /// has covered, so the next one continues before it.
    pub(super) fn retract(&mut self, at: u64) {
        if let Some(start) = self.log.starts.front_mut() {
            *start = at;
        }
    }
    /// Take the newest `rows` rows of the log back, and build the frame's
    /// rows again: they no longer end where the log does.
    fn take_back(&mut self, rows: usize) {
        self.log.take_back(rows);
        self.rows.clear();
        self.wrapped = 0;
        self.log.user_screen = None;
        self.broken = true;
    }
    /// Rows older than the ones kept, put back in front of them.
    pub(super) fn prepend(&mut self, rows: Vec<Line>, at: u64) {
        let count = rows.len();
        if !self.broken && self.wrapped == self.log.len() {
            let width = usize::from(self.size.0).max(1);
            let mut broken: Vec<Text<'static>> = (rows.iter())
                .flat_map(|line| line.wrap(width))
                .map(|line| text(&line, &self.colors, width))
                .collect();
            let added = broken.len();
            self.rows.splice(0..0, broken.drain(..));
            self.wrapped += count;
            if let Some(index) = &mut self.log.user_screen {
                *index += added;
            }
        } else {
            // The rows the view wrapped no longer line up with the log: the
            // next refresh wraps all of them again.
            self.rows.clear();
            self.wrapped = 0;
            self.log.user_screen = None;
        }
        self.log.prepend(rows, at);
        self.log.user = self.log.user.map(|index| index + count);
        self.broken = true;
    }
    /// Keep only `bytes` of rows: a test's budget, so a session longer than
    /// the one a reader scrolls through is a few hundred rows, not millions.
    #[cfg(test)]
    pub(super) fn budget(&mut self, bytes: usize) {
        self.log.budget = bytes;
    }
    /// The rows the last frame drew, as text.
    #[cfg(test)]
    pub(super) fn framed(&self) -> Vec<String> {
        (self.rows.iter())
            .map(|row| {
                (row.spans.iter())
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }
    /// The rows the view holds, oldest first, as text.
    #[cfg(test)]
    pub(super) fn texts(&self) -> Vec<String> {
        (self.log.iter()).map(Line::text).collect()
    }
    /// The log length the oldest row kept began at.
    pub(super) fn start(&self) -> u64 {
        self.log.start()
    }
    /// The reader is at the oldest row and asked to go on.
    pub(super) fn wants(&self) -> bool {
        self.wants && !self.log.exhausted
    }
    /// The log holds nothing older than the oldest row kept.
    pub(super) fn done(&mut self) {
        self.log.exhausted = true;
    }
    /// Break the rows of `log` the last frame's width has not seen yet, or
    /// all of them when the width itself changed.
    fn refresh(&mut self) {
        let width = usize::from(self.size.0).max(1);
        if width != self.wrapped_width || self.wrapped > self.log.len() {
            self.rows.clear();
            self.wrapped = 0;
            self.log.user_screen = None;
        }
        let Self {
            log,
            rows,
            wrapped,
            colors,
            ..
        } = self;
        let (mut at, marked, len) = (None, log.user, log.len());
        if len > *wrapped {
            for (index, line) in (log.iter()).enumerate().skip(*wrapped) {
                if Some(index) == marked {
                    at = Some(rows.len());
                }
                let broken = line.wrap(width);
                rows.extend((broken.into_iter()).map(|row| text(&row, colors, width)));
            }
            if at.is_some() {
                log.user_screen = at;
            }
            *wrapped = len;
        }
        self.wrapped_width = width;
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
        write!(io::stdout(), "{}", ToAlternateScreen)?;
        show(HIDE)?;
        self.screen = Screen::new(TermionBackend::new(io::stdout()))?;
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
/// One `Line` as ratatui's, each span in its style's color. The user's text
/// has a secondary background only through its last character; the UI
/// background fills the row. A `Style::Name` span carries its own background
/// instead, the accent, with the text in the row's background color: the badge
/// is set on top of it, so it keeps the row's shade of the accent. With a
/// `default` background, reverse video puts the terminal's own background into
/// the text and the accent behind it. The name is bold, so it reads as the
/// session's own label, and a `default` accent leaves it bold and plain.
/// A link's URL is its own text, so its target is what the row already shows:
/// ratatui has no OSC 8, and a row that carries its target as text copies as a
/// link where the terminal takes one.
fn text(line: &Line, colors: &Drawn, width: usize) -> Text<'static> {
    let user = line.0.iter().any(|(style, _)| *style == Style::User);
    let row = match user {
        true if colors.secondary != Color::Default => colors.secondary,
        _ => colors.background,
    };
    let mut spans: Vec<Span<'static>> = (line.0.iter())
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
                    pen = Pen::default()
                        .fg(paint(row))
                        .bg(paint(colors.accent))
                        .add_modifier(Modifier::BOLD);
                }
                Style::Name if colors.accent != Color::Default => {
                    pen = Pen::default()
                        .fg(paint(colors.accent))
                        .add_modifier(Modifier::REVERSED | Modifier::BOLD);
                }
                Style::Name => pen = pen.add_modifier(Modifier::BOLD),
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
    // The user's own message is a rectangle: the row is filled to the frame's
    // width with its background, so no ragged edge is left to read.
    if user {
        let shown = columns(&line.text());
        if shown < width {
            let pen = Pen::default().bg(paint(row)).fg(paint(colors.foreground));
            spans.push(Span::styled(" ".repeat(width - shown), pen));
        }
    }
    Text::from(spans)
}
/// Whether the log row is one line of the user's own message.
fn is_user(line: &Line) -> bool {
    (line.0.first()).is_some_and(|(style, _)| *style == Style::User)
}
/// A config color as the terminal's.
fn paint(color: Color) -> Paint {
    match color {
        Color::Default => Paint::Reset,
        Color::Index(n) => Paint::Indexed(n),
        Color::Rgb(r, g, b) => Paint::Rgb(r, g, b),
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

/// `text` in base64, the alphabet OSC 52 carries it in.
fn base64(text: &str) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(text.len().div_ceil(3) * 4);
    for chunk in text.as_bytes().chunks(3) {
        let mut bits = [0u8; 3];
        bits[..chunk.len()].copy_from_slice(chunk);
        let value = (u32::from(bits[0]) << 16) | (u32::from(bits[1]) << 8) | u32::from(bits[2]);
        for shift in [18, 12, 6, 0] {
            out.push(char::from(LETTERS[((value >> shift) & 0b11_1111) as usize]));
        }
    }
    // A last group of one byte carries two letters, of two bytes, three.
    let padding = (3 - text.len() % 3) % 3;
    out.truncate(out.len() - padding);
    for _ in 0..padding {
        out.push('=');
    }
    out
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
            TermionBackend::new(io::stdout()),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 80, 24)),
            },
        )
        .unwrap();
        std::mem::ManuallyDrop::new(Terminal {
            screen,
            log: Log::default(),
            head: Vec::new(),
            wants: false,
            rows: Vec::new(),
            wrapped: 0,
            wrapped_width: 0,
            broken: false,
            lost: None,
            size: (80, 24),
            shown: (0, 0),
            pinned: None,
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
    fn the_clipboard_sequence_carries_base64() {
        assert_eq!(base64(""), "");
        assert_eq!(base64("f"), "Zg==");
        assert_eq!(base64("fo"), "Zm8=");
        assert_eq!(base64("foo"), "Zm9v");
        assert_eq!(base64("hello\nworld"), "aGVsbG8Kd29ybGQ=");
    }

    #[test]
    fn the_newest_user_messages_first_row_is_the_one_the_top_pins() {
        let row = |text: &str| Line::raw(Style::Plain, text.into());
        let ask = |text: &str| Line::raw(Style::User, text.into());
        let mut term = quiet();
        term.push(
            [
                row("first"),
                Line(Vec::new()),
                ask("one"),
                ask("one more line"),
                row("reply"),
            ],
            0,
        );
        term.refresh();
        // The message's first row, not its last: a two-line message is one
        // message, and its second line is not where it begins.
        assert_eq!(term.log.user_screen, Some(2));
        // Nothing to pin while the row is in sight.
        assert_eq!(term.sticky(5, 5, 0), None);
        assert_eq!(term.sticky(5, 3, 0), None);
        // Once it is above the viewport, the frame pins it.
        assert_eq!(term.sticky(5, 2, 0), Some(2));
        // A view of one row has no room to pin anything over it.
        assert_eq!(term.sticky(5, 1, 0), None);
        // A later message takes its place, and a new one after it again.
        term.push([Line(Vec::new()), ask("two"), row("reply")], 40);
        term.refresh();
        assert_eq!(term.log.user, Some(6), "the new message, after its blank");
        assert_eq!(term.log.user_screen, Some(6));
        // A width change wraps the rows again and finds it there.
        term.size = (20, 24);
        term.refresh();
        assert_eq!(term.log.user_screen, Some(6));
        assert_eq!(term.texts().len(), 8);
        // A row the budget pushes out takes its message with it.
        let mut term = quiet();
        term.budget(2);
        term.push([ask("gone")], 0);
        term.refresh();
        assert_eq!(term.log.user_screen, Some(0));
        term.push([row("next")], 8);
        term.refresh();
        assert_eq!(term.log.user, None, "the message left with its row");
        assert_eq!(term.log.user_screen, None);
    }

    #[test]
    fn a_changed_banner_replaces_the_rows_the_log_opens_with() {
        let row = |text: &str| Line::new(Style::Plain, text);
        // The one-row banner gives way to the three-row form, and the
        // transcript under it keeps its place.
        let mut term = quiet();
        let small = vec![row("small"), Line(Vec::new())];
        term.push(small.clone(), 0);
        term.head = small;
        term.push([row("q0")], 1);
        let big = vec![row("a"), row("b"), row("c"), Line(Vec::new())];
        term.replace_head(big.clone());
        assert_eq!(term.texts(), ["a", "b", "c", "", "q0"]);
        assert_eq!(term.head, big);
        // Once the budget has pushed the banner out, nothing puts it back:
        // the reader is past it.
        let mut term = quiet();
        term.budget(4);
        let head = vec![row("head")];
        term.push(head.clone(), 0);
        term.head = head;
        term.push([row("q0"), row("q1")], 1);
        assert!(term.head.is_empty());
        term.replace_head(vec![row("a"), row("b")]);
        assert_eq!(term.texts(), ["q0", "q1"]);
    }

    #[test]
    fn a_row_taken_back_leaves_the_frame_built_again() {
        let row = |text: &str| Line::raw(Style::Plain, text.into());
        let mut term = quiet();
        term.push([row("banner"), Line(Vec::new()), row("$ a"), row("$ b")], 0);
        term.refresh();
        // A block of calls folds: the rows it showed go, and the one row that
        // counts them takes their place.
        term.take_back(2);
        term.push([row("▸ 2 calls")], 0);
        term.refresh();
        assert_eq!(term.texts(), ["banner", "", "▸ 2 calls"]);
        assert_eq!(
            term.framed(),
            ["banner", "", "▸ 2 calls"],
            "the frame's rows are built again, never appended to the old ones"
        );
        // A user message keeps the row the top of the transcript pins, and a
        // take back that reaches it lets it go with the message.
        let ask = |text: &str| Line::raw(Style::User, text.into());
        let mut term = quiet();
        term.push([row("banner"), ask("go"), row("$ a")], 0);
        term.refresh();
        term.take_back(1);
        assert_eq!(term.texts(), ["banner", "go"]);
        assert_eq!(term.log.user, Some(1));
        term.take_back(2);
        assert!(term.texts().is_empty());
        assert_eq!(term.log.user, None);
        assert_eq!(term.start(), 0, "nothing older is read again");
    }

    #[test]
    fn two_chunks_meet_with_one_blank_row() {
        let row = |text: &str| Line::raw(Style::Plain, text.into());
        // A chunk that opens with a message carries the blank row before it,
        // and the chunk under it ends on a row of its own.
        let mut term = quiet();
        term.push([Line(Vec::new()), row("a0")], 40);
        term.prepend(vec![row("q0")], 20);
        assert_eq!(term.texts(), ["q0", "", "a0"]);
        // A chunk that ends blank gives its own blank row up, so the join
        // keeps one, never two.
        let mut term = quiet();
        term.push([Line(Vec::new()), row("a0")], 40);
        term.prepend(vec![row("q0"), Line(Vec::new())], 20);
        assert_eq!(term.texts(), ["q0", "", "a0"]);
        // A chunk whose fold ended blank and a row that opens one: one blank.
        let mut term = quiet();
        term.push([Line(Vec::new()), Line(Vec::new()), row("a0")], 40);
        term.prepend(vec![row("q0"), Line(Vec::new())], 20);
        assert_eq!(term.texts(), ["q0", "", "", "a0"]);
        // What a whole fold leaves between a session's first row and its
        // banner: the first chunk adds no blank row above it.
        let mut term = quiet();
        term.push([row("banner"), Line(Vec::new()), row("q0")], 0);
        assert_eq!(term.texts(), ["banner", "", "q0"]);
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
    fn a_bold_name_badge_uses_accent_over_the_terminals_default_background() {
        let line = Line::raw(Style::Name, " parser ".into()).and(Style::Secondary, " rest".into());
        // Reverse video uses the terminal's own background for the text,
        // without knowing its RGB value. It ends before the next span.
        let drawn = text(&line, &Drawn::default(), 80);
        assert_eq!(drawn.spans[0].style.fg, Some(Paint::Indexed(9)));
        assert_eq!(
            drawn.spans[0].style.add_modifier,
            Modifier::REVERSED | Modifier::BOLD
        );
        assert_eq!(drawn.spans[1].style.fg, Some(Paint::Indexed(8)));
        assert_eq!(drawn.spans[1].style.add_modifier, Modifier::empty());
        // Over a row with its own background, the accent is the background
        // and the row's is the text.
        let colors = Drawn {
            background: Color::Rgb(10, 20, 30),
            ..Drawn::default()
        };
        let drawn = text(&line, &colors, 80);
        assert_eq!(drawn.spans[0].style.fg, Some(Paint::Rgb(10, 20, 30)));
        assert_eq!(drawn.spans[0].style.bg, Some(Paint::Indexed(9)));
    }

    #[test]
    fn emphasis_combines_and_a_link_sets_its_url_as_its_text() {
        let line = Line::raw(Style::BoldItalic, "both".into())
            .and(Style::Plain, " see ".into())
            .and(Style::Link, "https://x".into());
        let drawn = text(&line, &Drawn::default(), 80);
        assert_eq!(
            drawn.spans[0].style.add_modifier,
            Modifier::BOLD | Modifier::ITALIC
        );
        // The row keeps the URL as its text, in the accent: the target is
        // what the row shows, and a copy keeps it.
        assert_eq!(drawn.spans[2].style.fg, Some(Paint::Indexed(9)));
        let whole: String = (drawn.spans.iter())
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(whole, "both see https://x");
    }

    #[test]
    fn the_users_background_covers_the_row_and_the_accent_before_it() {
        let line = Line::raw(Style::Accent, "\u{203a} ".into()).and(Style::User, "hi".into());
        // The view reads the row: the user's span on secondary, the accent
        // before it on the background, and the rest of the width filled, so
        // the message is a rectangle and not a ragged edge.
        let drawn = text(&line, &Drawn::default(), 6);
        assert_eq!(drawn.spans.last().unwrap().content.len(), 2);
        assert_eq!(
            drawn.spans.last().unwrap().style.bg,
            Some(Paint::Indexed(8))
        );
        assert_eq!(drawn.spans[0].style.fg, Some(Paint::Indexed(9)));
        assert_eq!(drawn.spans[0].style.bg, Some(Paint::Indexed(8)));
        assert_eq!(drawn.spans[1].style.bg, Some(Paint::Indexed(8)));
        // A `default` secondary leaves the row on the background.
        let colors = Drawn {
            secondary: Color::Default,
            ..Drawn::default()
        };
        let drawn = text(&line, &colors, 80);
        assert_eq!(drawn.spans[1].style.bg, Some(Paint::Reset));
    }

    #[test]
    fn a_default_accent_keeps_the_name_bold_and_plain() {
        let line = Line::raw(Style::Name, " parser ".into());
        for background in [Color::Default, Color::Rgb(10, 20, 30)] {
            let colors = Drawn {
                background,
                accent: Color::Default,
                ..Drawn::default()
            };
            let drawn = text(&line, &colors, 80);
            assert_eq!(drawn.spans[0].style.fg, Some(Paint::Reset));
            assert_eq!(drawn.spans[0].style.bg, Some(paint(background)));
            assert_eq!(drawn.spans[0].style.add_modifier, Modifier::BOLD);
        }
    }
}
