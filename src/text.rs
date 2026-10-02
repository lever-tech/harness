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
    let bidi = matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    if (ch.is_control() || bidi) && !keep.contains(&ch) {
        let _ = write!(out, "\\u{{{:x}}}", ch as u32);
    } else {
        out.push(ch);
    }
}
