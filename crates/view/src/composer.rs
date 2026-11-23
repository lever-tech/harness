//! A bounded prompt, its grapheme caret, sent recall and local edit history.
mod layout;
mod motion;
mod undo;

use lh_core::{conversation::PROMPT_LIMIT, text::Texts};
use lh_front::Line;
use lh_front::keys::{Code, Key};
use std::sync::Arc;
use undo::Undo;

pub(crate) const RECALL_BYTES: usize = 1024 * 1024;

/// Why an atomic insertion was refused; the existing text and caret are unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    PromptLimit,
}

/// The visible prompt rows and a viewport-relative caret; zero geometry has no caret.
#[derive(Debug, PartialEq, Eq)]
pub struct Laid {
    pub lines: Vec<Line>,
    pub cursor: Option<(u16, u16)>,
    pub scroll: usize,
    pub total_rows: usize,
}

/// A pure editor. Unbound vertical keys use the width of its most recent layout.
#[derive(Default)]
pub struct Composer {
    text: String,
    cursor: usize,
    history: Texts<Arc<str>, 128, RECALL_BYTES>,
    draft: String,
    undo: Undo,
    killed: String,
    killing: bool,
    width: Option<u16>,
    scroll: usize,
    /// The rows the last layout had, and those it showed: what is out of
    /// sight on either side is the border's to count.
    rows: usize,
    height: usize,
    /// What shows was moved apart from the caret: the caret stays where
    /// it is, in sight or not, until it or the draft moves.
    free: bool,
    goal: Option<usize>,
    refused: Option<Refused>,
    single_line: bool,
}

impl Composer {
    /// Start an empty editor; before the first layout, arrows use explicit lines only.
    pub fn new() -> Self {
        Self::default()
    }

    /// Start an empty single-line editor: newline chords are ignored and
    /// pasted line breaks become spaces.
    pub fn single_line() -> Self {
        Self {
            single_line: true,
            ..Self::default()
        }
    }

    /// Allow multiple lines without discarding any text or caret state.
    pub(crate) fn set_multiline(&mut self) {
        self.single_line = false;
    }

    /// The source text, not its escaped or wrapped presentation.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Whether sending would supply no text.
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Whether what is typed next begins a word.
    pub fn begins_word(&self) -> bool {
        let before = self.text[..self.cursor].chars().next_back();

        before.is_none_or(char::is_whitespace)
    }

    /// The last rejected editing-key insertion, for the caller's transient status.
    pub fn refusal(&self) -> Option<Refused> {
        self.refused
    }

    /// Restore a whole prompt atomically, placing its caret at the end and ending recall.
    pub fn set(&mut self, text: String) -> Result<(), Refused> {
        self.check(text.len())?;
        self.text = text;
        self.cursor = self.text.len();
        self.history.end();
        self.draft.clear();
        self.reset();
        Ok(())
    }

    /// Replace the whole prompt as one undo step, placing its caret at the end
    /// and ending recall. An unchanged text leaves undo and the caret alone.
    pub fn replace(&mut self, text: String) -> Result<(), Refused> {
        self.check(text.len())?;
        if text == self.text {
            return Ok(());
        }
        self.stop();
        self.free = false;
        self.undo.record(&self.text, self.cursor, false);
        self.text = text;
        self.cursor = self.text.len();
        self.history.end();
        self.draft.clear();
        Ok(())
    }

    /// What was sent before, the oldest first, in place of what was held.
    pub fn recalls(&mut self, texts: impl IntoIterator<Item = Arc<str>>) {
        self.history = Texts::default();

        for text in texts {
            self.history.push(text);
        }
    }

    /// A prompt sent now, here or elsewhere: the nearest to recall, unless
    /// it is empty or the one before it.
    pub fn remember(&mut self, text: String) {
        self.remember_shared(text.into());
    }

    pub(crate) fn remember_shared(&mut self, text: Arc<str>) {
        self.history.end();

        if !text.is_empty() && self.history.last() != Some(&text) {
            self.history.push(text);
        }
    }

    /// Send the text whole, remembering it for recall.
    pub fn take(&mut self) -> String {
        let text = std::mem::take(&mut self.text);

        self.remember_shared(Arc::from(text.as_str()));
        self.draft.clear();
        self.cursor = 0;
        self.reset();
        text
    }

    /// Empty the whole draft from wherever the caret is, as one undo step:
    /// what was sent stays to recall and nothing is left to yank.
    pub fn clear(&mut self) {
        self.erase(0, self.text.len());
    }

    /// Insert a bracketed paste as one undo step, normalizing CR/CRLF line breaks
    /// (to LF, or to space in single-line mode) and dropping other controls.
    pub fn paste(&mut self, text: &str) -> Result<(), Refused> {
        fn clean_chars(text: &str, newline: char) -> impl Iterator<Item = char> + '_ {
            let mut chars = text.chars().peekable();

            std::iter::from_fn(move || {
                while let Some(ch) = chars.next() {
                    if ch == '\r' {
                        let _ = chars.next_if_eq(&'\n');
                        return Some(newline);
                    }
                    if ch == '\n' {
                        return Some(newline);
                    }
                    if !ch.is_control() {
                        return Some(ch);
                    }
                }
                None
            })
        }

        let newline = if self.single_line { ' ' } else { '\n' };
        let bytes = clean_chars(text, newline)
            .map(char::len_utf8)
            .sum::<usize>();
        self.check(self.text.len().saturating_add(bytes))?;
        let clean: String = clean_chars(text, newline).collect();
        self.stop();
        self.insert(&clean, false)
    }

    /// Handle a key left unbound by the keymap; false means it has no editor meaning.
    /// Refused printable/yank/newline insertions are handled and exposed through refusal().
    pub fn key(&mut self, key: Key) -> bool {
        self.refused = None;
        if key.control && !key.alt {
            let code = match key.code {
                Code::Char(ch) => ch.to_ascii_lowercase(),
                Code::Left => return self.move_word(false),
                Code::Right => return self.move_word(true),
                _ => return false,
            };
            match code {
                'a' => self.focus(self.start()),
                'e' => self.focus(self.end()),
                'b' => self.focus(motion::before(&self.text, self.cursor)),
                'f' => self.focus(motion::after(&self.text, self.cursor)),
                'p' => self.vertical(false),
                'n' => self.vertical(true),
                'h' => self.erase(motion::before(&self.text, self.cursor), self.cursor),
                'd' => self.erase(self.cursor, motion::after(&self.text, self.cursor)),
                'k' => self.kill(self.cursor, self.kill_end(), false),
                'w' => self.kill(
                    motion::word_back(&self.text, self.cursor),
                    self.cursor,
                    true,
                ),
                'y' => {
                    self.stop();
                    let text = self.killed.clone();
                    let _ = self.insert(&text, false);
                }
                'z' if key.shift => self.restore(true),
                // A terminal keeps Ctrl+Z to suspend: the byte above the
                // letters, Ctrl+_, is the undo it sends instead.
                'z' | '_' => self.restore(false),
                'j' | 'm' if !self.single_line => {
                    self.stop();
                    let _ = self.insert("\n", false);
                }
                _ => return false,
            }
            return true;
        }
        if key.alt && !key.control {
            match key.code {
                Code::Char('b') | Code::Left => return self.move_word(false),
                Code::Char('f') | Code::Right => return self.move_word(true),
                Code::Char('d') => self.kill(
                    self.cursor,
                    motion::word_forward(&self.text, self.cursor),
                    false,
                ),
                Code::Backspace => self.kill(
                    motion::word_back(&self.text, self.cursor),
                    self.cursor,
                    true,
                ),
                _ => return false,
            }
            return true;
        }
        if key.control || key.alt {
            return false;
        }
        match key.code {
            Code::Char(ch) if !ch.is_control() => {
                self.killing = false;
                self.goal = None;
                let _ = self.insert(ch.encode_utf8(&mut [0; 4]), true);
            }
            Code::Enter if !self.single_line => {
                self.stop();
                let _ = self.insert("\n", false);
            }
            Code::Tab => {
                self.stop();
                let _ = self.insert("\t", false);
            }
            Code::Backspace => self.erase(motion::before(&self.text, self.cursor), self.cursor),
            Code::Delete => self.erase(self.cursor, motion::after(&self.text, self.cursor)),
            Code::Left => self.focus(motion::before(&self.text, self.cursor)),
            Code::Right => self.focus(motion::after(&self.text, self.cursor)),
            Code::Home => self.focus(self.start()),
            Code::End => self.focus(self.end()),
            Code::Up => self.vertical(false),
            Code::Down => self.vertical(true),
            _ => return false,
        }
        true
    }

    /// Lay out with the same wrapped rows used by vertical motion, keeping
    /// the caret visible unless the viewport itself was moved.
    pub fn lay(&mut self, width: u16, rows: u16) -> Laid {
        if self.width != Some(width) {
            self.goal = None;
        }
        self.width = Some(width);
        let wrapped = layout::rows(&self.text, usize::from(width).max(1));
        let position = layout::position(&wrapped, self.cursor, usize::from(width).max(1));
        let total_rows = wrapped.len();
        if width == 0 || rows == 0 {
            return Laid {
                lines: Vec::new(),
                cursor: None,
                scroll: self.scroll,
                total_rows,
            };
        }
        let height = usize::from(rows);
        self.rows = total_rows;
        self.height = height;
        if self.free {
            self.scroll = self.scroll.min(total_rows.saturating_sub(height));
        } else {
            self.scroll = self.scroll.min(position.0);
            self.scroll = self.scroll.max((position.0 + 1).saturating_sub(height));
            self.scroll = self.scroll.min(total_rows.saturating_sub(height));
        }
        let lines = wrapped
            .into_iter()
            .skip(self.scroll)
            .take(height)
            .map(|row| row.line)
            .collect();
        let cursor = position
            .0
            .checked_sub(self.scroll)
            .filter(|row| *row < height)
            .map(|row| (row as u16, position.1 as u16));

        Laid {
            lines,
            cursor,
            scroll: self.scroll,
            total_rows,
        }
    }

    /// Refuse growth without altering text, selection, undo or recall.
    fn check(&mut self, bytes: usize) -> Result<(), Refused> {
        self.refused = (bytes > PROMPT_LIMIT).then_some(Refused::PromptLimit);
        self.refused.map_or(Ok(()), Err)
    }

    /// Insert at a cluster seam, recording only the first snapshot of a typing run.
    fn insert(&mut self, text: &str, typing: bool) -> Result<(), Refused> {
        self.check(self.text.len().saturating_add(text.len()))?;
        if text.is_empty() {
            return Ok(());
        }
        self.free = false;
        self.undo.record(&self.text, self.cursor, typing);
        self.text.insert_str(self.cursor, text);
        self.cursor = motion::ceil(&self.text, self.cursor + text.len());
        Ok(())
    }

    /// Delete whole clusters as one edit, without changing the yank buffer.
    fn erase(&mut self, start: usize, end: usize) {
        self.stop();
        if start == end {
            return;
        }
        self.free = false;
        self.undo.record(&self.text, self.cursor, false);
        self.text.replace_range(start..end, "");
        self.cursor = motion::ceil(&self.text, start);
    }

    /// Kill to the line end, or the newline itself when already at that end.
    fn kill_end(&self) -> usize {
        let end = self.end();
        if end == self.cursor {
            motion::after(&self.text, end)
        } else {
            end
        }
    }

    /// Keep a consecutive directional kill chain in order for one later yank.
    fn kill(&mut self, start: usize, end: usize, backward: bool) {
        if start == end {
            self.undo.separate();
            return;
        }
        let mut cut = self.text[start..end].to_owned();
        if self.killing {
            if backward {
                cut.push_str(&self.killed);
            } else {
                cut = format!("{}{cut}", self.killed);
            }
        }
        self.erase(start, end);
        self.killed = cut;
        self.killing = true;
    }

    /// Break a typing/kill run and any preferred vertical column.
    fn stop(&mut self) {
        self.undo.separate();
        self.killing = false;
        self.goal = None;
    }

    /// Move without editing; every target is a cluster boundary.
    fn focus(&mut self, at: usize) {
        self.stop();
        self.free = false;
        self.cursor = at;
    }

    /// The current logical line's beginning, matching the old prompt's Ctrl-A/Home.
    fn start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |at| at + 1)
    }

    /// The current logical line's end, matching the old prompt's Ctrl-E/End.
    fn end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |at| self.cursor + at)
    }

    /// Move a word by the old whitespace-based shell convention.
    fn move_word(&mut self, forward: bool) -> bool {
        let at = if forward {
            motion::word_forward(&self.text, self.cursor)
        } else {
            motion::word_back(&self.text, self.cursor)
        };
        self.focus(at);
        true
    }

    /// Undo or redo a whole edit while restoring its exact cluster caret.
    fn restore(&mut self, redo: bool) {
        self.stop();
        self.free = false;
        if let Some(state) = self.undo.restore(&self.text, self.cursor, redo) {
            self.text = state.text;
            self.cursor = state.cursor;
        }
    }

    /// Leave a replaced or sent prompt's local editing and scroll state behind.
    fn reset(&mut self) {
        self.stop();
        self.undo = Undo::default();
        self.scroll = 0;
        self.free = false;
        self.refused = None;
    }

    /// Keep a preferred display column across short rows; recall only at visual edges.
    fn vertical(&mut self, down: bool) {
        if !self.row(down) {
            self.recall(!down);
        }
    }

    /// Moves the caret a wrapped row, unless it is on the last that way.
    fn row(&mut self, down: bool) -> bool {
        let width = self
            .width
            .map_or(usize::MAX, |width| usize::from(width).max(1));
        let rows = layout::rows(&self.text, width);
        let position = layout::position(&rows, self.cursor, width);
        let goal = self.goal.unwrap_or(position.1);

        match layout::vertical(&rows, position.0, goal, down, width) {
            Some(at) => {
                self.focus(at);
                self.goal = Some(goal);
                true
            }
            None => false,
        }
    }

    /// Place the caret at the viewport-relative `(row, column)` of the last layout.
    pub fn click(&mut self, row: usize, column: usize) {
        let width = self
            .width
            .map_or(usize::MAX, |width| usize::from(width).max(1));
        let rows = layout::rows(&self.text, width);
        let target = self.scroll.saturating_add(row);
        let at = match target < rows.len() {
            true => layout::offset(&rows, target, column, width),
            false => self.text.len(),
        };

        self.focus(at);
    }

    /// Move what the draft shows a row without moving its caret: back
    /// towards the first row, or on towards the last. Says whether it
    /// moved. The caret may leave sight until it or the draft moves.
    pub fn scroll(&mut self, down: bool) -> bool {
        let most = self.rows.saturating_sub(self.height);
        let next = match down {
            true => self.scroll.saturating_add(1).min(most),
            false => self.scroll.saturating_sub(1),
        };
        if next == self.scroll {
            return false;
        }
        self.scroll = next;
        self.free = true;
        true
    }

    /// The wheel over a draft that shows only a part of itself: the caret
    /// goes `rows` up or down, and what shows follows it. False where the
    /// draft shows whole, and the wheel is for something else.
    pub fn wheel(&mut self, down: bool, rows: usize) -> bool {
        if self.rows <= self.height {
            return false;
        }

        for _ in 0..rows {
            if !self.row(down) {
                break;
            }
        }
        true
    }

    /// Return the saved draft after stepping through bounded, deduplicated sent prompts.
    fn recall(&mut self, older: bool) {
        let (at, len) = (self.history.cursor(), self.history.len());
        let next = if older && at > 0 {
            at - 1
        } else if !older && at < len {
            at + 1
        } else {
            return;
        };
        if at == len {
            self.draft = self.text.clone();
        }
        self.text = self
            .history
            .get(next)
            .map(|text| text.to_string())
            .unwrap_or_else(|| self.draft.clone());
        self.cursor = self.text.len();
        self.history.seek(next);
        self.reset();
    }
}
