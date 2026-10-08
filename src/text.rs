//! Text checks shared by every boundary: config, records, wire, and terminal.
use crate::error::{Error, Result};
use std::fmt::Write;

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
/// The longest start every word shares; empty for none.
pub fn common<'a>(words: impl IntoIterator<Item = &'a str>) -> String {
    let mut words = words.into_iter();
    let Some(first) = words.next() else {
        return String::new();
    };
    let mut end = first.len();
    for word in words {
        end = first[..end]
            .chars()
            .zip(word.chars())
            .take_while(|(a, b)| a == b)
            .map(|(ch, _)| ch.len_utf8())
            .sum();
    }
    first[..end].to_owned()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_common_start_of_words_is_their_shared_prefix() {
        assert_eq!(common(["review.md", "review.txt"]), "review.");
        assert_eq!(common(["one"]), "one");
        assert_eq!(common(["a", "b"]), "");
        assert_eq!(common(["é", "e"]), "");
        assert_eq!(common(std::iter::empty()), "");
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
