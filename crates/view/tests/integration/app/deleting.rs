//! Sessions deleted: the confirmation, the key in the list, and what the
//! app says as the owner takes one out of the list and its files go.
use super::{
    sessions::{brief, choose, known},
    *,
};

fn deleted(app: &mut App, sessions: &[&str]) -> Vec<Intent> {
    let sessions = sessions.iter().map(|id| (*id).to_owned()).collect();

    asked(app.handle(Occurrence::Down(Down::Deleted { sessions }), 0))
}

/// The session a `Delete` among `intents` asks for.
fn deleting(intents: &[Intent]) -> Option<&str> {
    intents.iter().find_map(|intent| match intent {
        Intent::Send(Up::Delete { session, .. }) => Some(session.as_str()),
        _ => None,
    })
}

/// The tag a `Delete` among `intents` was asked under.
fn tag_of(intents: &[Intent]) -> u64 {
    intents
        .iter()
        .find_map(|intent| match intent {
            Intent::Send(Up::Delete { tag, .. }) => Some(*tag),
            _ => None,
        })
        .expect("a delete")
}

fn leave(session: &str) -> Intent {
    Intent::Send(Up::Leave {
        session: session.into(),
    })
}

#[test]
fn the_session_on_screen_is_deleted_after_a_confirmation() {
    let mut app = following();
    known(&mut app, vec![brief("root", 2), brief("other", 1)], 0);

    kind(&mut app, "/delete");
    assert!(enter(&mut app).is_empty());
    assert_eq!(app.focus(), Focus::Menu);
    assert!(text(&mut app).contains("delete its files and its agents'"));

    press(&mut app, Key::new(Code::Esc));
    assert!(text(&mut app).contains("commands"));
    press(&mut app, Key::new(Code::Esc));

    kind(&mut app, "/delete");
    enter(&mut app);
    let asked = enter(&mut app);
    assert_eq!(deleting(&asked), Some("root"));

    // Nothing changes until the owner says it is gone.
    assert!(text(&mut app).contains("root"));

    assert_eq!(
        deleted(&mut app, &["root"]),
        [
            leave("root"),
            Intent::Send(Up::Subscribe {
                session: "other".into(),
                after: None
            })
        ]
    );
    // The list lost it: what became of its files is the owner's to say, by
    // the tag the delete was asked under, and it has not said yet.
    let screen = text(&mut app);
    assert!(screen.contains("root removed from the list"), "{screen}");
    assert!(!screen.contains("files are gone"), "{screen}");
    assert!(!screen.contains("lh restore"), "{screen}");

    // The notice replaces everything on the right of the border while it
    // stands, so the session it switched to comes back when it has gone.
    let later = app.screen(3_000);
    let later: String = later
        .lines
        .iter()
        .map(Line::text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(later.contains("other"), "{later}");

    // This client's own delete, answered under its own tag, is done.
    app.handle(
        Occurrence::Down(Down::Done {
            tag: tag_of(&asked),
        }),
        0,
    );
    let screen = text(&mut app);
    assert!(
        screen.contains("root deleted: its files are gone"),
        "{screen}"
    );
    assert!(!screen.contains("removed from the list"), "{screen}");
}

#[test]
fn another_clients_delete_is_never_called_done_by_this_one() {
    // A list told of a delete it did not ask for.
    let mut app = following();
    known(&mut app, vec![brief("root", 2), brief("other", 1)], 0);
    deleted(&mut app, &["other"]);
    assert!(text(&mut app).contains("other removed from the list"));

    // Whatever tags come up the wire, none of them is this client's.
    for tag in [1, 2, 7] {
        app.handle(Occurrence::Down(Down::Done { tag }), 0);

        let screen = text(&mut app);
        assert!(!screen.contains("files are gone"), "tag {tag}: {screen}");
    }
}

#[test]
fn a_delete_that_fails_and_one_lost_with_the_connection_are_not_called_done() {
    let mut app = following();
    kind(&mut app, "/delete");
    enter(&mut app);
    let tag = tag_of(&enter(&mut app));

    // The connection went: no `Done` of that request can come, and none is
    // taken for one that did.
    app.handle(Occurrence::Lost(None), 0);
    app.handle(Occurrence::Down(Down::Done { tag }), 0);
    assert!(!text(&mut app).contains("files are gone"));

    // Nor is a request the owner refused, answered by its own tag.
    let mut app = following();
    kind(&mut app, "/delete");
    enter(&mut app);
    let tag = tag_of(&enter(&mut app));
    app.handle(
        Occurrence::Down(Down::Failed {
            tag,
            error: lh_session::protocol::WireError {
                code: "SessionRuns".into(),
                summary: "SessionRuns: stop it first".into(),
                detail: None,
            },
        }),
        0,
    );
    app.handle(Occurrence::Down(Down::Done { tag }), 0);

    let screen = text(&mut app);
    assert!(!screen.contains("files are gone"), "{screen}");
}

#[test]
fn in_the_list_the_session_under_the_cursor_is_deleted_and_the_list_stays() {
    let mut app = following();
    let briefs = vec![brief("root", 3), brief("other", 2), brief("third", 1)];
    known(&mut app, briefs, 0);

    // The key is the list's alone.
    kind(&mut app, "/");
    assert!(press(&mut app, control('d')).is_empty());
    press(&mut app, Key::new(Code::Esc));

    press(&mut app, control('s'));
    let screen = text(&mut app);
    assert!(screen.contains("─ sessions ─"), "{screen}");
    assert!(!screen.contains("ctrl+d"), "{screen}");

    kind(&mut app, "third");
    assert!(press(&mut app, control('d')).is_empty());
    assert_eq!(app.focus(), Focus::Menu);
    assert!(text(&mut app).contains("delete its files and its agents'"));

    let asked = enter(&mut app);
    assert_eq!(deleting(&asked), Some("third"));

    // It was never shown here, so there is nothing to leave; the list
    // stays open for the next.
    assert!(deleted(&mut app, &["third", "third/helper"]).is_empty());
    assert_eq!(app.focus(), Focus::Menu);

    for _ in "third".chars() {
        press(&mut app, Key::new(Code::Backspace));
    }
    let screen = text(&mut app);
    assert!(
        screen.contains("other") && !screen.contains("third"),
        "{screen}"
    );
}

#[test]
fn a_child_is_told_that_it_goes_with_its_session_without_a_confirmation() {
    let mut app = following();
    known(&mut app, vec![brief("root", 1), brief("root/helper", 1)], 0);

    press(&mut app, control('s'));
    kind(&mut app, "helper");
    assert!(press(&mut app, control('d')).is_empty());

    let screen = text(&mut app);
    assert!(
        screen.contains("root/helper: an agent goes with the session that began it"),
        "{screen}"
    );
    assert_eq!(app.focus(), Focus::Menu);
}

#[test]
fn a_draft_under_the_session_or_an_agent_confirms_before_leaving() {
    let mut app = following();
    known(&mut app, vec![brief("root", 2), brief("root/helper", 1)], 0);

    // The session on screen holds a draft: delete confirms and mentions it.
    kind(&mut app, "kept");
    press(&mut app, control('p'));
    kind(&mut app, "delete");
    assert!(enter(&mut app).is_empty());
    assert!(
        text(&mut app).contains("unsent draft"),
        "{}",
        text(&mut app)
    );
    // Its files go, and the draft among them: what was typed is kept with
    // the prompts written before.
    let sent = enter(&mut app);
    assert!(
        matches!(
            sent.as_slice(),
            [Intent::Send(Up::Unsent { session, text }), Intent::Send(Up::Delete { session: deleted, .. })]
                if session == "root" && text == "kept" && deleted == "root"
        ),
        "{sent:?}"
    );
    assert_eq!(app.focus(), Focus::Composer);

    // An agent beneath it holds a draft: both archive and delete confirm and mention it.
    let mut app = following();
    known(&mut app, vec![brief("root", 2), brief("root/helper", 1)], 0);
    choose(&mut app, "helper");
    kind(&mut app, "agent draft");
    choose(&mut app, "root");

    kind(&mut app, "/archive");
    assert!(enter(&mut app).is_empty());
    assert!(
        text(&mut app).contains("archive and discard its unsent draft"),
        "{}",
        text(&mut app)
    );
    let sent = enter(&mut app);
    assert!(
        matches!(
            sent.as_slice(),
            [Intent::Send(Up::Archive { session, .. })] if session == "root"
        ),
        "{sent:?}"
    );
    assert_eq!(app.focus(), Focus::Composer);

    kind(&mut app, "/delete");
    assert!(enter(&mut app).is_empty());
    assert!(
        text(&mut app).contains("unsent draft"),
        "{}",
        text(&mut app)
    );
    let sent = enter(&mut app);
    assert!(
        matches!(
            sent.as_slice(),
            [Intent::Send(Up::Delete { session, .. })] if session == "root"
        ),
        "{sent:?}"
    );
    assert_eq!(app.focus(), Focus::Composer);
}

#[test]
fn a_refusal_of_the_delete_reaches_the_status_line() {
    let mut app = following();
    kind(&mut app, "/delete");
    enter(&mut app);
    let asked = enter(&mut app);
    let [Intent::Send(Up::Delete { tag, .. })] = asked[..] else {
        panic!("a delete, not {asked:?}");
    };

    let error = "SessionRuns: stop it first".to_owned();
    app.handle(
        Occurrence::Down(Down::Failed {
            tag,
            error: lh_session::protocol::WireError {
                code: error.clone(),
                summary: error,
                detail: None,
            },
        }),
        0,
    );

    assert!(
        text(&mut app).contains("SessionRuns: stop it first"),
        "{}",
        text(&mut app)
    );
}

#[test]
fn deleting_the_last_session_makes_a_new_one_and_leaves_no_restore_hint() {
    let mut app = following();
    known(&mut app, vec![brief("root", 1), brief("root/helper", 1)], 0);

    let sent = deleted(&mut app, &["root", "root/helper"]);
    let [leave_root, Intent::Send(Up::Create { .. })] = &sent[..] else {
        panic!("a leave and a create, not {sent:?}");
    };
    assert_eq!(*leave_root, leave("root"));
    assert!(!text(&mut app).contains("lh restore"));
}

#[test]
fn the_palette_names_delete_and_the_session_list_title_does_not() {
    let mut app = following();

    press(&mut app, control('p'));
    kind(&mut app, "delete");
    assert!(text(&mut app).contains("delete"), "{}", text(&mut app));
    press(&mut app, Key::new(Code::Esc));

    press(&mut app, control('s'));
    let screen = text(&mut app);
    assert!(screen.contains("─ sessions ─"), "{screen}");
    assert!(!screen.contains("ctrl+d"), "{screen}");
}
