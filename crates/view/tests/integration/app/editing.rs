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
