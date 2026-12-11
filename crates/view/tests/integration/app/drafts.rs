//! What the person typed and did not send, as the owner keeps it: saved a
//! moment after the last edit, at once when the view or the client is left,
//! and taken back where nothing of this client's is unsaved.
use super::*;
use lh_view::app::SAVE_MS;

/// The session list: `other` chosen, as the list does.
fn choose(app: &mut App, words: &str) -> Vec<Intent> {
    crate::app::sessions::known(
        app,
        vec![
            crate::app::sessions::brief("root", 2),
            crate::app::sessions::brief("other", 1),
        ],
        0,
    );
    crate::app::sessions::choose(app, words)
}

/// What following a session asks.
fn subscribe(session: &str) -> Intent {
    Intent::Send(Up::Subscribe {
        session: session.into(),
        after: None,
    })
}

/// The save a view sends after `text`, under its first count.
fn saved(session: &str, text: &str, caret: usize) -> Intent {
    Intent::Send(Up::Draft {
        tag: 3,
        session: session.into(),
        text: text.into(),
        caret,
        revision: 1,
    })
}

/// The draft the owner says a session holds.
fn held(text: &str, caret: usize) -> Occurrence {
    let session = "root".to_owned();

    Occurrence::Down(Down::Event {
        session,
        event: Event::Draft {
            text: text.into(),
            caret,
            revision: 4,
            // Not this client's: another connection saved it.
            by: "00000000000000bb".into(),
        },
    })
}

#[test]
fn what_is_typed_is_saved_once_the_person_stops_and_once_only() {
    let mut app = following();

    kind(&mut app, "half a thought");
    // The save is a moment after the last key, and not before it.
    assert!(app.handle(Occurrence::Due, SAVE_MS - 1).is_empty());

    let at = SAVE_MS - 1;
    assert_eq!(app.due(at), Some(SAVE_MS));
    assert_eq!(
        app.handle(Occurrence::Due, SAVE_MS),
        [saved("root", "half a thought", 14)]
    );

    // Nothing more is typed: nothing more is sent.
    assert_eq!(app.due(SAVE_MS), None);
    assert!(app.handle(Occurrence::Due, SAVE_MS * 2).is_empty());
}

/// A run of typing is saved as it goes: the save falls a moment after the
/// edit that began it, whatever came after, so no more than that moment of
/// what is typed is ever unsaved.
#[test]
fn what_is_typed_in_a_run_is_saved_as_it_goes() {
    let mut app = following();

    kind(&mut app, "one");
    assert!(app.handle(Occurrence::Due, 200).is_empty());
    kind(&mut app, " two");

    // The save the first key set is due, and carries what was typed since.
    assert_eq!(
        app.handle(Occurrence::Due, 300),
        [saved("root", "one two", 7)]
    );
    assert_eq!(app.due(300), None, "nothing is left unsaved");
}

#[test]
fn leaving_a_session_or_the_client_saves_at_once() {
    let mut app = following();
    kind(&mut app, "for the first");

    // Another session takes the screen: the draft is the owner's first.
    assert_eq!(
        choose(&mut app, "other"),
        [saved("root", "for the first", 13), subscribe("other")]
    );

    // A client that goes takes nothing with it.
    kind(&mut app, "and the second");
    let save = Intent::Send(Up::Draft {
        tag: 4,
        session: "other".into(),
        text: "and the second".into(),
        caret: 14,
        revision: 1,
    });
    assert_eq!(app.flush(), [save]);
    assert!(app.flush().is_empty(), "nothing is saved twice");
}

#[test]
fn an_empty_draft_takes_what_the_owner_holds_and_one_with_text_keeps_its_own() {
    // A composer nobody typed in is where the person left the draft: the
    // owner's is taken, caret and all.
    let mut app = following();
    assert!(asked(app.handle(held("half a thought", 4), 0)).is_empty());
    assert_eq!(draft_rows(&mut app), ["half a thought"]);
    assert_eq!(app.due(0), None, "what was taken is the owner's already");

    // What is typed here is not replaced under the person: the owner is told
    // that its draft was not taken.
    let mut app = following();
    kind(&mut app, "mine");
    assert!(asked(app.handle(held("theirs", 0), 0)).is_empty());
    assert_eq!(draft_rows(&mut app), ["mine"]);
    assert!(text(&mut app).contains("draft also changed elsewhere"));

    // A save of this client's own is the answer to it, and no change.
    let mut app = following();
    kind(&mut app, "mine");
    let echo = Occurrence::Down(Down::Event {
        session: "root".into(),
        event: Event::Draft {
            text: "mine".into(),
            caret: 4,
            revision: 1,
            by: ME.into(),
        },
    });
    assert!(asked(app.handle(echo, 0)).is_empty());
    assert_eq!(draft_rows(&mut app), ["mine"]);
    assert!(!text(&mut app).contains("draft also changed elsewhere"));

    // And it is on the owner's disk: nothing more is saved.
    assert!(app.handle(Occurrence::Due, SAVE_MS * 2).is_empty());
}

/// What is typed in the draft now, as its rows show it: the rows under the
/// border, without the empty ones below it.
fn draft_rows(app: &mut App) -> Vec<String> {
    let screen = text(app);
    let rows: Vec<&str> = screen.lines().collect();
    let at = rows
        .iter()
        .rposition(|row| row.contains('─'))
        .expect("a border");

    rows[at + 1..]
        .iter()
        .map(|row| row.trim_end().to_owned())
        .filter(|row| !row.is_empty())
        .collect()
}

/// A rewind gives the prompt back where the person is now: it becomes an
/// empty draft, and follows what is typed there rather than replacing it.
#[test]
fn a_rewound_prompt_follows_what_is_typed_now() {
    let mut app = talked();

    // What waits in the draft is the person's, and a rewind is no reason to
    // take it away.
    kind(&mut app, "half a thought");
    press(&mut app, control('p'));
    kind(&mut app, "rewind");
    press(&mut app, Key::new(Code::Tab));
    assert!(enter(&mut app).is_empty(), "the rewind is confirmed first");
    enter(&mut app);

    app.handle(
        recorded(8, serde_json::json!({"type": "rewind", "to": 4})),
        0,
    );

    // What was typed is still there, and the prompt the rewind gave back
    // follows it a blank line below, said over the border.
    let shown = text(&mut app);
    assert!(
        shown.contains("half a thought\n\ntwo\nlines"),
        "SCREEN {shown:?}"
    );
    assert!(
        shown.contains("rewound: added after the draft"),
        "{shown:?}"
    );

    // One undo takes it back, and leaves what was typed.
    press(&mut app, control('z'));
    let shown = text(&mut app);
    assert!(shown.contains("half a thought"), "{shown:?}");
    assert!(!shown.contains("two"), "{shown:?}");
}
