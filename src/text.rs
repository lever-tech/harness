//! Text checks shared by every boundary: config, records, wire, and terminal.
use crate::error::{Error, Result};
use std::{collections::VecDeque, fmt::Write};

/// Non-empty, at most `limit` bytes, no NUL.
pub fn valid(text: &str, limit: usize) -> bool {
    !text.is_empty() && text.len() <= limit && !text.contains('\0')
}
/// Append provider text within `limit` bytes.
pub fn append(out: &mut String, text: &str, limit: usize) -> Result<()> {
    if text.len() > limit.saturating_sub(out.len()) {
        return Err(Error::new("ResponseLimit"));
    }
    out.push_str(text);
    Ok(())
}
/// The longest start of `text` within `limit` bytes.
pub fn prefix(text: &str, limit: usize) -> &str {
    let mut end = limit.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}
/// The longest end of `text` within `limit` bytes.
pub fn suffix(text: &str, limit: usize) -> &str {
    let mut start = text.len().saturating_sub(limit);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}
/// A control or bidi character: one that could move the cursor or reorder a
/// line if printed.
pub fn moves(ch: char) -> bool {
    let bidi = matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    ch.is_control() || bidi
}
/// A control or bidi character as a space, which keeps the columns of a
/// line that is shown with a caret under it.
pub fn blank(ch: char) -> char {
    if moves(ch) { ' ' } else { ch }
}
/// What Tab makes of a word.
#[derive(Debug, PartialEq)]
pub enum Choice<T> {
    /// The one name that starts with it, and its value.
    One(String, T),
    /// The longest start the names that start with it share, and those
    /// names in order.
    Many(String, Vec<String>),
}
/// Tab on `word` among `names`, each with a value. None when no name starts
/// with it.
pub fn choose<T>(word: &str, names: impl IntoIterator<Item = (String, T)>) -> Option<Choice<T>> {
    let mut found: Vec<_> = (names.into_iter())
        .filter(|(name, _)| name.starts_with(word))
        .collect();
    if found.len() < 2 {
        return found.pop().map(|(name, value)| Choice::One(name, value));
    }
    let names: Vec<String> = found.into_iter().map(|(name, _)| name).collect();
    let first = &names[0];
    let mut end = first.len();
    for name in &names[1..] {
        end = (first[..end].chars().zip(name.chars()))
            .take_while(|(a, b)| a == b)
            .map(|(ch, _)| ch.len_utf8())
            .sum();
    }
    Some(Choice::Many(first[..end].to_owned(), names))
}
/// Provider, user, path, and tool text crosses this before it is printed: no
/// control or bidi character may move the cursor or reorder a line. Characters
/// in `keep` pass unchanged.
pub fn escape(text: &str, keep: &[char]) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        push(&mut out, ch, keep);
    }
    out
}
pub fn push(out: &mut String, ch: char, keep: &[char]) {
    if moves(ch) && !keep.contains(&ch) {
        let _ = write!(out, "\\u{{{:x}}}", ch as u32);
    } else {
        out.push(ch);
    }
}

/// A bounded list of texts, oldest first, with a cursor between them that
/// rests at the end: the prompts sent before and how far Up went, the
/// prompts queued for a turn, and the prompt's undo steps and how far Ctrl-Z
/// went. It holds at most `COUNT` texts and `BYTES` bytes; past that the
/// oldest before the cursor go, though one stays even when alone it is
/// larger. Texts after the cursor never go, so with the cursor at the start
/// the list may be one text over.
#[derive(Default)]
pub struct Texts<T, const COUNT: usize, const BYTES: usize> {
    items: VecDeque<T>,
    bytes: usize,
    cursor: usize,
}
impl<T: AsRef<str>, const COUNT: usize, const BYTES: usize> Texts<T, COUNT, BYTES> {
    pub fn len(&self) -> usize {
        self.items.len()
    }
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
    pub fn get(&self, index: usize) -> Option<&T> {
        self.items.get(index)
    }
    pub fn last(&self) -> Option<&T> {
        self.items.back()
    }
    pub fn cursor(&self) -> usize {
        self.cursor
    }
    /// Whether a text of `bytes` more fits with none going.
    pub fn fits(&self, bytes: usize) -> bool {
        self.items.len() < COUNT && self.bytes + bytes <= BYTES
    }
    /// Put the cursor at `index`, at most the end.
    pub fn seek(&mut self, index: usize) {
        self.cursor = index.min(self.items.len());
    }
    pub fn end(&mut self) {
        self.cursor = self.items.len();
    }
    /// Add `item` at the cursor, in place of the texts after it, and move the
    /// cursor past it.
    pub fn push(&mut self, item: T) {
        for gone in self.items.drain(self.cursor..) {
            self.bytes -= gone.as_ref().len();
        }
        self.bytes += item.as_ref().len();
        self.items.push_back(item);
        self.cursor = self.items.len();
        self.trim();
    }
    /// Take the oldest text.
    pub fn pop(&mut self) -> Option<T> {
        let item = self.items.pop_front()?;
        self.bytes -= item.as_ref().len();
        self.cursor = self.cursor.saturating_sub(1);
        Some(item)
    }
    /// Take every text, oldest first.
    pub fn take(&mut self) -> Vec<T> {
        (self.bytes, self.cursor) = (0, 0);
        self.items.drain(..).collect()
    }
    /// Step the cursor back over one text and trade it for `item`. False at
    /// the start, where nothing changes.
    pub fn back(&mut self, item: &mut T) -> bool {
        let Some(at) = self.cursor.checked_sub(1) else {
            return false;
        };
        self.cursor = at;
        self.trade(at, item);
        true
    }
    /// Trade the text after the cursor for `item` and step over it. False at
    /// the end, where nothing changes.
    pub fn forward(&mut self, item: &mut T) -> bool {
        if self.cursor == self.items.len() {
            return false;
        }
        self.cursor += 1;
        self.trade(self.cursor - 1, item);
        true
    }
    fn trade(&mut self, at: usize, item: &mut T) {
        let held = &mut self.items[at];
        self.bytes = self.bytes + item.as_ref().len() - held.as_ref().len();
        std::mem::swap(held, item);
        self.trim();
    }
    /// The oldest texts before the cursor go until the bounds hold.
    fn trim(&mut self) {
        while self.cursor > 0
            && self.items.len() > 1
            && (self.items.len() > COUNT || self.bytes > BYTES)
        {
            self.pop();
        }
        debug_assert_eq!(
            self.bytes,
            self.items.iter().map(|i| i.as_ref().len()).sum::<usize>()
        );
        debug_assert!(
            self.cursor == 0
                || self.items.len() == 1
                || (self.items.len() <= COUNT && self.bytes <= BYTES)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_list_keeps_its_bounds_and_its_cursor() {
        let mut list = Texts::<String, 3, 4>::default();
        for text in ["a", "b", "c", "d"] {
            list.push(text.into());
        }
        assert_eq!((list.len(), list.cursor()), (3, 3), "the oldest went");
        assert_eq!(list.get(0).unwrap(), "b");
        assert!(!list.fits(1), "full by count");
        // Trading moves the cursor and keeps the bytes.
        let mut item = String::from("x");
        assert!(list.back(&mut item));
        assert_eq!((item.as_str(), list.cursor()), ("d", 2));
        assert!(list.forward(&mut item));
        assert_eq!((item.as_str(), list.cursor()), ("x", 3));
        assert!(!list.forward(&mut item), "at the end");
        // A push at the cursor drops what came after it.
        list.seek(1);
        list.push("e".into());
        assert_eq!(list.take(), ["b", "e"]);
        // The newest stays alone past the byte budget.
        list.push("toolong".into());
        assert_eq!((list.len(), list.last().unwrap().as_str()), (1, "toolong"));
        assert_eq!(list.pop().as_deref(), Some("toolong"));
        assert_eq!((list.len(), list.cursor()), (0, 0));
    }

    #[test]
    fn tab_takes_the_one_match_or_the_common_start_of_several() {
        let choose = |word, names: &[&str]| choose(word, names.iter().map(|n| (n.to_string(), ())));
        let many = |common: &str, names: &[&str]| {
            Some(Choice::Many(
                common.into(),
                names.iter().map(|n| n.to_string()).collect(),
            ))
        };
        let names = ["one", "review.md", "review.txt"];
        assert_eq!(choose("r", &names), many("review.", &names[1..]));
        assert_eq!(choose("o", &names), Some(Choice::One("one".into(), ())));
        assert_eq!(choose("x", &names), None);
        assert_eq!(choose("", &["a", "b"]), many("", &["a", "b"]));
        assert_eq!(choose("", &["é", "e"]), many("", &["é", "e"]));
    }

    #[test]
    fn a_cut_lands_on_a_character_boundary() {
        assert_eq!(prefix("abcdef", 3), "abc");
        assert_eq!(prefix("abc", 9), "abc");
        assert_eq!(prefix("aé", 2), "a", "é is two bytes");
        assert_eq!(suffix("abcdef", 3), "def");
        assert_eq!(suffix("abc", 9), "abc");
        assert_eq!(suffix("aé", 2), "é");
        assert_eq!(suffix("aé", 1), "", "é does not fit one byte");
        assert_eq!(suffix("", 3), "");
    }
}
