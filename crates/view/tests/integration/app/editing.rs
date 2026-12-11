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
    // The notice is said on the border of the draft, where a narrow screen
    // cuts it: the whole of it is in the log.
    assert!(
        screen.contains("not edited: EditorFailed: the editor left"),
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
/// brings it back; what a clear takes is kept with the prompts written
/// before, as one nobody sent, so that a clear never loses words.
#[test]
fn ctrl_u_empties_the_draft_and_undo_brings_it_back() {
    let mut app = following();
    kind(&mut app, "a first line");
    press(&mut app, control('j'));
    kind(&mut app, "a second line");

    // The caret is on the first line, not at the end of the draft.
    press(&mut app, Key::new(Code::Up));
    press(&mut app, Key::new(Code::Home));

    let intents = press(&mut app, control('u'));
    assert!(
        matches!(
            intents.as_slice(),
            [Intent::Send(Up::Unsent { session, text })]
                if session == "root" && text == "a first line\na second line"
        ),
        "{intents:?}"
    );
    let cleared = text(&mut app);
    assert!(!cleared.contains("a first line"), "{cleared}");
    assert!(!cleared.contains("a second line"), "{cleared}");

    // One undo, and the whole of it is back.
    press(&mut app, control('z'));
    let back = text(&mut app);
    assert!(back.contains("a first line"), "{back}");
    assert!(back.contains("a second line"), "{back}");

    // What the clear took is recall's, and only recall's: the draft is
    // empty until the person takes it again.
    press(&mut app, control('u'));
    press(&mut app, Key::new(Code::Up));
    let recalled = text(&mut app);
    assert!(recalled.contains("a first line"), "{recalled}");
    assert!(recalled.contains("a second line"), "{recalled}");

    // And it is listed as one nobody sent.
    press(&mut app, control('u'));
    kind(&mut app, "/recall");
    assert!(enter(&mut app).is_empty());
    assert!(text(&mut app).contains("unsent"), "{}", text(&mut app));
    press(&mut app, Key::new(Code::Esc));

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

    let cleared = press(&mut app, control('u'));
    assert!(
        matches!(cleared.as_slice(), [Intent::Send(Up::Unsent { .. })]),
        "{cleared:?}"
    );
    assert!(!text(&mut app).contains("a draft"));

    // One undo, and what the clear took is back.
    press(&mut app, control('_'));
    let back = text(&mut app);
    assert!(back.contains("a draft"), "{back}");
}

/// A tall draft's border counts the rows it hides above and below the
/// window the caret is in, and what fits whole says nothing.
#[test]
fn a_tall_drafts_border_counts_the_rows_it_hides() {
    let mut app = following();
    app.handle(
        Occurrence::Resize {
            width: 20,
            height: 6,
        },
        0,
    );
    app.handle(Occurrence::Paste("one\ntwo\nthree\nfour\nfive".into()), 0);

    let shown = |app: &mut App| {
        let screen = text(app);
        let rows: Vec<String> = screen.lines().map(str::to_owned).collect();
        let seen: Vec<&str> = rows.iter().map(String::as_str).collect();
        let border = closes(&seen);

        (rows[border].clone(), rows[border + 1..].to_vec())
    };

    // A third of six rows shows two: three stand above the window.
    let (edge, rows) = shown(&mut app);
    assert!(edge.contains("↑3"), "{edge}");
    assert_eq!(rows, ["four", "five"]);

    // The window follows the caret by a row, and the row under it is counted
    // too once the caret leaves it behind.
    press(&mut app, Key::new(Code::Up));
    press(&mut app, Key::new(Code::Up));
    let (edge, rows) = shown(&mut app);
    assert!(edge.contains("↑2 ↓1"), "{edge}");
    assert_eq!(rows, ["three", "four"]);

    // At the first row nothing stands above the window.
    press(&mut app, Key::new(Code::Up));
    press(&mut app, Key::new(Code::Up));
    let (edge, rows) = shown(&mut app);
    assert!(edge.contains("↓3"), "{edge}");
    assert_eq!(rows, ["one", "two"]);

    // And down again is the end of the draft.
    for _ in 0..4 {
        press(&mut app, Key::new(Code::Down));
    }
    let (edge, rows) = shown(&mut app);
    assert!(edge.contains("↑3"), "{edge}");
    assert_eq!(rows, ["four", "five"]);

    // Every row in sight: the border has nothing to count.
    app.handle(
        Occurrence::Resize {
            width: 20,
            height: 21,
        },
        0,
    );
    let (edge, _) = shown(&mut app);
    assert!(!edge.contains('↑') && !edge.contains('↓'), "{edge}");
    assert!(text(&mut app).contains("one") && text(&mut app).contains("five"));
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

    // One press from the level a client opens at: the one that names calls.
    assert!(text(&mut app).contains("steps: a line for each call"));
}

#[test]
fn an_edited_draft_comes_back_to_the_composer() {
    let mut app = following();
    assert_eq!(app.focus(), Focus::Composer);

    app.handle(Occurrence::Edited(Ok("from editor\n".into())), 0);
    assert_eq!(app.focus(), Focus::Composer);
    assert!(text(&mut app).contains("from editor"));
}

#[test]
fn context_command_fetches_context_opens_editor_and_applies_edit() {
    let mut app = talked();
    kind(&mut app, "/context");
    let intents = enter(&mut app);
    let tag = match &intents[..] {
        [Intent::Send(Up::Context { tag, session })] if session == "root" => *tag,
        other => panic!("expected Up::Context, got {other:?}"),
    };

    let slots = vec![(
        lh_session::record::Source::record(1),
        lh_core::conversation::Message::text(lh_core::conversation::Role::User, "hello".into()),
    )];
    let intents = app.handle(
        Occurrence::Down(Down::Context {
            tag,
            session: "root".into(),
            base_seq: 3,
            slots: slots.clone(),
        }),
        10,
    );
    assert_eq!(
        intents,
        [Intent::EditContext {
            session: "root".into(),
            base_seq: 3,
            slots,
        }]
    );

    let entries = vec![lh_session::record::Entry::New(Box::new(
        lh_core::conversation::Message::text(
            lh_core::conversation::Role::User,
            "hello edited".into(),
        ),
    ))];
    let intents = app.handle(
        Occurrence::ContextEdited(lh_view::app::ContextEdit::Apply {
            session: "root".into(),
            base_seq: 3,
            entries: entries.clone(),
            summary: "1 changed".into(),
        }),
        20,
    );
    let edit_tag = match &intents[..] {
        [
            Intent::Send(Up::Edit {
                tag,
                session,
                base_seq,
                entries: sent,
            }),
        ] if session == "root" && *base_seq == 3 && sent == &entries => *tag,
        other => panic!("expected Up::Edit, got {other:?}"),
    };

    app.handle(Occurrence::Down(Down::Done { tag: edit_tag }), 30);
    assert!(text(&mut app).contains("edited: 1 changed"));
}

#[test]
fn context_command_refuses_when_empty_cancelled_or_offline() {
    let mut app = talked();

    kind(&mut app, "/context");
    let intents = enter(&mut app);
    let tag = match &intents[..] {
        [Intent::Send(Up::Context { tag, .. })] => *tag,
        other => panic!("expected Up::Context, got {other:?}"),
    };
    let intents = app.handle(
        Occurrence::Down(Down::Context {
            tag,
            session: "root".into(),
            base_seq: 1,
            slots: Vec::new(),
        }),
        10,
    );
    assert!(intents.is_empty());
    assert!(text(&mut app).contains("there is no conversation to edit yet"));

    let intents = app.handle(
        Occurrence::ContextEdited(lh_view::app::ContextEdit::Cancelled),
        20,
    );
    assert!(intents.is_empty());
    assert!(text(&mut app).contains("edit cancelled"));

    app.handle(Occurrence::Lost(None), 30);
    kind(&mut app, "/context");
    let intents = enter(&mut app);
    assert!(intents.is_empty(), "{intents:?}");
    assert!(text(&mut app).contains("not edited: there is no connection to lh yet"));
}
