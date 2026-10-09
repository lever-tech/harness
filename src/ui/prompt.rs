//! The prompt: one text buffer, a cursor, the prompts sent before, and the
//! changes Ctrl-Z takes back. Real editing is `$EDITOR`'s job. Positions are
//! byte offsets on character boundaries.
use super::input::{Code, Key};
use crate::{
    error::{Error, Result},
    text::Texts,
};

/// The prompt is sent whole, so it is bounded like a sent one.
pub const INPUT_LIMIT: usize = crate::conversation::PROMPT_LIMIT;
const HISTORY_LIMIT: usize = 1024 * 1024;
/// Steps undo keeps, and the text they remember; the oldest go first. The
/// newest step stays even when alone it is past the byte budget.
const UNDO_STEPS: usize = 128;
const UNDO_BYTES: usize = 1024 * 1024;

/// Keep multiline text, never terminal escape sequences.
pub fn clean(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

/// What an edit continues: consecutive keys of the same kind become one
/// undo step.
#[derive(Clone, Copy, PartialEq)]
enum Run {
    /// Typed characters, each at the cursor the last one left.
    Typing,
    /// Backspace and Delete, joining where their deletions meet.
    Erasing,
}

/// The text and cursor at a step: before it for Ctrl-Z, after it for
/// Ctrl-Shift-Z.
#[derive(Default)]
struct Snap {
    text: String,
    cursor: usize,
}
impl AsRef<str> for Snap {
    fn as_ref(&self) -> &str {
        &self.text
    }
}

#[derive(Default)]
pub struct Prompt {
    pub text: String,
    pub cursor: usize,
    /// The text before each step, then after each step taken back; an edit
    /// forgets those.
    steps: Texts<Snap, UNDO_STEPS, UNDO_BYTES>,
    /// The run the last change belongs to, so the next one can join it.
    run: Option<Run>,
    /// The prompts sent before, and the one shown while stepping through
    /// them; the end is the draft.
    history: Texts<String, { usize::MAX }, HISTORY_LIMIT>,
    /// The text typed before stepping.
    draft: String,
}
impl Prompt {
    /// Replace the whole text as one step: an `$EDITOR` result, a recalled
    /// prompt, or text returned to the prompt. The cursor goes to the end,
    /// and stepping through sent prompts is forgotten. Unlike typing, a
    /// recalled prompt keeps whatever length it was sent with.
    pub fn set(&mut self, text: String) {
        if text == self.text {
            self.focus(text.len());
        } else {
            self.apply(0, self.text.len(), &text, None);
        }
        self.history.end();
    }
    /// Empty the prompt as one step, so a stray Ctrl-C can be taken back.
    pub fn clear(&mut self) {
        self.set(String::new());
    }
    /// The prompt was sent: it is empty, and nothing is left to take back,
    /// so text the model has seen never returns.
    pub fn sent(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.steps = Texts::default();
        self.run = None;
        self.history.end();
        self.draft = String::new();
    }
    /// Show `text`. A draft here moves to the sent prompts.
    pub fn replace(&mut self, text: String) {
        if !self.text.trim().is_empty() {
            self.remember(&self.text.clone());
        }
        self.set(text);
    }
    /// Insert `text` at the cursor as one step: a paste, or a snippet word
    /// that was all there was. Fails at the prompt's limit.
    pub fn insert(&mut self, text: &str) -> Result<()> {
        let text = clean(text);
        let at = self.cursor;
        self.edit(at, at, &text, None)
    }
    /// Replace `start..end` with `text` as one step: Tab's snippet. The
    /// cursor goes after it. Fails at the prompt's limit.
    pub fn splice(&mut self, start: usize, end: usize, text: &str) -> Result<()> {
        let text = clean(text);
        self.edit(start, end, &text, None)
    }
    /// Take back the last change, text and cursor. Nothing to take back is
    /// quiet, like the other editing keys.
    pub fn undo(&mut self) {
        self.step(false);
    }
    /// Put back what was taken back, if anything.
    pub fn redo(&mut self) {
        self.step(true);
    }
    /// Trade the text and cursor for the step before or after them.
    fn step(&mut self, forward: bool) {
        let text = std::mem::take(&mut self.text);
        let mut snap = Snap {
            text,
            cursor: self.cursor,
        };
        match forward {
            true => self.steps.forward(&mut snap),
            false => self.steps.back(&mut snap),
        };
        (self.text, self.cursor) = (snap.text, snap.cursor);
        self.run = None;
        self.history.end();
        self.invariants();
    }
    /// One typed character, joining the run of typing before it.
    fn type_text(&mut self, text: &str) -> Result<()> {
        let at = self.cursor;
        self.edit(at, at, text, Some(Run::Typing))
    }
    /// Backspace and Delete: one deletion, joining a run of them.
    fn erase(&mut self, start: usize, end: usize) {
        // Erasing never passes the limit.
        let _ = self.edit(start, end, "", Some(Run::Erasing));
    }
    /// Ctrl-W and Ctrl-U: a step of their own.
    fn delete(&mut self, start: usize, end: usize) {
        // Erasing never passes the limit.
        let _ = self.edit(start, end, "", None);
    }
    /// Replace `start..end` with `text` as one change, remembered for undo;
    /// `run` joins the step before when the same kind of edit continues.
    /// Fails past the prompt's limit, having changed nothing.
    fn edit(&mut self, start: usize, end: usize, text: &str, run: Option<Run>) -> Result<()> {
        if text.is_empty() && start == end {
            return Ok(());
        }
        let after = self.text.len() + text.len() - (end - start);
        // A change that does not grow the text is taken even when the prompt
        // is past its limit: a recalled prompt keeps the length it was sent
        // with, and must stay editable. One that grows it must fit.
        if after > INPUT_LIMIT && after >= self.text.len() {
            return Err(Error::new("InputLimit"));
        }
        self.apply(start, end, text, run);
        Ok(())
    }
    /// The change itself; the caller holds the prompt's limit. A change that
    /// starts a step remembers the text before it and forgets what was taken
    /// back; one that continues the run before it is part of that step.
    fn apply(&mut self, start: usize, end: usize, text: &str, run: Option<Run>) {
        if run.is_none() || run != self.run {
            self.steps.push(Snap {
                text: self.text.clone(),
                cursor: self.cursor,
            });
        }
        self.text.replace_range(start..end, text);
        self.cursor = start + text.len();
        self.run = run;
        self.invariants();
    }
    /// Move the cursor without changing the text. Moving ends a run, so one
    /// undo takes back the typing on one side of it.
    fn focus(&mut self, at: usize) {
        self.cursor = at;
        self.run = None;
        self.invariants();
    }
    /// What every change keeps true, checked in debug builds.
    fn invariants(&self) {
        debug_assert!(self.text.is_char_boundary(self.cursor));
    }

    /// One editing key. Enter here is a newline, as is Ctrl-J; sending is
    /// the caller's.
    pub fn key(&mut self, key: Key) -> Result<()> {
        let (control, alt) = (key.control, key.alt);
        let at = self.cursor;
        match key.code {
            Code::Enter => return self.type_text("\n"),
            Code::Char('j') if control => return self.type_text("\n"),
            Code::Tab => return self.type_text("\t"),
            Code::Char('z') if control && key.shift => self.redo(),
            // A terminal may fold the shift into the letter: the shifted
            // codepoint with control is Ctrl-Shift-Z.
            Code::Char('Z') if control => self.redo(),
            Code::Char('z') if control => self.undo(),
            Code::Char('w') if control => self.delete(self.word_back(at), at),
            Code::Char('u') if control => self.delete(self.start(at), at),
            Code::Char('a') if control => self.focus(self.start(at)),
            Code::Char('e') if control => self.focus(self.end(at)),
            Code::Char(ch) if !control && !alt => {
                return self.type_text(ch.encode_utf8(&mut [0; 4]));
            }
            Code::Backspace => self.erase(self.before(at), at),
            Code::Delete => self.erase(at, self.after(at)),
            Code::Left => self.focus(self.before(at)),
            Code::Right => self.focus(self.after(at)),
            Code::Home => self.focus(self.start(at)),
            Code::End => self.focus(self.end(at)),
            Code::Up | Code::Down => {
                let down = key.code == Code::Down;
                match self.vertical(at, down) {
                    Some(at) => self.focus(at),
                    None => self.recall(!down),
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn before(&self, at: usize) -> usize {
        self.text[..at]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i)
    }
    fn after(&self, at: usize) -> usize {
        at + self.text[at..].chars().next().map_or(0, char::len_utf8)
    }
    fn start(&self, at: usize) -> usize {
        self.text[..at].rfind('\n').map_or(0, |i| i + 1)
    }
    fn end(&self, at: usize) -> usize {
        self.text[at..]
            .find('\n')
            .map_or(self.text.len(), |i| at + i)
    }
    /// Back over blanks, then over one word: the shell's Ctrl-W.
    fn word_back(&self, at: usize) -> usize {
        let text = self.text[..at].trim_end();
        text.trim_end_matches(|c: char| !c.is_whitespace()).len()
    }
    /// The same column on the line below or above, if there is one.
    fn vertical(&self, at: usize, down: bool) -> Option<usize> {
        let column = self.text[self.start(at)..at].chars().count();
        let start = if down {
            let end = self.end(at);
            (end < self.text.len()).then_some(end + 1)?
        } else {
            let start = self.start(at);
            self.start(start.checked_sub(1)?)
        };
        let line = &self.text[start..self.end(start)];
        Some(
            start
                + line
                    .char_indices()
                    .nth(column)
                    .map_or(line.len(), |(i, _)| i),
        )
    }

    /// Keep a sent prompt for Up and Down, within HISTORY_LIMIT bytes.
    pub fn remember(&mut self, text: &str) {
        if text.is_empty()
            || text.len() > HISTORY_LIMIT
            || self.history.last().is_some_and(|last| last == text)
        {
            return;
        }
        self.history.end();
        self.history.push(text.to_owned());
    }
    /// Show the sent prompt before or after the one shown; past the newest
    /// is the draft.
    fn recall(&mut self, older: bool) {
        let (at, len) = (self.history.cursor(), self.history.len());
        let next = match older {
            true if len > 0 => at.saturating_sub(1),
            false if at < len => at + 1,
            _ => return,
        };
        // The first step keeps the typed text for Down; the step itself
        // remembers it, so undo returns to it as well.
        if at == len {
            self.draft = self.text.clone();
        }
        let text = match self.history.get(next) {
            Some(text) => text.clone(),
            None => std::mem::take(&mut self.draft),
        };
        self.set(text);
        self.history.seek(next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{Rng, fuzz};
    use std::{
        collections::HashSet,
        hash::{BuildHasher, RandomState},
    };

    fn at(text: &str) -> Prompt {
        Prompt {
            cursor: text.find('|').unwrap(),
            text: text.replacen('|', "", 1),
            ..Prompt::default()
        }
    }
    fn type_text(prompt: &mut Prompt, text: &str) {
        for ch in text.chars() {
            prompt.key(Key::new(Code::Char(ch))).unwrap();
        }
    }
    fn press(prompt: &mut Prompt, code: Code) {
        prompt.key(Key::new(code)).unwrap();
    }
    fn control(prompt: &mut Prompt, ch: char) {
        prompt
            .key(Key {
                control: true,
                ..Key::new(Code::Char(ch))
            })
            .unwrap();
    }

    #[test]
    fn moves_by_character_word_and_line() {
        let prompt = at("éé ü|");
        assert_eq!(prompt.before(prompt.cursor), 5);
        assert_eq!(prompt.after(5), 7);
        assert_eq!(at("one  two.th|").word_back(11), 5);
        assert_eq!(at("one  |").word_back(5), 0);
        assert_eq!(at("a\nb |").word_back(4), 2);
        let prompt = at("ab\nc|\ndéf");
        assert_eq!(prompt.vertical(prompt.cursor, false), Some(1));
        assert_eq!(prompt.vertical(prompt.cursor, true), Some(6));
        assert_eq!(prompt.vertical(1, false), None);
        assert_eq!(prompt.vertical(8, true), None);
        assert_eq!((prompt.start(4), prompt.end(4)), (3, 4));
    }

    #[test]
    fn input_is_clean_and_bounded() {
        let mut prompt = at("|");
        prompt.insert("a\r\nb\x1b[2J\tc").unwrap();
        assert_eq!(prompt.text, "a\nb[2J\tc");
        prompt.set("x".repeat(INPUT_LIMIT - 1));
        assert_eq!(prompt.insert("yy").unwrap_err().name(), "InputLimit");
        prompt.insert("y").unwrap();
        assert_eq!(prompt.text.len(), INPUT_LIMIT);
        prompt.delete(1, INPUT_LIMIT);
        assert_eq!((prompt.text.as_str(), prompt.cursor), ("x", 1));
    }

    #[test]
    fn history_is_bounded() {
        let mut prompt = Prompt::default();
        let big = "x".repeat(HISTORY_LIMIT / 3);
        for n in 0..5 {
            prompt.remember(&format!("{n}{big}"));
        }
        assert_eq!(prompt.history.len(), 2);
        assert!(prompt.history.get(0).unwrap().starts_with('3'));
        prompt.remember(&"y".repeat(HISTORY_LIMIT + 1));
        assert_eq!(prompt.history.len(), 2);
    }

    #[test]
    fn one_undo_takes_back_a_run_of_typing_or_erasing() {
        let mut prompt = Prompt::default();
        type_text(&mut prompt, "abc");
        press(&mut prompt, Code::Backspace);
        press(&mut prompt, Code::Backspace);
        assert_eq!((prompt.text.as_str(), prompt.cursor), ("a", 1));
        prompt.undo();
        assert_eq!(
            (prompt.text.as_str(), prompt.cursor),
            ("abc", 3),
            "the erasing run"
        );
        prompt.undo();
        assert_eq!(prompt.text, "", "the typing run");
        prompt.redo();
        prompt.redo();
        assert_eq!((prompt.text.as_str(), prompt.cursor), ("a", 1));
    }

    #[test]
    fn moving_the_cursor_ends_the_run() {
        let mut prompt = Prompt::default();
        type_text(&mut prompt, "ab");
        press(&mut prompt, Code::Left);
        type_text(&mut prompt, "x");
        assert_eq!((prompt.text.as_str(), prompt.cursor), ("axb", 2));
        prompt.undo();
        assert_eq!((prompt.text.as_str(), prompt.cursor), ("ab", 1));
        prompt.undo();
        assert_eq!(prompt.text, "", "both sides of the move are whole steps");
    }

    #[test]
    fn ctrl_a_and_ctrl_e_move_to_the_lines_ends() {
        let mut prompt = at("one\ntw|o\nthree");
        control(&mut prompt, 'a');
        assert_eq!(prompt.cursor, 4, "Ctrl-A goes to the line's start");
        control(&mut prompt, 'e');
        assert_eq!(prompt.cursor, 7, "Ctrl-E goes to its end, not the text's");
        type_text(&mut prompt, "X");
        control(&mut prompt, 'a');
        assert_eq!(prompt.cursor, 4, "Ctrl-A on the changed line");
        control(&mut prompt, 'e');
        assert_eq!(prompt.cursor, 8, "Ctrl-E after the inserted character");
        // Down puts the cursor on the last line; its end is the text's end.
        press(&mut prompt, Code::Down);
        control(&mut prompt, 'e');
        assert_eq!(
            (prompt.text.as_str(), prompt.cursor),
            ("one\ntwoX\nthree", 14)
        );
        control(&mut prompt, 'a');
        assert_eq!(prompt.cursor, 9, "Ctrl-A on the last line");
        // A move is a cursor step, so it never becomes an undo step.
        prompt.undo();
        assert_eq!(prompt.text, "one\ntwo\nthree");
        prompt.undo();
        assert_eq!(
            prompt.text, "one\ntwo\nthree",
            "a move alone undoes nothing"
        );
    }

    #[test]
    fn delete_erases_forward_as_its_own_run() {
        let mut prompt = at("abcd|");
        press(&mut prompt, Code::Home);
        press(&mut prompt, Code::Delete);
        press(&mut prompt, Code::Delete);
        assert_eq!((prompt.text.as_str(), prompt.cursor), ("cd", 0));
        prompt.undo();
        assert_eq!((prompt.text.as_str(), prompt.cursor), ("abcd", 0));
    }

    #[test]
    fn a_long_run_of_erasing_is_one_step_and_comes_back_in_order() {
        let mut prompt = Prompt::default();
        prompt.set("x".repeat(9000));
        for _ in 0..9000 {
            press(&mut prompt, Code::Backspace);
        }
        assert_eq!(prompt.text, "");
        prompt.undo();
        assert_eq!(
            prompt.text,
            "x".repeat(9000),
            "the whole erasing run is one step"
        );
        prompt.redo();
        assert_eq!(prompt.text, "");
        prompt.undo();
        prompt.undo();
        assert_eq!(prompt.text, "", "then the set before it");
    }

    #[test]
    fn ctrl_w_and_ctrl_u_are_steps_of_their_own() {
        let mut prompt = Prompt::default();
        type_text(&mut prompt, "one two.three  ");
        control(&mut prompt, 'w');
        assert_eq!(prompt.text, "one ");
        control(&mut prompt, 'u');
        assert_eq!(prompt.text, "");
        prompt.undo();
        assert_eq!(prompt.text, "one ");
        prompt.undo();
        assert_eq!(prompt.text, "one two.three  ");
        prompt.undo();
        assert_eq!(prompt.text, "", "the typing before them is its own step");
    }

    #[test]
    fn a_snippet_is_one_step_and_settles_the_cursor() {
        let mut prompt = at("please $review.m|");
        let end = prompt.cursor;
        prompt.splice(7, end, "review it").unwrap();
        assert_eq!(
            (prompt.text.as_str(), prompt.cursor),
            ("please review it", 16)
        );
        prompt.undo();
        assert_eq!(
            (prompt.text.as_str(), prompt.cursor),
            ("please $review.m", 16)
        );
        // Whole text set at once is one step too.
        prompt.set("draft".into());
        assert_eq!((prompt.text.as_str(), prompt.cursor), ("draft", 5));
        prompt.undo();
        assert_eq!(prompt.text, "please $review.m");
        prompt
            .splice(0, 7, &"x".repeat(INPUT_LIMIT + 1))
            .unwrap_err();
        assert_eq!(prompt.text, "please $review.m", "a failed splice keeps it");
    }

    #[test]
    fn a_new_change_forgets_what_was_taken_back() {
        let mut prompt = Prompt::default();
        type_text(&mut prompt, "one");
        prompt.undo();
        assert_eq!(prompt.text, "");
        type_text(&mut prompt, "two");
        prompt.redo();
        assert_eq!(prompt.text, "two", "nothing to redo");
        prompt.undo();
        assert_eq!(prompt.text, "");
    }

    #[test]
    fn undo_is_quiet_when_there_is_nothing_to_take_back() {
        let mut prompt = Prompt::default();
        prompt.undo();
        prompt.redo();
        assert_eq!(prompt.text, "");
        // A key that changes nothing is not a step.
        press(&mut prompt, Code::Backspace);
        press(&mut prompt, Code::Delete);
        control(&mut prompt, 'u');
        control(&mut prompt, 'w');
        assert_eq!(prompt.steps.len(), 0);
    }

    #[test]
    fn undo_is_bounded_and_keeps_the_newest_steps() {
        let mut prompt = Prompt::default();
        for _ in 0..UNDO_STEPS + 10 {
            prompt.insert("x").unwrap();
        }
        assert_eq!(prompt.steps.len(), UNDO_STEPS);
        for _ in 0..UNDO_STEPS {
            prompt.undo();
        }
        assert_eq!(prompt.text, "x".repeat(10));
        prompt.undo();
        assert_eq!(prompt.text, "x".repeat(10), "the oldest steps are gone");

        // The byte budget forgets the oldest text first: it holds four
        // full prompts.
        let mut prompt = Prompt::default();
        let full = |ch: &str| ch.repeat(INPUT_LIMIT);
        for ch in ["a", "b", "c", "d", "e", "f"] {
            prompt.set(full(ch));
        }
        assert_eq!(prompt.steps.len(), 4, "the empty text and a are gone");
        for ch in ["e", "d", "c", "b", "b"] {
            prompt.undo();
            assert_eq!(prompt.text, full(ch));
        }
        for ch in ["c", "d", "e", "f", "f"] {
            prompt.redo();
            assert_eq!(prompt.text, full(ch), "redo is whole");
        }
    }

    #[test]
    fn a_recalled_prompt_past_the_limit_stays_editable() {
        let mut prompt = Prompt::default();
        prompt.set("x".repeat(INPUT_LIMIT * 2));
        press(&mut prompt, Code::Backspace);
        assert_eq!(prompt.text.len(), INPUT_LIMIT * 2 - 1);
        assert_eq!(
            prompt.insert("y").unwrap_err().name(),
            "InputLimit",
            "it cannot grow further"
        );
        control(&mut prompt, 'u');
        assert_eq!(prompt.text, "", "and one step clears it");
        prompt.undo();
        assert_eq!(prompt.text.len(), INPUT_LIMIT * 2 - 1);
    }

    #[test]
    fn a_sent_prompt_is_not_taken_back() {
        let mut prompt = Prompt::default();
        type_text(&mut prompt, "hello");
        prompt.sent();
        assert_eq!(prompt.text, "");
        prompt.undo();
        assert_eq!(prompt.text, "", "text the model has seen never returns");
    }

    #[test]
    fn recall_is_a_step_that_returns_the_draft() {
        let mut prompt = Prompt::default();
        prompt.remember("sent");
        type_text(&mut prompt, "draft");
        press(&mut prompt, Code::Up);
        assert_eq!(prompt.text, "sent");
        prompt.undo();
        assert_eq!((prompt.text.as_str(), prompt.cursor), ("draft", 5));
        prompt.redo();
        assert_eq!(prompt.text, "sent");
        // Stepping past the newest sent prompt still returns the draft.
        let mut prompt = Prompt::default();
        prompt.remember("sent");
        type_text(&mut prompt, "draft");
        press(&mut prompt, Code::Up);
        assert_eq!(prompt.text, "sent");
        press(&mut prompt, Code::Down);
        assert_eq!(prompt.text, "draft");
    }

    /// The text and cursor as characters: what the plain keys must do.
    struct Model {
        chars: Vec<char>,
        cursor: usize,
    }
    impl Model {
        fn of(prompt: &Prompt) -> Self {
            Self {
                chars: prompt.text.chars().collect(),
                cursor: prompt.text[..prompt.cursor].chars().count(),
            }
        }
        fn line_start(&self) -> usize {
            let before = self.chars[..self.cursor].iter().rposition(|&c| c == '\n');
            before.map_or(0, |i| i + 1)
        }
        fn line_end(&self) -> usize {
            let after = self.chars[self.cursor..].iter().position(|&c| c == '\n');
            after.map_or(self.chars.len(), |i| self.cursor + i)
        }
        fn word_start(&self) -> usize {
            let mut at = self.cursor;
            while at > 0 && self.chars[at - 1].is_whitespace() {
                at -= 1;
            }
            while at > 0 && !self.chars[at - 1].is_whitespace() {
                at -= 1;
            }
            at
        }
        fn remove(&mut self, start: usize, end: usize) {
            self.chars.drain(start..end);
            self.cursor = start;
        }
        fn insert(&mut self, text: &str) {
            let chars: Vec<char> = text.chars().collect();
            let at = self.cursor;
            self.cursor += chars.len();
            self.chars.splice(at..at, chars);
        }
    }
    fn text(rng: &mut Rng) -> String {
        let parts = ["a", " ", "é", "😀", "\n", "\t", "\r\n", "\x1b[A", "word "];
        (0..rng.below(6)).map(|_| *rng.pick(&parts)).collect()
    }
    /// A random boundary in `prompt`.
    fn boundary(rng: &mut Rng, prompt: &Prompt) -> usize {
        let mut at = rng.below(prompt.text.len() + 1);
        while !prompt.text.is_char_boundary(at) {
            at -= 1;
        }
        at
    }
    /// The list checks its own bytes and bounds in debug builds.
    fn check(prompt: &Prompt) {
        assert!(prompt.text.is_char_boundary(prompt.cursor));
        assert!(prompt.steps.len() <= UNDO_STEPS);
    }

    /// Random keys and edits do what plain editing means, keep the undo
    /// accounts, and undo only ever returns to text the prompt held.
    #[test]
    fn random_edits_match_a_model_and_undo_back() {
        fuzz(300, |rng| {
            let mut prompt = Prompt::default();
            // The texts since the last send, hashed: undo may return to any.
            let state = RandomState::new();
            let hash = |text: &str| state.hash_one(text);
            let mut seen = HashSet::from([hash("")]);
            let mut large = false;
            for _ in 0..rng.below(80) {
                let mut model = Model::of(&prompt);
                let (len, chars) = (model.chars.len(), model.cursor);
                let mut modeled = true;
                let key = |prompt: &mut Prompt, code, control, shift| {
                    let key = Key {
                        control,
                        shift,
                        ..Key::new(code)
                    };
                    // Only typing can fail, and only past the limit.
                    let typed = match code {
                        Code::Char(ch) if !control => ch.len_utf8(),
                        Code::Enter | Code::Tab => 1,
                        _ => 0,
                    };
                    let fits = prompt.text.len() + typed <= INPUT_LIMIT;
                    assert_eq!(prompt.key(key).is_ok(), fits);
                    fits
                };
                let op = rng.below(24);
                match op {
                    0..=5 => {
                        let ch = *rng.pick(&['a', ' ', 'é', '😀', 'Z']);
                        if key(&mut prompt, Code::Char(ch), false, false) {
                            model.insert(&ch.to_string());
                        }
                    }
                    6 => {
                        if key(&mut prompt, Code::Enter, false, false) {
                            model.insert("\n");
                        }
                    }
                    7 => {
                        if key(&mut prompt, Code::Tab, false, false) {
                            model.insert("\t");
                        }
                    }
                    8 => {
                        key(&mut prompt, Code::Backspace, false, false);
                        if chars > 0 {
                            model.remove(chars - 1, chars);
                        }
                    }
                    9 => {
                        key(&mut prompt, Code::Delete, false, false);
                        if chars < len {
                            model.chars.remove(chars);
                        }
                    }
                    10 => {
                        key(&mut prompt, Code::Left, false, false);
                        model.cursor = chars.saturating_sub(1);
                    }
                    11 => {
                        key(&mut prompt, Code::Right, false, false);
                        model.cursor = (chars + 1).min(len);
                    }
                    12 => {
                        let (code, control) =
                            *rng.pick(&[(Code::Home, false), (Code::Char('a'), true)]);
                        key(&mut prompt, code, control, false);
                        model.cursor = model.line_start();
                    }
                    13 => {
                        key(&mut prompt, Code::End, false, false);
                        model.cursor = model.line_end();
                    }
                    14 => {
                        key(&mut prompt, Code::Char('u'), true, false);
                        model.remove(model.line_start(), chars);
                    }
                    15 => {
                        key(&mut prompt, Code::Char('w'), true, false);
                        model.remove(model.word_start(), chars);
                    }
                    16 => {
                        let code = *rng.pick(&[Code::Up, Code::Down]);
                        key(&mut prompt, code, false, false);
                        modeled = false;
                    }
                    17 | 18 => {
                        let redo = rng.chance(40);
                        key(&mut prompt, Code::Char('z'), true, redo);
                        assert!(seen.contains(&hash(&prompt.text)), "{:?}", prompt.text);
                        modeled = false;
                    }
                    19 => {
                        let text = if rng.chance(5) {
                            large = true;
                            "x".repeat(rng.range(INPUT_LIMIT - 8..=INPUT_LIMIT))
                        } else {
                            text(rng)
                        };
                        let cleaned = clean(&text);
                        let fits = prompt.text.len() + cleaned.len() <= INPUT_LIMIT;
                        assert_eq!(prompt.insert(&text).is_ok(), fits);
                        if fits {
                            model.insert(&cleaned);
                        }
                    }
                    20 => {
                        let (a, b) = (boundary(rng, &prompt), boundary(rng, &prompt));
                        let (start, end) = (a.min(b), a.max(b));
                        let count = |at: usize| prompt.text[..at].chars().count();
                        let range = count(start)..count(end);
                        let text = text(rng);
                        prompt.splice(start, end, &text).unwrap();
                        // Replacing nothing with nothing is no change.
                        if !(range.is_empty() && clean(&text).is_empty()) {
                            model.cursor = range.start + clean(&text).chars().count();
                            model.chars.splice(range, clean(&text).chars());
                        }
                    }
                    21 => {
                        let text = text(rng);
                        match rng.below(3) {
                            0 => prompt.set(text.clone()),
                            1 => prompt.replace(text.clone()),
                            _ => prompt.remember(&text),
                        }
                        modeled = false;
                    }
                    22 => {
                        prompt.sent();
                        seen = HashSet::from([hash("")]);
                        large = false;
                        modeled = false;
                    }
                    _ => {
                        // Taking back some steps and putting them back
                        // leaves the text as it was.
                        let text = prompt.text.clone();
                        let steps = rng.below(prompt.steps.cursor() + 1);
                        (0..steps).for_each(|_| prompt.undo());
                        (0..steps).for_each(|_| prompt.redo());
                        assert_eq!(prompt.text, text);
                        modeled = false;
                    }
                }
                check(&prompt);
                if modeled {
                    let model_text: String = model.chars.iter().collect();
                    assert_eq!(prompt.text, model_text, "op {op}");
                    let cursor = prompt.text[..prompt.cursor].chars().count();
                    assert_eq!(cursor, model.cursor, "op {op}: {:?}", prompt.text);
                }
                seen.insert(hash(&prompt.text));
            }
            // With nothing trimmed, undo goes back to the empty prompt, and
            // redo all the way forward again.
            let text = prompt.text.clone();
            let steps = prompt.steps.cursor();
            (0..steps).for_each(|_| prompt.undo());
            if !large {
                assert_eq!(prompt.text, "");
            }
            (0..steps).for_each(|_| prompt.redo());
            assert_eq!(prompt.text, text);
            check(&prompt);
        });
    }
}
