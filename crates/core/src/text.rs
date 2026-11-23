//! Text validation and shell/terminal escaping shared by config, records,
//! wire, and terminal boundaries.
use std::{collections::VecDeque, fmt::Write};

/// Quote a word for a POSIX shell unless it is plainly safe.
pub(crate) fn shell_word(word: &str) -> String {
    let plain = |ch: char| ch.is_ascii_alphanumeric() || "/._-+=:@,".contains(ch);
    if !word.is_empty() && word.chars().all(plain) {
        word.into()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// A human-readable label shown as written. At most 64 characters, no
/// control characters, no leading or trailing space, and never starting with
/// a dot.
pub fn valid_label(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= 64
        && !name.starts_with('.')
        && !name.starts_with(char::is_whitespace)
        && !name.ends_with(char::is_whitespace)
        && !name.chars().any(char::is_control)
}
/// Characters of a one-line description (skill or profile).
pub const DESCRIPTION_LIMIT: usize = 1024;

/// A one-line description: non-empty, at most [`DESCRIPTION_LIMIT`] characters,
/// no control or bidi characters, and no leading or trailing whitespace.
pub fn valid_description(text: &str) -> bool {
    !text.is_empty()
        && text.chars().count() <= DESCRIPTION_LIMIT
        && !text.starts_with(char::is_whitespace)
        && !text.ends_with(char::is_whitespace)
        && !text
            .chars()
            .any(|ch| moves(ch) || (ch.is_whitespace() && ch != ' '))
}

/// Non-empty, at most `limit` bytes, no NUL.
pub fn valid(text: &str, limit: usize) -> bool {
    !text.is_empty() && text.len() <= limit && !text.contains('\0')
}
/// The longest start of `text` within `limit` bytes.
pub fn prefix(text: &str, limit: usize) -> &str {
    let mut end = limit.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}
/// A control or bidi character: one that could move the cursor or reorder a
/// line if printed.
pub fn moves(ch: char) -> bool {
    let bidi = matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    ch.is_control() || bidi
}
/// A control or bidi character as a space, which keeps the columns of a
/// line that is shown with a caret under it.
pub(crate) fn blank(ch: char) -> char {
    if moves(ch) { ' ' } else { ch }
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

/// A bounded list of texts, oldest first, with a cursor that rests at the end:
/// the prompts sent before and how far Up went, and the prompts queued for a
/// turn. It holds at most `COUNT` texts and `BYTES` bytes; past that the oldest
/// before the cursor go, though one stays even when alone it is larger. Texts
/// after the cursor never go, so with the cursor at the start the list may be
/// one text over.
#[derive(Default)]
pub struct Texts<T, const COUNT: usize, const BYTES: usize> {
    items: VecDeque<T>,
    bytes: usize,
    cursor: usize,
}
impl<T: AsRef<str>, const COUNT: usize, const BYTES: usize> Texts<T, COUNT, BYTES> {
    // Consumers need the count; do not retain an unused emptiness API.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.items.len()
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
    pub(crate) fn pop(&mut self) -> Option<T> {
        let item = self.items.pop_front()?;
        self.bytes -= item.as_ref().len();
        self.cursor = self.cursor.saturating_sub(1);
        Some(item)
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
    fn resume_words_are_quoted_for_the_shell() {
        assert_eq!(shell_word("/tmp/s-1_a.b"), "/tmp/s-1_a.b");
        assert_eq!(shell_word("my dir/it's"), r"'my dir/it'\''s'");
        assert_eq!(shell_word(""), "''");
    }
    #[test]
    fn readable_labels_bound_characters_without_becoming_path_names() {
        assert!(valid_label("a label / with spaces 🦀"));
        assert!(valid_label(&"🦀".repeat(64)));
        assert!(!valid_label(&"🦀".repeat(65)));
        for bad in [
            "",
            ".hidden",
            " leading",
            "trailing\u{2003}",
            "two\nlines",
            "nul\0byte",
        ] {
            assert!(!valid_label(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_text_list_keeps_its_bounds_and_its_cursor() {
        let mut list = Texts::<String, 3, 4>::default();
        for text in ["a", "b", "c", "d"] {
            list.push(text.into());
        }
        assert_eq!((list.len(), list.cursor()), (3, 3), "the oldest went");
        assert_eq!(list.get(0).unwrap(), "b");
        // A push at the cursor drops what came after it.
        list.seek(1);
        list.push("e".into());
        assert_eq!(list.len(), 2);
        assert_eq!(list.get(0).unwrap(), "b");
        assert_eq!(list.get(1).unwrap(), "e");
        // The newest stays alone past the byte budget.
        list.push("toolong".into());
        assert_eq!((list.len(), list.last().unwrap().as_str()), (1, "toolong"));
        assert_eq!(list.pop().as_deref(), Some("toolong"));
        assert_eq!((list.len(), list.cursor()), (0, 0));
    }

    #[test]
    fn descriptions_are_bounded_single_lines_without_control_or_bidi() {
        assert!(valid_description("Fast reviewer for small diffs."));
        assert!(valid_description(&"x".repeat(DESCRIPTION_LIMIT)));
        assert!(!valid_description(&"x".repeat(DESCRIPTION_LIMIT + 1)));
        for bad in [
            "",
            " leading",
            "trailing ",
            "two\nlines",
            "line\u{2028}sep",
            "para\u{2029}sep",
            "tab\there",
            "ctrl\x1bseq",
            "bidi\u{202e}text",
        ] {
            assert!(!valid_description(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_cut_lands_on_a_character_boundary() {
        assert_eq!(prefix("abcdef", 3), "abc");
        assert_eq!(prefix("abc", 9), "abc");
        assert_eq!(prefix("aé", 2), "a", "é is two bytes");
    }
}
