//! The prompt: one text buffer, a cursor, and the prompts sent before. Real
//! editing is `$EDITOR`'s job. Positions are byte offsets on character
//! boundaries.
use crate::error::{Error, Result};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::VecDeque;

pub const INPUT_LIMIT: usize = 256 * 1024;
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
    history: VecDeque<String>,
    history_bytes: usize,
    /// The sent prompt shown, while stepping through them.
    recall: Option<usize>,
    /// The text typed before stepping.
    draft: String,
}
impl Prompt {
    pub fn set(&mut self, text: String) {
        self.cursor = text.len();
        self.text = text;
    }
    pub fn clear(&mut self) {
        self.set(String::new());
        self.recall = None;
    }
    /// Show `text`. A draft here moves to the sent prompts.
    pub fn replace(&mut self, text: String) {
        if !self.text.trim().is_empty() {
            self.remember(&self.text.clone());
        }
        self.set(text);
        self.recall = None;
    }
    pub fn insert(&mut self, text: &str) -> Result<()> {
        if text.len() > INPUT_LIMIT.saturating_sub(self.text.len()) {
            return Err(Error::new("InputLimit"));
        }
        let text = clean(text);
        self.text.insert_str(self.cursor, &text);
        self.cursor += text.len();
        Ok(())
    }
    pub fn delete(&mut self, start: usize, end: usize) {
        self.text.drain(start..end);
        self.cursor = start;
    }

    /// One editing key. Enter here is a newline; sending is the caller's.
    pub fn key(&mut self, key: KeyEvent) -> Result<()> {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let at = self.cursor;
        match key.code {
            KeyCode::Enter => return self.insert("\n"),
            KeyCode::Tab => return self.insert("\t"),
            KeyCode::Char('w') if control => self.delete(self.word_back(at), at),
            KeyCode::Char('u') if control => self.delete(self.start(at), at),
            KeyCode::Char(ch) if !control && !alt => {
                return self.insert(ch.encode_utf8(&mut [0; 4]));
            }
            KeyCode::Backspace => self.delete(self.before(at), at),
            KeyCode::Delete => self.delete(at, self.after(at)),
            KeyCode::Left => self.cursor = self.before(at),
            KeyCode::Right => self.cursor = self.after(at),
            KeyCode::Home => self.cursor = self.start(at),
            KeyCode::End => self.cursor = self.end(at),
            KeyCode::Up | KeyCode::Down => {
                let down = key.code == KeyCode::Down;
                match self.vertical(at, down) {
                    Some(at) => self.cursor = at,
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
        if text.len() > HISTORY_LIMIT || self.history.back().is_some_and(|last| last == text) {
            return;
        }
        self.history.push_back(text.to_owned());
        self.history_bytes += text.len();
        while self.history_bytes > HISTORY_LIMIT {
            let old = self.history.pop_front().unwrap();
            self.history_bytes -= old.len();
        }
    }
    fn recall(&mut self, older: bool) {
        let next = match (self.recall, older) {
            (None, true) if !self.history.is_empty() => self.history.len() - 1,
            (Some(index), true) => index.saturating_sub(1),
            (Some(index), false) if index + 1 < self.history.len() => index + 1,
            (Some(_), false) => {
                self.recall = None;
                let draft = std::mem::take(&mut self.draft);
                self.set(draft);
                return;
            }
            _ => return,
        };
        // The first step keeps the draft for later.
        if self.recall.is_none() {
            self.draft = std::mem::take(&mut self.text);
        }
        self.recall = Some(next);
        self.set(self.history[next].clone());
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
        assert!(prompt.history_bytes <= HISTORY_LIMIT);
        assert_eq!(prompt.history.len(), 2);
        assert!(prompt.history[0].starts_with('3'));
        prompt.remember(&"y".repeat(HISTORY_LIMIT + 1));
        assert_eq!(prompt.history.len(), 2);
    }
}
