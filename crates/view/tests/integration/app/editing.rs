//! The draft goes to the person's editor and comes back from it.
use super::*;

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
