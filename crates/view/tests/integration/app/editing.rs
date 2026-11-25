//! The draft goes to the person's editor and comes back from it.
use super::*;
use lh_view::keys::Keymap;

#[test]
fn the_draft_goes_to_the_editor_and_what_it_left_is_the_draft() {
    let mut app = following();
    kind(&mut app, "a first try");

    assert_eq!(
        press(&mut app, control('g')),
        [Intent::Edit("a first try".into())]
    );

    // An editor ends its file with a line break: that is not the draft's.
    let edited = Ok("written at length\nover two lines\n".into());
    assert!(app.handle(Occurrence::Edited(edited), 0).is_empty());

    let screen = text(&mut app);
    assert!(screen.contains("written at length") && screen.contains("over two lines"));
    assert!(!screen.contains("a first try"));

    // Undo after returning from $EDITOR restores the pre-editor draft, and redo brings it back.
    press(&mut app, control('_'));
    assert!(text(&mut app).contains("a first try"));
    press(
        &mut app,
        Key {
            control: true,
            shift: true,
            ..Key::new(Code::Char('z'))
        },
    );
    let screen = text(&mut app);
    assert!(screen.contains("written at length") && screen.contains("over two lines"));

    // It is sent as any draft is, without that break.
    let sent = enter(&mut app);
    assert!(
        matches!(&sent[..], [Intent::Send(Up::Prompt { text, .. })]
            if text == "written at length\nover two lines"),
        "{sent:?}"
    );
}

#[test]
fn an_editor_that_failed_or_wrote_too_much_leaves_the_draft_as_it_was() {
    let mut app = following();
    kind(&mut app, "kept");

    let failed = Err("EditorFailed: the editor left with status 1".into());
    app.handle(Occurrence::Edited(failed), 0);
    let screen = text(&mut app);
    assert!(screen.contains("kept"), "{screen}");
    assert!(
        screen.contains("not edited: EditorFailed: the editor left with status 1"),
        "{screen}"
    );

    let long = "x".repeat(lh_core::conversation::PROMPT_LIMIT + 1);
    app.handle(Occurrence::Edited(Ok(long)), 1);
    let screen = text(&mut app);
    assert!(screen.contains("kept"), "{screen}");
    assert!(
        screen.contains("too long for a draft: it is as it was"),
        "{screen}"
    );
}

/// Ctrl+U empties the whole draft from wherever the caret is, and one undo
/// brings it back; a cleared draft is no one's to recall.
#[test]
fn ctrl_u_empties_the_draft_and_undo_brings_it_back() {
    let mut app = following();
    kind(&mut app, "a first line");
    press(&mut app, control('j'));
    kind(&mut app, "a second line");

    // The caret is on the first line, not at the end of the draft.
    press(&mut app, Key::new(Code::Up));
    press(&mut app, Key::new(Code::Home));

    assert!(press(&mut app, control('u')).is_empty());
    let cleared = text(&mut app);
    assert!(!cleared.contains("a first line"), "{cleared}");
    assert!(!cleared.contains("a second line"), "{cleared}");

    // One undo, and the whole of it is back.
    press(&mut app, control('z'));
    let back = text(&mut app);
    assert!(back.contains("a first line"), "{back}");
    assert!(back.contains("a second line"), "{back}");

    // Nothing was sent, so nothing was kept to recall, and typing goes on.
    press(&mut app, control('u'));
    press(&mut app, Key::new(Code::Up));
    let recalled = text(&mut app);
    assert!(!recalled.contains("a first line"), "{recalled}");
    assert!(!recalled.contains("a second line"), "{recalled}");

    kind(&mut app, "another");
    let typed = text(&mut app);
    assert!(typed.contains("another"), "{typed}");
    assert!(!typed.contains("a first line"), "{typed}");
}

/// A terminal keeps Ctrl+Z to suspend, and sends Ctrl+_ as 0x1f: the draft's
/// undo is the key it sends apart.
#[test]
fn ctrl_underscore_takes_back_the_last_edit_of_the_draft() {
    let mut app = following();
    kind(&mut app, "a draft");

    assert!(press(&mut app, control('u')).is_empty());
    assert!(!text(&mut app).contains("a draft"));

    // One undo, and what the clear took is back.
    press(&mut app, control('_'));
    let back = text(&mut app);
    assert!(back.contains("a draft"), "{back}");
}

/// A tall draft's border counts the rows it hides, and alt+up/down moves
/// what shows a row without moving the caret; what fits whole says nothing.
#[test]
fn alt_up_and_down_scroll_a_tall_draft_and_its_hidden_rows_are_counted() {
    let alt = |code| Key {
        alt: true,
        ..Key::new(code)
    };
    let mut app = following();
    app.handle(
        Occurrence::Resize {
            width: 20,
            height: 6,
        },
        0,
    );
    app.handle(Occurrence::Paste("one\ntwo\nthree\nfour\nfive".into()), 0);

    // A third of six rows shows two: three stand above the window.
    let screen = text(&mut app);
    let rows: Vec<&str> = screen.lines().collect();
    let border = rows.iter().rposition(|row| row.starts_with('─')).unwrap();
    assert!(rows[border].contains("↑ 3"), "{}", rows[border]);
    assert_eq!(&rows[border + 1..], ["four", "five"]);

    // One row back: the row under the window is counted too, and the
    // caret stays where the paste left it, out of sight.
    assert!(press(&mut app, alt(Code::Up)).is_empty());
    let screen = text(&mut app);
    let rows: Vec<&str> = screen.lines().collect();
    assert!(rows[border].contains("↑ 2 ↓ 1"), "{}", rows[border]);
    assert_eq!(&rows[border + 1..], ["three", "four"]);

    // Down again is the end of the draft.
    assert!(press(&mut app, alt(Code::Down)).is_empty());
    let screen = text(&mut app);
    let rows: Vec<&str> = screen.lines().collect();
    assert!(rows[border].contains("↑ 3"), "{}", rows[border]);
    assert_eq!(&rows[border + 1..], ["four", "five"]);

    // Every row in sight: the border has nothing to count.
    app.handle(
        Occurrence::Resize {
            width: 20,
            height: 21,
        },
        0,
    );
    let screen = text(&mut app);
    let rows: Vec<&str> = screen.lines().collect();
    let border = rows.iter().rposition(|row| row.starts_with('─')).unwrap();
    assert!(!rows[border].contains('↑') && !rows[border].contains('↓'));
    assert!(screen.contains("one") && screen.contains("five"));
}

#[test]
fn a_keymap_set_on_the_app_binds_a_key_that_was_not_bound() {
    let mut app = following();
    let overrides = BTreeMap::from([("alt+x".to_owned(), "zoom".to_owned())]);

    app.set_keymap(Keymap::with_overrides(&overrides).unwrap());
    press(
        &mut app,
        Key {
            alt: true,
            ..char('x')
        },
    );

    assert!(text(&mut app).contains("every output and thought"));
}

#[test]
fn applying_an_edited_draft_from_history_focuses_the_composer() {
    let mut app = following();
    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::History);

    app.handle(Occurrence::Edited(Ok("from editor\n".into())), 0);
    assert_eq!(app.focus(), Focus::Composer);
    assert!(text(&mut app).contains("from editor"));
}
