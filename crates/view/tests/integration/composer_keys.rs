//! Editing conventions ported from front::prompt, extended with graphemes and kill/yank.
use super::common::*;
use lh_front::keys::{Code, Key};
use lh_view::composer::Composer;

/// Character and logical-line motions retain the old Ctrl-A/E and Home/End meanings.
#[test]
fn character_and_line_keys() {
    for (before, key, after) in [
        ("éé ü|", "left", "éé |ü"),
        ("éé |ü", "right", "éé ü|"),
        ("one\ntw|o\nthree", "home", "one\n|two\nthree"),
        ("one\ntw|o\nthree", "end", "one\ntwo|\nthree"),
        ("one\ntw|o\nthree", "ctrl+a", "one\n|two\nthree"),
        ("one\ntw|o\nthree", "ctrl+e", "one\ntwo|\nthree"),
        ("ab|c", "ctrl+b", "a|bc"),
        ("a|bc", "ctrl+f", "ab|c"),
        ("|abc", "left", "|abc"),
        ("abc|", "right", "abc|"),
    ] {
        let mut editor = at(before);
        assert!(press(&mut editor, key), "{key}");
        assert_at(&mut editor, after);
    }
}

/// Words use the old shell convention: punctuation stays in a whitespace-delimited word.
#[test]
fn word_keys() {
    for key in ["alt+b", "alt+left", "ctrl+left"] {
        let mut editor = at("one  two.th|  next");
        press(&mut editor, key);
        assert_at(&mut editor, "one  |two.th  next");
    }
    for key in ["alt+f", "alt+right", "ctrl+right"] {
        let mut editor = at("one  |two.th  next");
        press(&mut editor, key);
        assert_at(&mut editor, "one  two.th  |next");
    }
    let mut editor = at("one  |");
    press(&mut editor, "alt+b");
    assert_at(&mut editor, "|one  ");
}

/// Both forward and backward deletion remove one complete cluster and respect edges.
#[test]
fn deletion_keys() {
    for (before, key, after) in [
        ("abc|d", "backspace", "ab|d"),
        ("ab|cd", "delete", "ab|d"),
        ("ab|cd", "ctrl+d", "ab|d"),
        ("ab|cd", "ctrl+h", "a|cd"),
        ("|abc", "backspace", "|abc"),
        ("abc|", "delete", "abc|"),
        ("a\n|b", "backspace", "a|b"),
        ("a|\nb", "delete", "a|b"),
    ] {
        let mut editor = at(before);
        press(&mut editor, key);
        assert_at(&mut editor, after);
    }
}

/// Kill directions and chaining preserve source order in the yank buffer.
#[test]
fn kills_and_yank() {
    for (before, key, after) in [
        ("one two.three  |", "ctrl+w", "one |"),
        ("one\ntw|o\nthree", "ctrl+k", "one\ntw|\nthree"),
        ("one two|", "alt+backspace", "one |"),
        ("one |two.three  next", "alt+d", "one |next"),
    ] {
        let mut editor = at(before);
        let original = editor.text().to_owned();
        press(&mut editor, key);
        assert_at(&mut editor, after);
        press(&mut editor, "ctrl+y");
        assert_eq!(editor.text(), original);
    }
    let mut forward = at("a|bc\ndef");
    press(&mut forward, "ctrl+k");
    press(&mut forward, "ctrl+k");
    press(&mut forward, "ctrl+k");
    assert_at(&mut forward, "a|");
    press(&mut forward, "ctrl+y");
    assert_at(&mut forward, "abc\ndef|");

    let mut backward = at("one two three|");
    press(&mut backward, "ctrl+w");
    press(&mut backward, "ctrl+w");
    press(&mut backward, "ctrl+y");
    assert_at(&mut backward, "one two three|");
}

/// Clearing empties the whole draft from any caret, and one undo brings it back whole.
#[test]
fn clearing_empties_the_draft_and_one_undo_brings_it_back() {
    for marked in ["one\ntw|o\nthree", "|one", "one|"] {
        let mut editor = at(marked);
        let original = editor.text().to_owned();

        editor.clear();
        assert!(editor.is_empty());
        assert_at(&mut editor, "|");

        press(&mut editor, "ctrl+z");
        assert_eq!(editor.text(), original);
        assert_at(&mut editor, marked);

        // A typed draft after a clear is the draft, not the cleared one.
        editor.clear();
        typing(&mut editor, "fresh");
        assert_at(&mut editor, "fresh|");
    }
}

/// What was cleared is nobody's to recall: only what was sent is.
#[test]
fn a_cleared_draft_is_not_recalled() {
    let mut editor = Composer::new();
    editor.remember("sent before".into());
    typing(&mut editor, "unsent");
    editor.clear();

    press(&mut editor, "up");
    assert_eq!(editor.text(), "sent before");
}

/// The arrows finish the draft they are in before they reach the prompts sent
/// before: the caret completes the text, and only a press from its very end
/// goes on into what was sent.
#[test]
fn the_arrows_complete_the_draft_before_they_reach_history() {
    let mut editor = at("ab|cd");
    editor.remember("sent".into());

    // In one row the caret is on the first row and the last at once.
    press(&mut editor, "down");
    assert_at(&mut editor, "abcd|");
    press(&mut editor, "up");
    assert_at(&mut editor, "|abcd");

    // From the start, the next press back is the prompt sent before.
    press(&mut editor, "up");
    assert_eq!(editor.text(), "sent");
}

/// A key the terminal says is held goes no further than the edge of the draft:
/// only a fresh press of it steps into the prompts sent before.
#[test]
fn a_held_key_stops_at_the_edge_of_the_draft() {
    let held = |code| Key {
        repeat: true,
        ..Key::new(code)
    };
    let mut editor = at("ab|cd");
    editor.remember("sent".into());

    // The one press that completes the draft, then the same key held down.
    press(&mut editor, "up");
    assert_at(&mut editor, "|abcd");
    for _ in 0..3 {
        editor.key(held(Code::Up));
        assert_at(&mut editor, "|abcd");
    }

    // Let go of it, and the press after is a press: back into what was sent.
    press(&mut editor, "up");
    assert_eq!(editor.text(), "sent");

    // At the end of the draft the same key held asks for nothing newer, and a
    // press of its own finds nothing there to reach either.
    let mut editor = at("ab|cd");
    editor.remember("sent".into());
    press(&mut editor, "down");
    assert_at(&mut editor, "abcd|");
    for _ in 0..3 {
        editor.key(held(Code::Down));
        assert_at(&mut editor, "abcd|");
    }
    press(&mut editor, "down");
    assert_at(&mut editor, "abcd|");
}

/// Marks, emoji modifiers, ZWJ families and regional pairs are never split by editing.
#[test]
fn grapheme_editing() {
    for cluster in ["e\u{301}", "世界", "👍🏽", "👩\u{200d}💻", "🇫🇷", "각", "لا"]
    {
        let parts: Vec<_> = lh_front::width::clusters(cluster).collect();
        let last = parts.last().unwrap();
        let mut editor = at(&format!("a{cluster}|z"));
        press(&mut editor, "left");
        press(&mut editor, "delete");
        assert_eq!(
            editor.text(),
            format!("a{}z", &cluster[..cluster.len() - last.len()])
        );
    }
    let mut editor = at("e|");
    typing(&mut editor, "\u{301}");
    press(&mut editor, "backspace");
    assert!(editor.is_empty());
    let mut editor = at("|\u{301}");
    typing(&mut editor, "x");
    press(&mut editor, "backspace");
    assert!(editor.is_empty());
}

/// Enter and Tab retain editing meaning only when the keymap leaves them unbound.
#[test]
fn input_and_misses() {
    let mut editor = Composer::new();
    typing(&mut editor, "é 世界");
    press(&mut editor, "enter");
    press(&mut editor, "tab");
    press(&mut editor, "ctrl+j");
    assert_eq!(editor.text(), "é 世界\n\t\n");
    for key in ["esc", "ctrl+t", "alt+x", "ctrl+alt+x", "pageup", "pagedown"] {
        assert!(!press(&mut editor, key), "{key}");
    }
    for ch in ['\0', '\x1b', '\u{85}'] {
        assert!(!editor.key(Key::new(Code::Char(ch))));
    }
}

/// Recall keeps the unsent draft as the newest entry and suppresses adjacent duplicates.
#[test]
fn recall_with_draft() {
    let mut editor = Composer::new();
    for text in ["first", "second", "second"] {
        editor.set(text.into()).unwrap();
        assert_eq!(editor.take(), text);
        assert!(editor.is_empty());
    }
    typing(&mut editor, "draft");
    for (key, expected) in [
        // The caret at the end of the one row completes the draft before it
        // steps back into what was sent.
        ("up", "|draft"),
        ("up", "second|"),
        ("up", "first|"),
        ("up", "first|"),
        ("down", "second|"),
        ("down", "draft|"),
        ("down", "draft|"),
    ] {
        press(&mut editor, key);
        assert_at(&mut editor, expected);
    }
    press(&mut editor, "up");
    editor.set("withdrawn".into()).unwrap();
    assert_at(&mut editor, "withdrawn|");
}

/// Coalesced typing, atomic pastes and their carets survive undo/redo without a clock.
#[test]
fn undo_redo_and_paste() {
    let mut editor = Composer::new();
    typing(&mut editor, "one");
    editor.paste("\n世界\x1b[2J\t\0\r").unwrap();
    assert_eq!(editor.text(), "one\n世界[2J\n");
    typing(&mut editor, "two");
    for (key, expected) in [
        ("ctrl+z", "one\n世界[2J\n|"),
        ("ctrl+z", "one|"),
        ("ctrl+z", "|"),
        ("ctrl+shift+z", "one|"),
        ("ctrl+shift+z", "one\n世界[2J\n|"),
        ("ctrl+shift+z", "one\n世界[2J\ntwo|"),
    ] {
        press(&mut editor, key);
        assert_at(&mut editor, expected);
    }
    press(&mut editor, "left");
    typing(&mut editor, "X");
    press(&mut editor, "ctrl+z");
    assert_at(&mut editor, "one\n世界[2J\ntw|o");
    typing(&mut editor, "Y");
    press(&mut editor, "ctrl+shift+z");
    assert_at(&mut editor, "one\n世界[2J\ntwY|o");
}

/// Single-line composers ignore newline chords and turn pasted newlines into spaces.
#[test]
fn single_line_ignores_newlines_and_flattens_paste() {
    let mut editor = Composer::single_line();
    typing(&mut editor, "hello");
    assert!(!press(&mut editor, "enter"));
    assert!(!press(&mut editor, "ctrl+j"));
    assert!(!press(&mut editor, "ctrl+m"));
    assert_at(&mut editor, "hello|");

    editor.paste("\r\nworld\nagain\rdone").unwrap();
    assert_at(&mut editor, "hello world again done|");

    // Multiline composers normalize CR, CRLF and LF alike to LF.
    let mut multi = Composer::new();
    multi.paste("a\rb\r\nc\nd").unwrap();
    assert_at(&mut multi, "a\nb\nc\nd|");
}
