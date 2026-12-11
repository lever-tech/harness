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

/// The save a view sends after `text`, written from the draft it knows first:
/// the one with nothing in it.
fn saved(session: &str, text: &str, caret: usize) -> Intent {
    written(3, session, text, caret, 0)
}

/// A save under `tag`, written from the draft at `from`.
fn written(tag: u64, session: &str, text: &str, caret: usize, from: u64) -> Intent {
    Intent::Send(Up::Draft {
        tag,
        session: session.into(),
        text: text.into(),
        caret,
        from,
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

    // A client that goes takes nothing with it, and what is already on its
    // way is not said twice for having no answer yet.
    kind(&mut app, "and the second");
    let save = written(4, "other", "and the second", 14, 0);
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

/// A draft the owner says it holds, as the connection says: `by` wrote it,
/// under `revision`.
fn save_of(text: &str, caret: usize, revision: u64, by: &str) -> Occurrence {
    Occurrence::Down(Down::Event {
        session: "root".into(),
        event: Event::Draft {
            text: text.into(),
            caret,
            revision,
            by: by.into(),
        },
    })
}

/// The owner's answer to a save written from a draft it does not hold.
fn conflict(text: &str, caret: usize, revision: u64) -> Occurrence {
    Occurrence::Down(Down::DraftConflict {
        session: "root".into(),
        text: text.into(),
        caret,
        revision,
    })
}

/// An app that follows the empty session as another connection of it: what
/// `ME` saved is somebody else's save to this one.
fn following_as(client: &str) -> App {
    let mut app = App::new(
        "root".into(),
        client.into(),
        origin(),
        Env::default(),
        60,
        18,
    )
    .unwrap();

    app.open();
    app.handle(head(0), 0);
    app
}

/// Two connections of one session, typing at once, keep both of what they
/// typed: nobody's words are replaced under them.
#[test]
fn what_two_connections_typed_is_kept_by_both() {
    let other = "00000000000000bb";

    // One connection types and saves, and the owner keeps it.
    let mut mine = following();
    kind(&mut mine, "mine");
    assert_eq!(mine.flush(), [saved("root", "mine", 4)]);
    mine.handle(save_of("mine", 4, 1, ME), 0);
    assert_eq!(draft_rows(&mut mine), ["mine"]);

    // Another one, which never saw that draft, types and saves from none.
    let mut theirs = following_as(other);
    kind(&mut theirs, "theirs");
    assert_eq!(theirs.flush(), [saved("root", "theirs", 6)]);

    // Nothing is replaced: the owner says what it holds, and the two texts
    // are joined, the owner's first, as one step of the draft's undo — and
    // the join is saved at once, from the draft it was told of.
    assert_eq!(
        asked(theirs.handle(conflict("mine", 4, 1), 0)),
        [written(4, "root", "mine\n\ntheirs", 12, 1)]
    );
    assert_eq!(draft_rows(&mut theirs), ["mine", "theirs"]);
    assert!(
        text(&mut theirs).contains("draft changed elsewhere"),
        "the person is told what happened"
    );

    // The owner keeps the join under the next revision.
    theirs.handle(save_of("mine\n\ntheirs", 12, 2, other), SAVE_MS);

    // The first connection, which has nothing unsaved, takes the two: the
    // draft is one both of them see whole.
    mine.handle(save_of("mine\n\ntheirs", 12, 2, other), SAVE_MS * 2);
    assert_eq!(draft_rows(&mut mine), ["mine", "theirs"]);
    assert!(!text(&mut mine).contains("draft also changed elsewhere"));

    // One undo of the join leaves what that connection typed.
    press(&mut theirs, control('z'));
    assert_eq!(draft_rows(&mut theirs), ["theirs"]);
}

/// A draft another connection went on from is followed here: what this client
/// knew the owner held is what it still holds, so nothing is joined.
#[test]
fn a_continuation_of_the_shared_draft_is_taken_without_joining() {
    let other = "00000000000000bb";
    let mut mine = following();
    kind(&mut mine, "mine");
    assert_eq!(mine.flush(), [saved("root", "mine", 4)]);
    mine.handle(save_of("mine", 4, 1, ME), 0);

    // The other connection begins where this one left off, and types on.
    let mut theirs = following_as(other);
    theirs.handle(save_of("mine", 4, 1, ME), 0);
    assert_eq!(draft_rows(&mut theirs), ["mine"]);
    kind(&mut theirs, "!");
    assert_eq!(
        theirs.flush(),
        [written(3, "root", "mine!", 5, 1)],
        "written from the draft it went on from"
    );

    // The owner keeps it, and the first connection takes it as it stands: no
    // text of anyone's is added below another.
    mine.handle(save_of("mine!", 5, 2, other), SAVE_MS);
    assert_eq!(draft_rows(&mut mine), ["mine!"]);
    assert!(!text(&mut mine).contains("changed elsewhere"));
}

/// Nothing is left standing due while there is no connection: a client that
/// asked for a time always past would never rest.
#[test]
fn no_save_is_due_with_no_connection_and_one_comes_when_it_returns() {
    let mut app = following();
    kind(&mut app, "typed with nobody there");
    app.handle(Occurrence::Lost(None), 0);

    // Waiting for a moment that never comes is waiting for ever.
    assert_eq!(app.due(0), None);
    assert_eq!(app.due(SAVE_MS * 10), None);
    assert!(app.handle(Occurrence::Due, SAVE_MS * 10).is_empty());

    // A connection comes back: what was typed has a way to go, once.
    let found: Vec<Intent> = app
        .handle(Occurrence::Found, SAVE_MS * 11)
        .into_iter()
        .filter(|intent| matches!(intent, Intent::Send(Up::Draft { .. })))
        .collect();
    assert_eq!(
        found,
        [written(4, "root", "typed with nobody there", 23, 0)],
        "it goes once, at once"
    );
    assert_eq!(app.due(SAVE_MS * 11), None, "said once");
    assert!(app.handle(Occurrence::Due, SAVE_MS * 12).is_empty());
}

/// A save the owner does not keep is said, and saved again: what the owner
/// never took is not left only here.
#[test]
fn a_save_the_owner_did_not_keep_is_said_and_saved_again() {
    let mut app = following();
    kind(&mut app, "nowhere yet");

    let sent = app.handle(Occurrence::Due, SAVE_MS);
    let tag = sent
        .iter()
        .find_map(|intent| match intent {
            Intent::Send(Up::Draft { tag, .. }) => Some(*tag),
            _ => None,
        })
        .expect("a save");

    let again: Vec<Intent> = asked(app.handle(
        Occurrence::Down(Down::Failed {
            tag,
            error: lh_session::protocol::WireError::code("DraftUnwritable"),
        }),
        SAVE_MS,
    ))
    .into_iter()
    .filter(|intent| matches!(intent, Intent::Send(Up::Draft { .. })))
    .collect();

    assert!(
        text(&mut app).contains("draft not saved"),
        "SCREEN {:?}",
        text(&mut app)
    );
    assert_eq!(again.len(), 1, "{again:?}");
    assert!(matches!(
        &again[0],
        Intent::Send(Up::Draft { text: sent, .. }) if sent == "nowhere yet"
    ));
}

/// Leaving is one last save: what is typed goes before the client does.
#[test]
fn quitting_saves_the_draft_before_it_goes() {
    let mut app = following();
    kind(&mut app, "unsent");

    assert_eq!(
        press(&mut app, control('q')),
        [saved("root", "unsent", 6), Intent::Quit]
    );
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
