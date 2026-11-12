//! Cursor boundaries follow the existing terminal display-cluster policy.
use lh_front::width::clusters;

/// The previous whole display cluster, not the previous scalar or byte.
pub(super) fn before(text: &str, at: usize) -> usize {
    let mut offset = 0;
    let mut previous = 0;
    for cluster in clusters(text) {
        if offset >= at {
            break;
        }
        previous = offset;
        offset += cluster.len();
    }
    previous
}

/// The end of the cluster beginning at the caret.
pub(super) fn after(text: &str, at: usize) -> usize {
    if at == text.len() {
        return at;
    }
    ceil(text, at + 1)
}

/// The first whole-cluster boundary at or beyond a new insertion seam.
pub(super) fn ceil(text: &str, at: usize) -> usize {
    if at == 0 {
        return 0;
    }
    let mut offset = 0;
    for cluster in clusters(text) {
        offset += cluster.len();
        if offset >= at {
            return offset;
        }
    }
    text.len()
}

/// Move back over blanks, then a word, as the old prompt's Ctrl-W did.
pub(super) fn word_back(text: &str, at: usize) -> usize {
    let prefix = text[..at].trim_end();
    let target = prefix
        .trim_end_matches(|ch: char| !ch.is_whitespace())
        .len();
    floor(text, target)
}

/// Move over a word and its following blanks, as the old prompt's Alt-Right did.
pub(super) fn word_forward(text: &str, at: usize) -> usize {
    let tail = &text[at..];
    let word = tail.trim_start_matches(|ch: char| !ch.is_whitespace());
    let rest = word.trim_start();
    ceil(text, text.len() - rest.len())
}

/// Keep a whitespace-derived word boundary outside any attached cluster marks.
fn floor(text: &str, at: usize) -> usize {
    let end = ceil(text, at);
    if end == at { at } else { before(text, end) }
}
