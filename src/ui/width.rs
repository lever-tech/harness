//! Unicode 17 scalar column estimates from `unicode-width`.
//!
//! Controls count as zero; strings sum scalar estimates to agree with
//! character-based clipping, layout, and cursor offsets. This is not a grapheme
//! or terminal-rendering model: sequences can split and displayed widths may differ.
use unicode_width::UnicodeWidthChar;

/// Estimated columns for `ch`: 0 through 3, with controls counting as zero.
pub fn char_columns(ch: char) -> usize {
    ch.width().unwrap_or(0)
}
/// Estimated columns for `text`: the sum over its characters.
pub fn columns(text: &str) -> usize {
    text.chars().map(char_columns).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalar_widths_follow_unicode_17() {
        for (ch, expected) in [
            ('a', 1),
            ('\u{301}', 0),
            ('\u{ad}', 0),
            ('\u{9be}', 0),
            ('\u{bbe}', 0),
            ('\u{600}', 1),
            ('\u{17d8}', 3),
            ('\u{1160}', 0),
            ('\u{1100}', 2),
            ('\u{10ffff}', 1),
            ('中', 2),
            ('😀', 2),
            ('\u{1acf}', 0),
            ('\u{1faea}', 2),
        ] {
            assert_eq!(char_columns(ch), expected, "{ch:?}");
        }
        for ch in ('\0'..='\u{1f}').chain('\u{7f}'..='\u{9f}') {
            assert_eq!(char_columns(ch), 0, "{ch:?}");
        }
        assert_eq!(columns("\0\x1b\u{85}"), 0);
    }

    #[test]
    fn sequence_widths_remain_scalar_sums() {
        // No ligature or emoji-sequence collapse, nor variation-selector sizing.
        // These estimates need not match what a terminal displays.
        for (text, expected) in [
            ("e\u{301}", 1),
            ("中😀", 4),
            ("👩\u{200d}💻", 4),
            ("👨\u{200d}👩\u{200d}👧\u{200d}👦", 8),
            ("👍🏽", 4),
            ("♥\u{fe0f}", 1),
            ("⌚\u{fe0e}", 2),
        ] {
            assert_eq!(columns(text), expected, "{text:?}");
        }
    }
}
