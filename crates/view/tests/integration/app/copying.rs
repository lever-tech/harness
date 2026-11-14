//! Clipboard text preserves recorded sources regardless of terminal geometry or folding.
use super::*;
use serde_json::{Value, json};

/// Follows records and selects their first block through the history keys.
fn history(records: Vec<Value>) -> App {
    let mut app = following();
    for (seq, record) in records.into_iter().enumerate() {
        app.handle(recorded(seq as u64, record), 0);
    }
    press(&mut app, Key::new(Code::Esc));
    text(&mut app);
    kind(&mut app, "gg");
    app
}

/// Plain sources preserve internal blank lines and spaces, independent of width.
#[test]
fn plain_blocks_copy_the_recorded_text_and_say_nothing_for_empty_text() {
    let mut app = history(vec![started(1), user("one  \n\ntwo   ")]);
    assert_eq!(
        press(&mut app, char('y')),
        [Intent::Copy("one  \n\ntwo".into())]
    );
    assert!(text(&mut app).contains("copied 3 lines"));
    let mut empty = history(vec![started(1), user("   ")]);
    assert!(press(&mut empty, char('y')).is_empty());
    assert!(!text(&mut empty).contains("copied"));
}

/// A call copies its full command and result rather than its clipped head or facts.
#[test]
fn a_call_copies_every_command_line_and_its_recorded_result() {
    let command = "printf first\nprintf second";
    let mut app = history(vec![
        started(1),
        call("shell", json!({"command": command})),
        result("a"),
    ]);
    assert_eq!(
        press(&mut app, char('y')),
        [Intent::Copy(format!("{command}\nok"))]
    );
    assert!(!text(&mut app).contains("second"));
    assert!(!text(&mut app).contains("ok"));
}

/// The editor is given what the clipboard would be, and the draft stays.
#[test]
fn a_block_is_read_in_the_editor_as_it_would_be_copied() {
    let command = "printf first\nprintf second";
    let mut app = history(vec![
        started(1),
        call("shell", json!({"command": command})),
        result("a"),
    ]);

    assert_eq!(
        press(&mut app, char('e')),
        [Intent::Read(format!("{command}\nok"))]
    );
}

/// A closed group's own empty source is skipped while its children's sources are separated.
#[test]
fn a_closed_group_copies_children_not_its_summary() {
    let mut app = super::folding::worked();
    kind(&mut app, "jzM");
    assert_eq!(
        press(&mut app, char('y')),
        [Intent::Copy("shell\nok\n\nshell\nok".into())]
    );
    assert!(text(&mut app).contains("2 calls"));
    assert!(!text(&mut app).contains("ok"));
}

/// The source byte limit includes 100,000 bytes and rejects the next byte without copying.
#[test]
fn the_source_limit_is_independent_of_screen_wrapping() {
    for extra in [false, true] {
        let mut source = "é".repeat(50_000);
        if extra {
            source.push('x');
        }
        let mut app = history(vec![started(1), user(&source)]);
        let copied = press(&mut app, char('y'));
        if extra {
            assert!(copied.is_empty());
            assert!(text(&mut app).contains("too large to copy: 100001 bytes"));
        } else {
            assert_eq!(copied, [Intent::Copy(source)]);
            assert!(text(&mut app).contains("copied 1 line"));
        }
    }
}
