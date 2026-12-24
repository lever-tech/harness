//! A bounded prompt, its grapheme caret, sent recall and local edit history.
mod layout;
mod motion;
mod undo;

use lh_core::{conversation::PROMPT_LIMIT, text::Texts};
use lh_front::Line;
use lh_front::keys::{Code, Key};
use lh_front::line::Style;
use lh_spell::Speller;
use std::{ops::Range, sync::Arc};
use undo::Undo;

pub(crate) const RECALL_BYTES: usize = 1024 * 1024;

/// What one of the draft's own chords does. A chord is a key the draft answers
/// itself, one the keymap leaves alone and no binding may take: a key pressed
/// with a modifier, or the named key its editor moves and erases with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chord {
    /// The start or the end of the line.
    Start,
    End,
    /// One character, either way.
    Before,
    After,
    /// One word, either way.
    WordBack,
    WordForward,
    /// The row above or below.
    Up,
    Down,
    /// One character, either way, gone.
    EraseBefore,
    EraseAfter,
    /// One word, either way, gone.
    EraseWordBack,
    EraseWordAfter,
    /// To the end of the line.
    Kill,
    /// What the last kill took, back.
    Yank,
    Undo,
    Redo,
    /// The line broken.
    Newline,
}

/// A key of the table below: a code with the one modifier its row is about,
/// which `Key::new` leaves clear.
const fn ctrl(code: Code) -> Key {
    Key {
        control: true,
        ..Key::new(code)
    }
}

const fn alt(code: Code) -> Key {
    Key {
        alt: true,
        ..Key::new(code)
    }
}

const fn shifted(key: Key) -> Key {
    Key { shift: true, ..key }
}

/// Every key the draft answers itself, and what each does there: the one list,
/// which `chord` reads for the editor, `kept` for a binding that would take a
/// key the editor uses, and help to say what the keys do.
///
/// A row is the key as a terminal names it, so a Ctrl letter is the lower one:
/// Ctrl+Shift+Z is its own row, and Ctrl+Shift+A is the row of Ctrl+A. Enter
/// and Tab are no rows: the table rules them, and a binding says so. Neither
/// is Ctrl+P, which is the palette's: the draft gives it up.
static CHORDS: &[(Key, Chord)] = &[
    (ctrl(Code::Char('a')), Chord::Start),
    (Key::new(Code::Home), Chord::Start),
    (ctrl(Code::Char('e')), Chord::End),
    (Key::new(Code::End), Chord::End),
    (ctrl(Code::Char('b')), Chord::Before),
    (Key::new(Code::Left), Chord::Before),
    (ctrl(Code::Char('f')), Chord::After),
    (Key::new(Code::Right), Chord::After),
    (Key::new(Code::Up), Chord::Up),
    (ctrl(Code::Char('n')), Chord::Down),
    (Key::new(Code::Down), Chord::Down),
    (ctrl(Code::Char('h')), Chord::EraseBefore),
    (Key::new(Code::Backspace), Chord::EraseBefore),
    (ctrl(Code::Char('d')), Chord::EraseAfter),
    (Key::new(Code::Delete), Chord::EraseAfter),
    (alt(Code::Char('b')), Chord::WordBack),
    (ctrl(Code::Left), Chord::WordBack),
    (alt(Code::Left), Chord::WordBack),
    (alt(Code::Char('f')), Chord::WordForward),
    (ctrl(Code::Right), Chord::WordForward),
    (alt(Code::Right), Chord::WordForward),
    (ctrl(Code::Char('w')), Chord::EraseWordBack),
    (alt(Code::Backspace), Chord::EraseWordBack),
    (alt(Code::Char('d')), Chord::EraseWordAfter),
    (ctrl(Code::Char('k')), Chord::Kill),
    (ctrl(Code::Char('y')), Chord::Yank),
    (ctrl(Code::Char('z')), Chord::Undo),
    (ctrl(Code::Char('_')), Chord::Undo),
    (shifted(ctrl(Code::Char('z'))), Chord::Redo),
    (alt(Code::Enter), Chord::Newline),
    (ctrl(Code::Char('j')), Chord::Newline),
];

/// The chord `key` is in the draft, where it is one: the table above, so that
/// the keymap cannot take a key the editor uses.
pub fn chord(key: &Key) -> Option<Chord> {
    let key = low(key.for_binding());
    // Shift says a capital letter more often than a key of its own: a key the
    // table has without it is the one the draft answers.
    let mut plain = key;
    plain.shift = false;

    found(&key).or_else(|| found(&plain))
}

/// Every key the draft answers itself, and what each does there, as the table
/// has them: what help lists, since no command reaches them.
pub fn chords() -> &'static [(Key, Chord)] {
    CHORDS
}

/// `key` as the table names it: a terminal says Ctrl with a letter by its
/// code, and the letter it names is the lower one, Shift or not.
fn low(mut key: Key) -> Key {
    if let (true, Code::Char(ch)) = (key.control, key.code) {
        key.code = Code::Char(ch.to_ascii_lowercase());
    }

    key
}

/// The chord the table has for `key`, which is spelled as a row is.
fn found(key: &Key) -> Option<Chord> {
    (CHORDS.iter())
        .find(|(row, _)| row == key)
        .map(|(_, chord)| *chord)
}

/// Why an atomic insertion was refused; the existing text and caret are unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    PromptLimit,
}

/// Where a prompt given back to the draft came to stand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Given {
    /// The draft was empty, and is the text now.
    Alone,
    /// The draft had text: the text follows it after a blank line, as one
    /// step of undo.
    After,
}

/// The visible prompt rows and a viewport-relative caret; zero geometry has no caret.
#[derive(Debug, PartialEq, Eq)]
pub struct Laid {
    pub lines: Vec<Line>,
    pub cursor: Option<(u16, u16)>,
    pub scroll: usize,
    pub total_rows: usize,
}

/// A pure editor. An unbound vertical key, the arrows and Ctrl+N, uses the
/// width of its most recent layout.
#[derive(Default)]
pub struct Composer {
    text: String,
    cursor: usize,
    history: Texts<Arc<str>, 128, RECALL_BYTES>,
    /// The draft a step into the prompts sent before displaced. That step begins
    /// at the draft's start, which is the caret Ctrl+Z brings it back to.
    draft: Option<String>,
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

    /// Where the caret is, in bytes from the beginning of the text.
    pub fn caret(&self) -> usize {
        self.cursor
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
        self.draft = None;
        self.reset();
        Ok(())
    }

    /// Take a whole prompt with its caret where it was left: what another
    /// connection saved, which the person goes on from.
    pub fn adopt(&mut self, text: String, caret: usize) -> Result<(), Refused> {
        self.set(text)?;
        self.cursor = motion::ceil(&self.text, caret.min(self.text.len()));
        Ok(())
    }

    /// Give a prompt back to the draft: in an empty one it is the draft, and
    /// where something is typed it follows a blank line as one step of undo.
    /// It is refused as a whole where the two together are over the limit.
    pub fn give(&mut self, text: &str) -> Result<Given, Refused> {
        let given = if self.text.trim().is_empty() {
            self.set(text.to_owned())?;
            Given::Alone
        } else {
            let joined = format!("{}\n\n{text}", self.text);

            self.replace(joined)?;
            Given::After
        };

        Ok(given)
    }

    /// Puts `head` above what is written, a blank line between, as one step
    /// of undo, with the caret left where it was in what the person wrote:
    /// the two texts are joined, and the person goes on from their own place
    /// in the lower of them.
    pub fn join(&mut self, head: &str) -> Result<(), Refused> {
        let at = self.cursor;
        let joined = format!("{head}\n\n{}", self.text);
        let caret = head.len() + 2 + at;

        self.replace(joined)?;
        self.cursor = motion::ceil(&self.text, caret.min(self.text.len()));

        Ok(())
    }

    /// Replace the whole prompt as one undo step, placing its caret at the end
    /// and ending recall. An unchanged text leaves undo and the caret alone.
    pub fn replace(&mut self, text: String) -> Result<(), Refused> {
        self.check(text.len())?;
        self.commit_recall();
        if text == self.text {
            return Ok(());
        }
        self.stop();
        self.free = false;
        self.undo.record(&self.text, self.cursor, false);
        self.text = text;
        self.cursor = self.text.len();
        Ok(())
    }

    /// What was sent before, the oldest first, in place of what was held.
    pub fn recalls(&mut self, texts: impl IntoIterator<Item = Arc<str>>) {
        self.commit_recall();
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
        self.commit_recall();

        if !text.is_empty() && self.history.last() != Some(&text) {
            self.history.push(text);
        }
    }

    /// Send the text whole, remembering it for recall.
    pub fn take(&mut self) -> String {
        let text = std::mem::take(&mut self.text);

        self.draft = None;
        self.remember_shared(Arc::from(text.as_str()));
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

        if let Some(chord) = chord(&key) {
            return self.chord(chord, &key);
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
            _ => return false,
        }
        true
    }

    /// Does what `chord` does, where the draft does it now: a line breaks only
    /// where it holds more than one, and a page turns only on a fresh press.
    fn chord(&mut self, chord: Chord, key: &Key) -> bool {
        match chord {
            Chord::Start => self.focus(self.start()),
            Chord::End => self.focus(self.end()),
            Chord::Before => self.focus(motion::before(&self.text, self.cursor)),
            Chord::After => self.focus(motion::after(&self.text, self.cursor)),
            Chord::WordBack => return self.move_word(false),
            Chord::WordForward => return self.move_word(true),
            Chord::Up => self.vertical(false, !key.repeat),
            Chord::Down => self.vertical(true, !key.repeat),
            Chord::EraseBefore => self.erase(motion::before(&self.text, self.cursor), self.cursor),
            Chord::EraseAfter => self.erase(self.cursor, motion::after(&self.text, self.cursor)),
            Chord::EraseWordBack => self.kill(
                motion::word_back(&self.text, self.cursor),
                self.cursor,
                true,
            ),
            Chord::EraseWordAfter => self.kill(
                self.cursor,
                motion::word_forward(&self.text, self.cursor),
                false,
            ),
            Chord::Kill => self.kill(self.cursor, self.kill_end(), false),
            Chord::Yank => {
                self.stop();
                let text = self.killed.clone();
                let _ = self.insert(&text, false);
            }
            // A terminal keeps Ctrl+Z to suspend: the byte above the letters,
            // Ctrl+_, is the undo it sends instead.
            Chord::Undo => self.restore(false),
            Chord::Redo => self.restore(true),
            Chord::Newline if self.single_line => return false,
            Chord::Newline => {
                self.stop();
                let _ = self.insert("\n", false);
            }
        }
        true
    }

    /// Puts `text` in place of `range` as one step of undo. The caret stays
    /// where it was in the text around it, and behind the new one where it
    /// stood in the old.
    pub fn put(&mut self, range: Range<usize>, text: &str) -> Result<(), Refused> {
        self.check(self.text.len() - range.len() + text.len())?;
        self.stop();
        self.free = false;
        self.commit_recall();
        self.undo.record(&self.text, self.cursor, false);

        let end = range.start + text.len();
        let caret = match self.cursor {
            before if before <= range.start => before,
            after => end + after.saturating_sub(range.end),
        };

        self.text.replace_range(range, text);
        self.cursor = motion::ceil(&self.text, caret);
        Ok(())
    }

    /// Lay out with the same wrapped rows used by vertical motion, keeping
    /// the caret visible unless the viewport itself was moved.
    pub fn lay(&mut self, width: u16, rows: u16) -> Laid {
        self.lay_checked(width, rows, None)
    }

    /// The same, with the misspelled words in sight marked.
    pub fn lay_checked(&mut self, width: u16, rows: u16, speller: Option<&mut Speller>) -> Laid {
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
        let shown: Vec<_> = (wrapped.into_iter())
            .skip(self.scroll)
            .take(height)
            .collect();
        let marked = match (speller, shown.first(), shown.last()) {
            (Some(speller), Some(first), Some(last)) => {
                let within = first.source().start..last.source().end;

                speller.misspelled(&self.text, within, Some(self.cursor))
            }
            _ => Vec::new(),
        };
        let lines = (shown.into_iter())
            .map(|row| row.marked(&marked, Style::Misspelled))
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
        self.commit_recall();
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
        self.commit_recall();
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

    /// End recall browsing, committing any displaced draft onto the undo stack.
    fn commit_recall(&mut self) {
        self.history.end();
        if let Some(draft) = self.draft.take()
            && draft != self.text
        {
            // The displaced draft stood at its start when recall took it.
            self.undo.record(&draft, 0, false);
        }
    }

    /// Undo or redo a whole edit while restoring its exact cluster caret.
    fn restore(&mut self, redo: bool) {
        self.stop();
        self.free = false;

        let mut restore_cursor = self.cursor;
        if let Some(draft) = self.draft.as_ref() {
            if draft != &self.text {
                if redo {
                    return;
                }
                if let Some(draft) = self.draft.take() {
                    self.history.end();
                    self.undo.replace_future(&self.text, self.cursor);
                    self.text = draft;
                    // Recall takes a draft from its start, and gives it back there.
                    self.cursor = 0;
                }
                return;
            }
            restore_cursor = 0;
        }

        if let Some(state) = self.undo.restore(&self.text, restore_cursor, redo) {
            self.history.end();
            self.draft = None;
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

    /// Keep a preferred display column across short rows. In the draft the outer
    /// row finishes the text, so only from its very end does a vertical key
    /// reach the prompts sent before, and only a fresh press does: a key held
    /// stops there rather than running through what was sent. Among those
    /// prompts it steps from one to the next, held or not.
    fn vertical(&mut self, down: bool, fresh: bool) {
        if self.row(down) {
            return;
        }

        if self.recalling() {
            self.recall(!down);
            return;
        }

        let edge = if down { self.text.len() } else { 0 };
        if self.cursor != edge {
            self.focus(edge);
            return;
        }

        if fresh {
            self.recall(!down);
        }
    }

    /// Whether a prompt sent before is what the draft holds, which the arrows
    /// walk rather than complete.
    fn recalling(&self) -> bool {
        self.history.cursor() < self.history.len()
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
            self.draft = Some(self.text.clone());
        }

        self.stop();
        if let Some(entry) = self.history.get(next) {
            self.text = entry.to_string();
        } else if let Some(draft) = self.draft.take() {
            self.text = draft;
        }
        // Stepping via Up/Down lands at the end so wrapped drafts keep visual
        // Arrow-Up navigation; Ctrl+Z restores the saved draft at its start.
        self.cursor = self.text.len();
        self.scroll = 0;
        self.free = false;
        self.refused = None;
        self.history.seek(next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn type_text(composer: &mut Composer, text: &str) {
        for ch in text.chars() {
            assert!(composer.key(Key::new(Code::Char(ch))));
        }
    }

    /// Step from the end of a one-row draft into the prompts sent before: the
    /// first press completes the draft and the second goes back.
    fn recall_up(composer: &mut Composer) {
        for _ in 0..2 {
            composer.key(Key::new(Code::Up));
        }
    }

    #[test]
    fn editing_a_recalled_prompt_ends_recall_so_down_preserves_edits() {
        let mut composer = Composer::new();
        composer.remember("first".into());
        composer.remember("second".into());
        type_text(&mut composer, "draft");

        recall_up(&mut composer);
        assert_eq!(composer.text(), "second");

        type_text(&mut composer, " edited");
        assert_eq!(composer.text(), "second edited");

        // Down must not overwrite the edited live draft with the old saved draft.
        composer.key(Key::new(Code::Down));
        assert_eq!(composer.text(), "second edited");

        // Backspace on a recalled prompt also detaches from recall history.
        recall_up(&mut composer);
        assert_eq!(composer.text(), "second");
        composer.key(Key::new(Code::Backspace));
        assert_eq!(composer.text(), "secon");
        composer.key(Key::new(Code::Down));
        assert_eq!(composer.text(), "secon");
    }

    #[test]
    fn recall_preserves_draft_undo_stack_across_up_and_down() {
        let mut composer = Composer::new();
        composer.remember("oldest".into());
        composer.remember("older".into());

        type_text(&mut composer, "hello");
        composer.key(Key::new(Code::Left));
        composer.key(Key::new(Code::Right));
        type_text(&mut composer, " world");
        assert_eq!(composer.text(), "hello world");

        // Browsing Up -> Up -> Down -> Down returns to the draft without
        // polluting the undo stack with intermediate recalled prompts.
        recall_up(&mut composer);
        assert_eq!(composer.text(), "older");
        composer.key(Key::new(Code::Up));
        assert_eq!(composer.text(), "oldest");
        composer.key(Key::new(Code::Down));
        assert_eq!(composer.text(), "older");
        composer.key(Key::new(Code::Down));
        assert_eq!(composer.text(), "hello world");

        // First undo reverts the draft's actual last edit (" world"), not "older".
        composer.key(Key::control('z'));
        assert_eq!(composer.text(), "hello");
        composer.key(Key {
            shift: true,
            ..Key::control('z')
        });
        assert_eq!(composer.text(), "hello world");

        // Accidental Up × 3 followed by Ctrl+Z jumps straight back to the draft
        // in one step, and a second Ctrl+Z undoes the draft's last edit.
        for _ in 0..3 {
            composer.key(Key::new(Code::Up));
        }
        assert_eq!(composer.text(), "oldest");

        composer.key(Key::control('z'));
        assert_eq!(composer.text(), "hello world");

        composer.key(Key::control('z'));
        assert_eq!(composer.text(), "hello");

        // Redo steps back forward through the draft and recalled prompt.
        composer.key(Key {
            shift: true,
            ..Key::control('z')
        });
        assert_eq!(composer.text(), "hello world");
        composer.key(Key {
            shift: true,
            ..Key::control('z')
        });
        assert_eq!(composer.text(), "oldest");
    }

    #[test]
    fn alt_enter_inserts_newline_only_in_multiline_mode() {
        let mut multi = Composer::new();
        type_text(&mut multi, "a");
        assert!(multi.key(Key {
            alt: true,
            ..Key::new(Code::Enter)
        }));
        type_text(&mut multi, "b");
        assert_eq!(multi.text(), "a\nb");

        let mut single = Composer::single_line();
        type_text(&mut single, "a");
        assert!(!single.key(Key {
            alt: true,
            ..Key::new(Code::Enter)
        }));
        assert_eq!(single.text(), "a");
    }

    #[test]
    fn click_positions_caret_across_multiline_wrapped_utf8_and_scrolled_rows() {
        // Multiline + wide UTF-8 characters.
        let mut composer = Composer::new();
        composer.set("hello 世界\nsecond line".into()).unwrap();
        let laid = composer.lay(20, 4);
        assert_eq!(laid.total_rows, 2);

        // Click on the second wide character `界` (col 8..10) on row 0.
        composer.click(0, 8);
        assert_eq!(composer.cursor, "hello 世".len());

        // Clicking the right half of `世` (col 7) stays at `世`'s cluster seam.
        composer.click(0, 7);
        assert_eq!(composer.cursor, "hello ".len());

        // Click past the end of row 0 lands at the end of row 0 (before `\n`).
        composer.click(0, 18);
        assert_eq!(composer.cursor, "hello 世界".len());

        // Click inside row 1.
        composer.click(1, 3);
        assert_eq!(composer.cursor, "hello 世界\nsec".len());

        // Wrapped rows at narrow width.
        let mut wrapped = Composer::new();
        wrapped.set("alpha beta gamma".into()).unwrap();
        let laid = wrapped.lay(10, 4);
        assert_eq!(laid.total_rows, 2);
        wrapped.click(1, 2);
        assert_eq!(wrapped.cursor, "alpha beta ga".len());

        // Scrolled viewport maps viewport row through `scroll`.
        let mut scrolled = Composer::new();
        scrolled.set("r0\nr1\nr2\nr3\nr4".into()).unwrap();
        let laid = scrolled.lay(10, 2);
        assert_eq!(laid.scroll, 3);
        scrolled.click(0, 1);
        assert_eq!(scrolled.cursor, "r0\nr1\nr2\nr".len());

        // Empty composer click stays at byte 0 without panicking.
        let mut empty = Composer::new();
        let _ = empty.lay(20, 4);
        empty.click(0, 5);
        assert_eq!(empty.cursor, 0);

        // Tabs expand to 4-column stops; clicking after a tab lands past `\t`.
        let mut tabbed = Composer::new();
        tabbed.set("\tabc".into()).unwrap();
        let _ = tabbed.lay(20, 4);
        tabbed.click(0, 5);
        assert_eq!(tabbed.cursor, "\ta".len());

        // Free-scrolled composer (`scroll()` sets `free == true`) maps clicks through its scroll offset.
        let mut free_scrolled = Composer::new();
        free_scrolled.set("r0\nr1\nr2\nr3\nr4".into()).unwrap();
        let _ = free_scrolled.lay(10, 2);
        assert!(free_scrolled.scroll(false));
        assert!(free_scrolled.scroll(false));
        assert!(free_scrolled.free);
        let laid = free_scrolled.lay(10, 2);
        assert_eq!(laid.scroll, 1);
        free_scrolled.click(0, 1);
        assert!(!free_scrolled.free);
        assert_eq!(free_scrolled.cursor, "r0\nr".len());
    }

    #[test]
    fn recall_up_down_preserves_redo_capacity_and_caret() {
        let mut composer = Composer::new();
        composer.remember("older".into());

        // Fill undo past to capacity, then undo once so redo stack is non-empty.
        for i in 0..130 {
            type_text(&mut composer, "a");
            if i % 2 == 0 {
                composer.key(Key::new(Code::Left));
                composer.key(Key::new(Code::Right));
            }
        }
        let full = composer.text().to_owned();
        composer.key(Key::control('z'));
        let undone = composer.text().to_owned();
        assert_ne!(undone, full);

        // Pure Up -> Down keeps the redo stack intact without evicting undo history.
        recall_up(&mut composer);
        assert_eq!(composer.text(), "older");
        // Redo while showing a different recalled prompt is a no-op and keeps recall alive.
        composer.key(Key {
            shift: true,
            ..Key::control('z')
        });
        assert_eq!(composer.text(), "older");

        composer.key(Key::new(Code::Down));
        assert_eq!(composer.text(), undone);
        composer.key(Key {
            shift: true,
            ..Key::control('z')
        });
        assert_eq!(composer.text(), full);

        // Up completes the draft before it looks back, so Ctrl+Z brings the
        // text back with the caret the person stepped to: its start.
        composer.key(Key::new(Code::Left));
        composer.key(Key::new(Code::Left));
        recall_up(&mut composer);
        assert_eq!(composer.text(), "older");
        composer.key(Key::control('z'));
        assert_eq!(composer.text(), full);
        composer.key(Key::new(Code::Char('X')));
        assert_eq!(composer.text(), format!("X{full}"));
    }

    #[test]
    fn recall_ctrl_z_skips_no_op_when_intermediate_entry_equals_draft() {
        let mut composer = Composer::new();
        composer.remember("oldest".into());
        composer.remember("same".into());

        type_text(&mut composer, "before");
        composer.clear();
        type_text(&mut composer, "same");

        recall_up(&mut composer);
        assert_eq!(composer.text(), "same");
        composer.key(Key::new(Code::Up));
        assert_eq!(composer.text(), "oldest");
        composer.key(Key::new(Code::Down));
        assert_eq!(composer.text(), "same");

        // Ctrl+Z must undo to "" (from clear) rather than no-oping "same" -> "same".
        composer.key(Key::control('z'));
        assert_eq!(composer.text(), "");
        composer.key(Key::control('z'));
        assert_eq!(composer.text(), "before");
    }

    #[test]
    fn replace_with_unchanged_recalled_text_ends_recall() {
        let mut composer = Composer::new();
        composer.remember("older".into());
        type_text(&mut composer, "wip");

        recall_up(&mut composer);
        assert_eq!(composer.text(), "older");

        composer.replace("older".into()).unwrap();
        composer.key(Key::new(Code::Down));
        assert_eq!(composer.text(), "older");

        // The displaced draft remains recoverable via Ctrl+Z.
        composer.key(Key::control('z'));
        assert_eq!(composer.text(), "wip");
    }

    #[test]
    fn recall_undo_on_equal_entry_keeps_recall_and_undoes_the_draft() {
        // Empty undo stack: Ctrl+Z on an equal recalled entry is a no-op and must not break recall.
        let mut empty_undo = Composer::new();
        empty_undo.remember("oldest".into());
        empty_undo.remember("same".into());
        empty_undo.set("same".into()).unwrap();

        recall_up(&mut empty_undo);
        assert_eq!(empty_undo.text(), "same");
        empty_undo.key(Key::control('z'));
        assert_eq!(empty_undo.text(), "same");
        empty_undo.key(Key::new(Code::Up));
        assert_eq!(empty_undo.text(), "oldest");

        // Non-empty undo stack with a caret away from the draft's start: the step
        // back completes the draft first, and Ctrl+Z then Ctrl+Shift+Z restores
        // the draft and undoes it from where the person stands.
        let mut mid = Composer::new();
        mid.remember("same".into());
        type_text(&mut mid, "before");
        mid.clear();
        type_text(&mut mid, "same");
        mid.key(Key::new(Code::Left));
        mid.key(Key::new(Code::Left));
        // Caret is at "sa|me".
        recall_up(&mut mid);
        assert_eq!(mid.text(), "same");
        mid.key(Key::control('z'));
        assert_eq!(mid.text(), "");
        mid.key(Key {
            shift: true,
            ..Key::control('z')
        });
        assert_eq!(mid.text(), "same");
        mid.key(Key::new(Code::Char('X')));
        assert_eq!(mid.text(), "Xsame");
    }
}
