//! The last answer is copied as it was recorded, never as the screen clips it.
use super::*;
use serde_json::{Value, json};

/// An app that has read `records`.
fn read(records: Vec<Value>) -> App {
    let mut app = following();
    for (seq, record) in records.into_iter().enumerate() {
        app.handle(recorded(seq as u64, record), 0);
    }
    app
}

/// A command of the palette, run by its name.
fn palette(app: &mut App, name: &str) -> Vec<Intent> {
    // A key is given the rows of the last screen: it is read once before
    // the menu covers them.
    let _ = app.screen(0);
    press(app, control('p'));
    kind(app, name);
    enter(app)
}

/// Plain text keeps its internal spaces and blank lines, whatever the width.
#[test]
fn the_last_answer_is_copied_as_it_was_recorded() {
    let mut app = read(vec![
        started(1),
        user("ask"),
        answer("one  \n\ntwo   "),
        done(1),
    ]);

    assert_eq!(
        palette(&mut app, "copy"),
        [Intent::Copy("one  \n\ntwo".into())]
    );
    assert!(text(&mut app).contains("copied 3 lines"));
}

/// Only the answer comes back: what a call beside it recorded is not an answer.
#[test]
fn the_answer_is_copied_and_not_the_call_that_came_before_it() {
    let mut app = read(vec![
        started(1),
        call("shell", json!({"command": "printf first\nprintf second"})),
        result("a"),
        answer("done"),
        done(1),
    ]);

    let copied = palette(&mut app, "copy");

    assert_eq!(copied, [Intent::Copy("done".into())]);
    assert!(!text(&mut app).contains("second"));
}

/// A session with no answer yet says so, and copies nothing.
#[test]
fn nothing_to_copy_is_said_and_nothing_is_sent() {
    let mut app = read(vec![started(1), user("ask"), done(1)]);

    assert!(palette(&mut app, "copy").is_empty());
    assert!(text(&mut app).contains("nothing to copy"));
}

/// An answer still arriving is no record yet, so no answer is named.
#[test]
fn an_answer_still_arriving_is_refused_by_name() {
    let mut app = read(vec![started(1), answer("half of it")]);

    assert!(palette(&mut app, "copy").is_empty());
    assert!(text(&mut app).contains("still arriving"));
}

/// A block read in the editor holds what copying it whole would.
#[test]
fn a_block_is_read_in_the_editor_as_it_would_be_copied() {
    let mut app = read(vec![started(1), user("one  \n\ntwo   "), done(1)]);

    assert_eq!(
        palette(&mut app, "read"),
        [Intent::Read("one  \n\ntwo".into())]
    );
}

/// The source limit counts bytes, not the rows a screen wraps them in.
#[test]
fn the_source_limit_is_independent_of_screen_wrapping() {
    for extra in [false, true] {
        let mut source = "é".repeat(50_000);
        if extra {
            source.push('x');
        }

        let mut app = read(vec![started(1), answer(&source), done(1)]);
        let copied = palette(&mut app, "copy");

        if extra {
            assert!(copied.is_empty());
            assert!(text(&mut app).contains("too large to copy: 100001 bytes"));
        } else {
            assert_eq!(copied, [Intent::Copy(source)]);
            assert!(text(&mut app).contains("copied 1 line"));
        }
    }
}
