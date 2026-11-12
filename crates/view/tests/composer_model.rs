//! The old prompt's plain-edit model, with a deterministic local generator and no host state.
#[path = "composer/common.rs"]
mod common;
use common::*;
use lh_view::composer::Composer;

/// Advance a deterministic generator; no clock or random device participates.
fn next(state: &mut u64, bound: usize) -> usize {
    *state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
    (*state >> 32) as usize % bound
}

/// ASCII editing agrees with an independent byte model across mixed operations.
#[test]
fn plain_edits_match_model() {
    for seed in 0..40 {
        let mut random = seed;
        let mut editor = Composer::new();
        let mut text = String::new();
        let mut cursor: usize = 0;
        for _ in 0..100 {
            let start = text[..cursor].rfind('\n').map_or(0, |at| at + 1);
            let end = text[cursor..]
                .find('\n')
                .map_or(text.len(), |at| cursor + at);
            match next(&mut random, 12) {
                0..=2 => {
                    let ch = ["a", "b", " "][next(&mut random, 3)];
                    typing(&mut editor, ch);
                    text.insert_str(cursor, ch);
                    cursor += 1;
                }
                3 => {
                    press(&mut editor, "left");
                    cursor = cursor.saturating_sub(1);
                }
                4 => {
                    press(&mut editor, "right");
                    cursor = (cursor + 1).min(text.len());
                }
                5 => {
                    press(&mut editor, "home");
                    cursor = start;
                }
                6 => {
                    press(&mut editor, "end");
                    cursor = end;
                }
                7 => {
                    press(&mut editor, "backspace");
                    if cursor > 0 {
                        cursor -= 1;
                        text.remove(cursor);
                    }
                }
                8 => {
                    press(&mut editor, "delete");
                    if cursor < text.len() {
                        text.remove(cursor);
                    }
                }
                9 => {
                    press(&mut editor, "ctrl+u");
                    text.replace_range(start..cursor, "");
                    cursor = start;
                }
                10 => {
                    press(&mut editor, "ctrl+w");
                    let word = text[..cursor]
                        .trim_end()
                        .trim_end_matches(|ch: char| !ch.is_whitespace())
                        .len();
                    text.replace_range(word..cursor, "");
                    cursor = word;
                }
                _ => {
                    editor.paste("ab\ncd").unwrap();
                    text.insert_str(cursor, "ab\ncd");
                    cursor += 5;
                }
            }
            assert_eq!(editor.text(), text);
            let marked = format!("{}|{}", &text[..cursor], &text[cursor..]);
            assert_at(&mut editor, &marked);
        }
    }
}
