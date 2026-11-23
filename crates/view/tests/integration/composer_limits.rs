//! Prompt, recall and undo budgets refuse whole input and evict only bounded history.
use super::common::*;
use lh_core::conversation::PROMPT_LIMIT;
use lh_view::composer::{Composer, Refused};

/// A whole over-limit set or paste changes neither text/caret nor the undo step.
#[test]
fn atomic_limits_and_key_refusal() {
    let mut editor = Composer::new();
    editor.set("x".repeat(PROMPT_LIMIT - 1)).unwrap();
    assert_eq!(editor.paste("é"), Err(Refused::PromptLimit));
    assert_eq!(editor.text().len(), PROMPT_LIMIT - 1);
    editor.paste("y").unwrap();
    assert_eq!(editor.text().len(), PROMPT_LIMIT);
    assert_eq!(
        editor.set("x".repeat(PROMPT_LIMIT + 1)),
        Err(Refused::PromptLimit)
    );
    assert!(editor.text().ends_with('y'));
    assert!(press(&mut editor, "z"));
    assert_eq!(editor.refusal(), Some(Refused::PromptLimit));
    assert_eq!(editor.text().len(), PROMPT_LIMIT);
    press(&mut editor, "ctrl+z");
    assert_eq!(editor.text().len(), PROMPT_LIMIT - 1);
    assert!(editor.text().ends_with('x'));
}

/// Control filtering is decided before the atomic byte budget, never after truncation.
#[test]
fn paste_filters_controls_and_preserves_lf() {
    let mut editor = Composer::new();
    editor.paste("a\r\nb\x1b[2J\tc\0\u{85}\r").unwrap();
    assert_eq!(editor.text(), "a\nb[2Jc\n");
    press(&mut editor, "ctrl+z");
    assert!(editor.is_empty());
    editor.set("x".repeat(PROMPT_LIMIT)).unwrap();
    assert_eq!(editor.paste("\r"), Err(Refused::PromptLimit));
    editor.paste("\t\0\x1b").unwrap();
    assert_eq!(editor.text().len(), PROMPT_LIMIT);
    press(&mut editor, "backspace");
    assert_eq!(editor.refusal(), None);
    assert_eq!(editor.text().len(), PROMPT_LIMIT - 1);
}

/// The old one-MiB sent-history bound and a new 128-entry cap evict the oldest only.
#[test]
fn bounded_recall() {
    let mut editor = Composer::new();
    for number in 0..130 {
        editor.set(number.to_string()).unwrap();
        editor.take();
    }
    for _ in 0..130 {
        press(&mut editor, "up");
    }
    assert_eq!(editor.text(), "2");

    let mut editor = Composer::new();
    for number in 0..5 {
        let text = format!("{number}{}", "x".repeat(PROMPT_LIMIT - 1));
        editor.set(text).unwrap();
        editor.take();
    }
    for _ in 0..6 {
        press(&mut editor, "up");
    }
    assert!(editor.text().starts_with('1'));
    for _ in 0..4 {
        press(&mut editor, "down");
    }
    assert!(editor.is_empty());
}

/// Undo's 128-entry and one-MiB budgets remain bounded across both undo and redo.
#[test]
fn bounded_undo_and_redo() {
    let mut editor = Composer::new();
    for _ in 0..130 {
        editor.paste("x").unwrap();
    }
    for _ in 0..130 {
        press(&mut editor, "ctrl+z");
    }
    assert_eq!(editor.text(), "xx");
    for _ in 0..130 {
        press(&mut editor, "ctrl+shift+z");
    }
    assert_eq!(editor.text().len(), 130);

    editor.set("x".repeat(PROMPT_LIMIT - 10)).unwrap();
    for _ in 0..10 {
        editor.paste("y").unwrap();
    }
    for _ in 0..10 {
        press(&mut editor, "ctrl+z");
    }
    assert_eq!(editor.text().len(), PROMPT_LIMIT - 4);
    for _ in 0..10 {
        press(&mut editor, "ctrl+shift+z");
    }
    assert_eq!(editor.text().len(), PROMPT_LIMIT);
}

/// Sending does not leave an undo path that could accidentally resend the old text.
#[test]
fn send_and_set_reset_undo() {
    let mut editor = Composer::new();
    typing(&mut editor, "sent");
    assert_eq!(editor.take(), "sent");
    press(&mut editor, "ctrl+z");
    assert!(editor.is_empty());
    editor.set("restored".into()).unwrap();
    press(&mut editor, "ctrl+z");
    assert_eq!(editor.text(), "restored");
}

/// Replacing the whole draft records one undo step and keeps prior history.
#[test]
fn replace_preserves_undo_and_refuses_over_limit() {
    let mut editor = Composer::new();
    typing(&mut editor, "first");
    press(&mut editor, "enter");
    typing(&mut editor, "second");

    // An unchanged replace leaves undo alone.
    editor.replace("first\nsecond".into()).unwrap();
    // Over-limit replace fails without touching text or undo.
    let over = "x".repeat(PROMPT_LIMIT + 1);
    assert_eq!(editor.replace(over), Err(Refused::PromptLimit));
    assert_eq!(editor.text(), "first\nsecond");

    editor.replace("from editor".into()).unwrap();
    assert_eq!(editor.text(), "from editor");

    press(&mut editor, "ctrl+z");
    assert_eq!(editor.text(), "first\nsecond");
    press(&mut editor, "ctrl+z");
    assert_eq!(editor.text(), "first\n");
    press(&mut editor, "ctrl+shift+z");
    assert_eq!(editor.text(), "first\nsecond");
    press(&mut editor, "ctrl+shift+z");
    assert_eq!(editor.text(), "from editor");
}
