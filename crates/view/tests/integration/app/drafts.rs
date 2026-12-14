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

/// The saves `intents` sends, with the text, caret and draft they carry.
fn saves(intents: Vec<Intent>) -> Vec<(String, usize, u64)> {
    intents
        .into_iter()
        .filter_map(|intent| match intent {
            Intent::Send(Up::Draft {
                text, caret, from, ..
            }) => Some((text, caret, from)),
            _ => None,
        })
        .collect()
}

/// What the screen says of a session at `now`, once what was said a while
/// ago has gone.
fn text_at(app: &mut App, now: u64) -> String {
    let lines: Vec<String> = app.screen(now).lines.iter().map(Line::text).collect();

    lines.join("\n")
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

/// Two drafts are put together by their own words, so that nothing of
/// anyone's is dropped: what is typed stands where the owner's says a part of
/// it, the owner's is taken where it says what is typed, and the two are
/// joined where neither says the other.
#[test]
fn a_draft_held_elsewhere_and_one_typed_here_meet_by_their_own_words() {
    // What is typed begins with the owner's: the owner's is no news, what is
    // typed stands, and it is saved from the revision named.
    let mut app = following();
    kind(&mut app, "mine and more");
    assert_eq!(
        saves(app.handle(conflict("mine", 4, 7), 0)),
        [("mine and more".into(), 13, 7)]
    );
    assert_eq!(draft_rows(&mut app), ["mine and more"]);
    assert!(
        !text(&mut app).contains("changed elsewhere"),
        "nothing was put anywhere"
    );

    // What the owner holds already says what is typed: it is taken whole,
    // with the caret the owner has in it, and there is nothing to save. A key
    // typed now lands where the owner left the caret.
    let mut app = following();
    kind(&mut app, "mine");
    assert!(saves(app.handle(conflict("mine, and more", 6, 7), 0)).is_empty());
    assert_eq!(draft_rows(&mut app), ["mine, and more"]);
    assert!(
        app.handle(Occurrence::Due, SAVE_MS).is_empty(),
        "nothing to save"
    );
    kind(&mut app, "!");
    assert_eq!(draft_rows(&mut app), ["mine, !and more"]);

    // Neither says the other: both are kept, the owner's first, and the
    // caret stays where it was in what the person typed.
    let mut app = following();
    kind(&mut app, "theirs");
    assert_eq!(
        saves(app.handle(conflict("mine", 4, 7), 0)),
        [("mine\n\ntheirs".into(), 12, 7)]
    );
    assert_eq!(draft_rows(&mut app), ["mine", "theirs"]);
    assert!(text(&mut app).contains("both are kept"));

    // The caret is the person's own, moved down by what was put above it: a
    // key typed now lands at the end of what they wrote, and one undo takes
    // the whole join back with nothing of theirs lost.
    kind(&mut app, "!");
    assert_eq!(draft_rows(&mut app), ["mine", "theirs!"]);

    let mut app = following();
    kind(&mut app, "theirs");
    app.handle(conflict("mine", 4, 7), 0);
    press(&mut app, control('z'));
    assert_eq!(draft_rows(&mut app), ["theirs"]);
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
    assert!(
        again.is_empty(),
        "not in the same breath: it waits before it is tried again"
    );
    assert!(
        app.handle(Occurrence::Due, SAVE_MS + 999).is_empty(),
        "not before its time"
    );
    assert_eq!(
        saves(app.handle(Occurrence::Due, SAVE_MS + 1_000)),
        [("nowhere yet".into(), 11, 0)],
        "and again a second later"
    );
}

/// A draft another connection replaced is taken with a word of where the one
/// it replaced went; one it went on from is taken in silence.
#[test]
fn a_replaced_draft_is_taken_with_a_word_and_a_continuation_without_one() {
    let other = "00000000000000bb";
    let mut app = following();
    app.handle(save_of("mine", 4, 1, other), 0);
    assert_eq!(draft_rows(&mut app), ["mine"]);

    // Another connection saved something that says nothing of what was held:
    // the owner took the old text to recall before it took this.
    app.handle(save_of("theirs, wholly", 0, 2, other), 0);
    assert_eq!(draft_rows(&mut app), ["theirs, wholly"]);
    // As much of the word as the row holds, and the mark where it was cut:
    // the notice keeps a space from the rule, which is a column of its own,
    // and the whole of it is in the log.
    let shown = text(&mut app);
    let said = shown
        .lines()
        .find(|row| row.contains("draft changed elsewhere"))
        .expect("the word stands on the border");
    assert!(
        said.trim_end()
            .ends_with("draft changed elsewhere; the previous one is in reca… root"),
        "SCREEN {shown:?}"
    );

    // One that goes on from what is held says nothing: nothing was replaced.
    app.handle(save_of("theirs, wholly and more", 0, 3, other), 0);
    assert_eq!(draft_rows(&mut app), ["theirs, wholly and more"]);
    let later = text_at(&mut app, 60_000);
    assert!(
        !later.contains("draft changed elsewhere"),
        "a continuation says nothing: {later:?}"
    );
}

/// A save the owner keeps refusing is tried again, further apart each time,
/// and said to be here alone when it is given up — until the person types
/// again, which is a new save of new words.
#[test]
fn a_save_the_owner_keeps_refusing_backs_off_and_says_the_draft_is_only_here() {
    let mut app = following();
    kind(&mut app, "nowhere at all");

    let mut now = SAVE_MS;
    for (attempt, wait) in [1_000u64, 2_000, 4_000, 8_000].into_iter().enumerate() {
        let intents = app.handle(Occurrence::Due, now);
        let tag = intents
            .iter()
            .find_map(|intent| match intent {
                Intent::Send(Up::Draft { tag, .. }) => Some(*tag),
                _ => None,
            })
            .unwrap_or_else(|| panic!("attempt {} sends a save: {intents:?}", attempt + 1));

        let answer = app.handle(
            Occurrence::Down(Down::Failed {
                tag,
                error: lh_session::protocol::WireError::code("DraftUnwritable"),
            }),
            now,
        );
        assert!(answer.is_empty(), "nothing is retried in the same breath");
        assert!(
            saves(app.handle(Occurrence::Due, now + wait - 1)).is_empty(),
            "not before {wait}ms have passed"
        );
        now += wait;
    }

    // The fifth try is the last: what the owner keeps refusing is said to be
    // here alone rather than asked again for ever.
    let intents = app.handle(Occurrence::Due, now);
    let tag = intents
        .iter()
        .find_map(|intent| match intent {
            Intent::Send(Up::Draft { tag, .. }) => Some(*tag),
            _ => None,
        })
        .expect("the fifth save");
    app.handle(
        Occurrence::Down(Down::Failed {
            tag,
            error: lh_session::protocol::WireError::code("DraftUnwritable"),
        }),
        now,
    );
    let said = text_at(&mut app, now + 1);
    assert!(
        said.contains("draft is kept only here"),
        "the person is told where the draft is: {said:?}"
    );
    assert!(
        saves(app.handle(Occurrence::Due, now + 600_000)).is_empty(),
        "given up"
    );

    // Typing again is a new save of new words: it goes at once.
    kind(&mut app, "!");
    assert_eq!(
        saves(app.handle(Occurrence::Due, now + SAVE_MS)),
        [("nowhere at all!".into(), 15, 0)]
    );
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

/// A prompt the owner's recall holds is the person's there, and a rewind
/// leaves what they have typed alone rather than replacing it.
#[test]
fn a_rewound_prompt_the_recall_holds_leaves_what_is_typed_where_it_is() {
    let mut app = talked();

    // The owner recalls the prompt the rewind gives back.
    let prompts = vec![lh_session::protocol::Recalled::sent("two\nlines")];
    app.handle(Occurrence::Down(Down::Recall { tag: 9, prompts }), 0);

    // What waits in the draft is the person's, and a rewind is no reason to
    // take it away.
    kind(&mut app, "half a thought");
    press(&mut app, control('p'));
    kind(&mut app, "timeline");
    enter(&mut app);
    // The point the conversation stands before, confirmed.
    press(&mut app, Key::new(Code::Up));
    let asked = enter(&mut app);
    let to = asked
        .iter()
        .find_map(|intent| match intent {
            Intent::Send(Up::Rewind { to, .. }) => Some(*to),
            _ => None,
        })
        .unwrap_or_else(|| panic!("a rewind is asked for: {asked:?}"));
    assert_eq!(to, 4, "the point before the second prompt: {asked:?}");

    app.handle(
        recorded(8, serde_json::json!({"type": "rewind", "to": to})),
        0,
    );

    // What was typed is still there, word for word, and the prompt the rewind
    // gave back is in recall, said over the border: the owner recalled it, so
    // recall holds it.
    let shown = text(&mut app);
    assert!(shown.contains("half a thought"), "SCREEN {shown:?}");
    assert!(!shown.contains("two"), "{shown:?}");
    assert!(shown.contains("the prompt is in recall"), "{shown:?}");
}

/// A prompt past the owner's recall window is nowhere else: it follows what
/// is typed, as text that was never sent does, and no notice says recall
/// holds it.
#[test]
fn a_rewound_prompt_the_recall_does_not_hold_follows_what_is_typed() {
    let mut app = talked();

    // The owner recalls one prompt, and it is not this one.
    let prompts = vec![lh_session::protocol::Recalled::sent("something else")];
    app.handle(Occurrence::Down(Down::Recall { tag: 9, prompts }), 0);

    kind(&mut app, "half a thought");
    press(&mut app, control('p'));
    kind(&mut app, "timeline");
    enter(&mut app);
    press(&mut app, Key::new(Code::Up));
    let asked = enter(&mut app);
    let to = asked
        .iter()
        .find_map(|intent| match intent {
            Intent::Send(Up::Rewind { to, .. }) => Some(*to),
            _ => None,
        })
        .unwrap_or_else(|| panic!("a rewind is asked for: {asked:?}"));
    assert_eq!(to, 4, "the point before the second prompt: {asked:?}");

    app.handle(
        recorded(8, serde_json::json!({"type": "rewind", "to": to})),
        0,
    );

    // Both are the person's: what was typed, and the prompt the rewind gave
    // back a blank line below it.
    let shown = text(&mut app);
    assert!(
        shown.contains("half a thought\n\ntwo\nlines"),
        "SCREEN {shown:?}"
    );
    assert!(
        shown.contains("rewound: added after the draft"),
        "{shown:?}"
    );
    assert!(!shown.contains("the prompt is in recall"), "{shown:?}");
}
