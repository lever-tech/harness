//! The prompt: one text buffer, a cursor, and the prompts sent before. Real
//! editing is `$EDITOR`'s job. Positions are byte offsets on character
//! boundaries.
use lh_core::keys::{Code, Key};
use lh_core::{
    error::{Error, Result},
    text::Texts,
};

/// The prompt is sent whole, so it is bounded like a sent one.
pub const INPUT_LIMIT: usize = lh_core::conversation::PROMPT_LIMIT;
const HISTORY_LIMIT: usize = 1024 * 1024;

/// Keep multiline text, never terminal escape sequences.
pub fn clean(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

#[derive(Default)]
pub struct Prompt {
    pub text: String,
    pub cursor: usize,
    /// The prompts sent before, and the one shown while stepping through
    /// them; the end is the draft.
    history: Texts<String, { usize::MAX }, HISTORY_LIMIT>,
    /// The text typed before stepping.
    draft: String,
    /// How many rows above the cursor the window over the prompt is shown:
    /// zero follows the cursor, and any edit brings it back.
    pub scroll: usize,
}
impl Prompt {
    /// Replace the whole text: an `$EDITOR` result, a recalled prompt, or
    /// text returned to the prompt. The cursor goes to the end, and stepping
    /// through sent prompts is forgotten. Unlike typing, a recalled prompt
    /// keeps whatever length it was sent with.
    pub fn set(&mut self, text: String) {
        self.text = text;
        self.focus(self.text.len());
        self.history.end();
    }
    /// A session switch: the prompts sent in the old session are not this
    /// one's history. The draft, and the cursor in it, stay.
    pub fn forget(&mut self) {
        self.history = Texts::default();
        self.draft = self.text.clone();
    }
    /// The prompt was sent: it is empty.
    pub fn sent(&mut self) {
        self.set(String::new());
        self.draft = String::new();
    }
    /// Show `text`. A draft here moves to the sent prompts.
    pub fn replace(&mut self, text: String) {
        if !self.text.trim().is_empty() {
            self.remember(&self.text.clone());
        }
        self.set(text);
    }
    /// Insert `text` at the cursor: a paste, or a snippet word that was all
    /// there was. Fails at the prompt's limit.
    pub fn insert(&mut self, text: &str) -> Result<()> {
        let at = self.cursor;
        self.edit(at, at, &clean(text))
    }
    /// Replace `start..end` with `text`: Tab's snippet. The cursor goes
    /// after it. Fails at the prompt's limit.
    pub fn splice(&mut self, start: usize, end: usize, text: &str) -> Result<()> {
        self.edit(start, end, &clean(text))
    }
    /// Erasing: Backspace, Delete, Ctrl-W, and Ctrl-U.
    fn erase(&mut self, start: usize, end: usize) {
        // Erasing never passes the limit.
        let _ = self.edit(start, end, "");
    }
    /// Replace `start..end` with `text`; the cursor goes after it. Fails
    /// past the prompt's limit, or for a range the text does not hold whole
    /// (reversed, past its end, or inside a character), having changed
    /// nothing: a range kept from an older text is refused, never applied.
    fn edit(&mut self, start: usize, end: usize, text: &str) -> Result<()> {
        let held =
            start <= end && self.text.is_char_boundary(start) && self.text.is_char_boundary(end);
        if !held {
            return Err(Error::new("InvalidEdit"));
        }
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
        self.text.replace_range(start..end, text);
        self.focus(start + text.len());
        Ok(())
    }
    /// The cursor to the start or the end of the whole text: a click on the
    /// count of the rows the prompt hides.
    pub fn leap(&mut self, start: bool) {
        self.focus(match start {
            true => 0,
            false => self.text.len(),
        });
    }
    /// Move the window over the prompt one row further back, or nearer the
    /// cursor, within the `total` rows the text takes.
    pub fn window(&mut self, back: bool, total: usize) {
        self.scroll = match back {
            true => (self.scroll + 1).min(total.saturating_sub(1)),
            false => self.scroll.saturating_sub(1),
        };
    }
    /// Move the cursor without changing the text.
    fn focus(&mut self, at: usize) {
        self.cursor = at;
        self.scroll = 0;
        debug_assert!(self.text.is_char_boundary(self.cursor));
    }
    fn type_text(&mut self, text: &str) -> Result<()> {
        let at = self.cursor;
        self.edit(at, at, text)
    }

    /// One editing key. Enter here is a newline, as is Ctrl-J; sending is
    /// the caller's. True when text, cursor, or history selection changed.
    pub fn key(&mut self, key: Key) -> Result<bool> {
        let (control, alt) = (key.control, key.alt);
        let at = self.cursor;
        let before = (self.text.len(), at);
        match key.code {
            Code::Enter => self.type_text("\n")?,
            Code::Char('j') if control => self.type_text("\n")?,
            Code::Tab => self.type_text("\t")?,
            Code::Char('w') if control => self.erase(self.word_back(at), at),
            Code::Char('u') if control => self.erase(self.start(at), at),
            Code::Char('a') if control => self.focus(self.start(at)),
            Code::Char('e') if control => self.focus(self.end(at)),
            Code::Char(ch) if !control && !alt => {
                self.type_text(ch.encode_utf8(&mut [0; 4]))?;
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
                    None => return Ok(self.recall(!down)),
                }
            }
            _ => {}
        }
        Ok(before != (self.text.len(), self.cursor))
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
    fn recall(&mut self, older: bool) -> bool {
        let (at, len) = (self.history.cursor(), self.history.len());
        let next = match older {
            true if len > 0 => at.saturating_sub(1),
            false if at < len => at + 1,
            _ => return false,
        };
        // The first step keeps the typed text for Down.
        if at == len {
            self.draft = self.text.clone();
        }
        let text = match self.history.get(next) {
            Some(text) => text.clone(),
            None => std::mem::take(&mut self.draft),
        };
        let changed = self.text != text || self.cursor != text.len() || next != at;
        self.set(text);
        self.history.seek(next);
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn key_changes_include_same_length_history_restoration_but_not_no_ops() {
        let mut prompt = Prompt::default();
        prompt.remember("a");
        prompt.set("a".into());
        assert!(prompt.key(Key::new(Code::Up)).unwrap());
        assert!(prompt.key(Key::new(Code::Backspace)).unwrap());
        assert!(prompt.key(Key::new(Code::Char('b'))).unwrap());
        assert!(prompt.key(Key::new(Code::Up)).unwrap());
        assert_eq!(prompt.text, "a");
        assert!(!prompt.key(Key::new(Code::Up)).unwrap());
        assert!(!prompt.key(Key::new(Code::Right)).unwrap());
        assert!(!prompt.key(Key::new(Code::Esc)).unwrap());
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
        prompt.erase(1, INPUT_LIMIT);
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
    }

    #[test]
    fn delete_erases_forward() {
        let mut prompt = at("abcd|");
        press(&mut prompt, Code::Home);
        press(&mut prompt, Code::Delete);
        press(&mut prompt, Code::Delete);
        assert_eq!((prompt.text.as_str(), prompt.cursor), ("cd", 0));
    }

    #[test]
    fn ctrl_w_erases_a_word_and_ctrl_u_the_line() {
        let mut prompt = Prompt::default();
        type_text(&mut prompt, "one two.three  ");
        control(&mut prompt, 'w');
        assert_eq!(prompt.text, "one ");
        control(&mut prompt, 'u');
        assert_eq!(prompt.text, "");
    }

    #[test]
    fn a_snippet_settles_the_cursor() {
        let mut prompt = at("please $review.m|");
        let end = prompt.cursor;
        prompt.splice(7, end, "review it").unwrap();
        assert_eq!(
            (prompt.text.as_str(), prompt.cursor),
            ("please review it", 16)
        );
        prompt
            .splice(0, 7, &"x".repeat(INPUT_LIMIT + 1))
            .unwrap_err();
        assert_eq!(prompt.text, "please review it", "a failed splice keeps it");
        prompt.set("draft".into());
        assert_eq!((prompt.text.as_str(), prompt.cursor), ("draft", 5));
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
        assert_eq!(prompt.text, "", "and Ctrl-U clears it");
    }

    #[test]
    fn recall_returns_the_draft() {
        // Stepping past the newest sent prompt returns the draft.
        let mut prompt = Prompt::default();
        prompt.remember("sent");
        type_text(&mut prompt, "draft");
        press(&mut prompt, Code::Up);
        assert_eq!(prompt.text, "sent");
        press(&mut prompt, Code::Down);
        assert_eq!(prompt.text, "draft");
    }
}

/// A model of plain editing, against random keys and edits.
#[cfg(test)]
mod model {
    use super::*;
    use lh_core::keys::{Code, Key};
    use lh_testkit::{Rng, fuzz};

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
    /// Random keys and edits do what plain editing means.
    #[test]
    fn random_edits_match_a_model() {
        fuzz!(300, |rng| {
            let mut prompt = Prompt::default();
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
                let op = rng.below(22);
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
                    17 => {
                        let text = if rng.chance(5) {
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
                    18 => {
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
                    19 => {
                        let text = text(rng);
                        match rng.below(3) {
                            0 => prompt.set(text.clone()),
                            1 => prompt.replace(text.clone()),
                            _ => prompt.remember(&text),
                        }
                        modeled = false;
                    }
                    20 => {
                        prompt.sent();
                        modeled = false;
                    }
                    _ => {
                        // Ctrl-Z is no key here: it changes nothing.
                        key(&mut prompt, Code::Char('z'), true, rng.chance(50));
                    }
                }
                assert!(prompt.text.is_char_boundary(prompt.cursor));
                if modeled {
                    let model_text: String = model.chars.iter().collect();
                    assert_eq!(prompt.text, model_text, "op {op}");
                    let cursor = prompt.text[..prompt.cursor].chars().count();
                    assert_eq!(cursor, model.cursor, "op {op}: {:?}", prompt.text);
                }
            }
        });
    }
}
