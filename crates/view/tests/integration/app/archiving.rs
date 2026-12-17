//! Sessions put away: asked for from the palette or the list, and what
//! the app does once the owner says they are put away. A session put away
//! is marked, not moved: when the one on screen goes, another takes its
//! place, and the one put away stays on disk and behind the screen.
use super::{
    sessions::{brief, choose, known},
    *,
};

/// The owner's word that each of `ids` is now put away, as a changed Brief.
fn put_away(app: &mut App, ids: &[&str]) -> Vec<Intent> {
    let briefs = ids
        .iter()
        .map(|id| {
            let mut brief = brief(id, 1);
            brief.archived = true;
            brief
        })
        .collect();

    asked(known(app, briefs, 0))
}

/// The session an `Archive` among `intents` asks for.
fn archived(intents: &[Intent]) -> Option<&str> {
    intents.iter().find_map(|intent| match intent {
        Intent::Send(Up::Archive { session, .. }) => Some(session.as_str()),
        _ => None,
    })
}

fn leave(session: &str) -> Intent {
    Intent::Send(Up::Leave {
        session: session.into(),
    })
}

/// The owner's word that each of `sessions` and its tree is deleted.
fn deleted(app: &mut App, sessions: &[&str]) -> Vec<Intent> {
    let sessions = sessions.iter().map(|id| (*id).to_owned()).collect();

    asked(app.handle(Occurrence::Down(Down::Deleted { sessions }), 0))
}

#[test]
fn the_session_on_screen_is_put_away_and_the_one_before_it_is_shown() {
    let mut app = following();
    known(&mut app, vec![brief("root", 2), brief("other", 1)], 0);
    kind(&mut app, "kept");
    choose(&mut app, "other");

    kind(&mut app, "/archive");
    assert_eq!(archived(&enter(&mut app)), Some("other"));

    // Nothing changes until the owner says it is gone.
    assert_eq!(app.focus(), Focus::Composer);
    assert!(!text(&mut app).contains("kept"));

    // The one before it takes the screen, with its draft as it was left,
    // and no notice promises a way back.
    assert!(put_away(&mut app, &["other"]).is_empty());
    let screen = text(&mut app);
    assert!(screen.contains("kept"), "{screen}");
    assert!(!screen.contains("brings it back"), "{screen}");
    assert_eq!(app.session(), "root");
}

#[test]
fn going_back_reaches_a_session_that_was_put_away() {
    let mut app = following();
    known(
        &mut app,
        vec![brief("root", 3), brief("other", 2), brief("third", 1)],
        0,
    );
    choose(&mut app, "other");
    choose(&mut app, "third");

    // A session put away behind the screen is still one `o` goes back to:
    // an archived session is reachable.
    assert!(put_away(&mut app, &["other"]).is_empty());
    assert_eq!(app.session(), "third");
    press(&mut app, control('o'));
    assert_eq!(app.session(), "other");
}

#[test]
fn in_the_list_the_session_under_the_cursor_goes_and_the_list_stays() {
    let mut app = following();
    let briefs = vec![brief("root", 3), brief("other", 2), brief("third", 1)];
    known(&mut app, briefs, 0);

    // The key is the list's alone.
    kind(&mut app, "/");
    assert!(press(&mut app, control('x')).is_empty());
    press(&mut app, Key::new(Code::Esc));

    press(&mut app, control('s'));
    assert!(text(&mut app).contains("─ sessions ─"));

    kind(&mut app, "third");
    let asked = press(&mut app, control('x'));
    assert_eq!(archived(&asked), Some("third"));

    // It was never shown here, so there is nothing to leave.
    assert!(put_away(&mut app, &["third", "third/helper"]).is_empty());
    assert_eq!(app.focus(), Focus::Menu);

    // The query leaves nothing now; without it the others are listed.
    for _ in "third".chars() {
        press(&mut app, Key::new(Code::Backspace));
    }
    let screen = text(&mut app);
    assert!(
        screen.contains("other") && !screen.contains("third"),
        "{screen}"
    );

    // The one on screen goes from the list too, and the list stays open
    // over the first of what is left.
    kind(&mut app, "root");
    assert_eq!(archived(&press(&mut app, control('x'))), Some("root"));
    assert_eq!(
        put_away(&mut app, &["root"]),
        [Intent::Send(Up::Subscribe {
            session: "other".into(),
            after: None,
        })]
    );
    assert_eq!(app.session(), "other");
    assert_eq!(app.focus(), Focus::Menu);

    press(&mut app, Key::new(Code::Esc));
    assert!(border(&mut app).ends_with(" other ─"), "{}", text(&mut app));
}

/// The row of the notice the menu's border stands under.
fn over_border(app: &mut App) -> String {
    let screen = text(app);
    let rows: Vec<&str> = screen.lines().collect();

    rows[closes(&rows) - 1].to_owned()
}

#[test]
fn what_keeps_a_session_is_said_over_the_border() {
    let mut app = following();
    known(&mut app, vec![brief("root", 2), brief("other", 1)], 0);
    kind(&mut app, "half a thought");

    // A session with an unsent draft asks for confirmation instead of blocking.
    press(&mut app, control('s'));
    kind(&mut app, "root");
    assert!(press(&mut app, control('x')).is_empty());
    assert_eq!(app.focus(), Focus::Menu);
    assert!(
        text(&mut app).contains("archive and discard its unsent draft"),
        "{}",
        text(&mut app)
    );

    // Cancelling returns to `/sessions`; confirming sends `Up::Archive` and
    // keeps `/sessions` open. The draft it gave up is kept with the prompts
    // written before, as one nobody sent.
    press(&mut app, Key::new(Code::Esc));
    assert!(press(&mut app, control('x')).is_empty());
    let confirmed = enter(&mut app);
    assert!(
        matches!(
            confirmed.as_slice(),
            [Intent::Send(Up::Unsent { session, text }), Intent::Send(Up::Archive { session: archived, .. })]
                if session == "root" && text == "half a thought" && archived == "root"
        ),
        "{confirmed:?}"
    );
    assert_eq!(app.focus(), Focus::Menu);

    // An archive the owner refuses is said over the border, so a person sees
    // why and the session stays where it was. Archive no longer waits for a
    // session to stop, so the refusal here is one it can still give: a child.
    for _ in "root".chars() {
        press(&mut app, Key::new(Code::Backspace));
    }
    kind(&mut app, "other");
    let asked = press(&mut app, control('x'));
    let [Intent::Send(Up::Archive { tag, .. })] = asked[..] else {
        panic!("an archive, not {asked:?}");
    };

    app.handle(
        Occurrence::Down(Down::Failed {
            tag,
            error: lh_session::protocol::WireError {
                code: "NotARootSession".into(),
                summary: "not a root session".into(),
                detail: None,
            },
        }),
        0,
    );

    assert_eq!(over_border(&mut app), "not a root session");
    assert!(text(&mut app).contains("other"));
}

#[test]
fn with_no_session_left_a_new_one_is_made_and_shown() {
    let mut app = following();
    known(&mut app, vec![brief("root", 1), brief("root/helper", 1)], 0);

    let sent = deleted(&mut app, &["root", "root/helper"]);
    let [first, Intent::Send(Up::Create { tag, profile, .. })] = &sent[..] else {
        panic!("a leave and a create, not {sent:?}");
    };
    assert_eq!(*first, leave("root"));
    assert_eq!(profile, "");

    let made = Down::Created {
        tag: *tag,
        session: "fresh".into(),
    };
    assert_eq!(
        asked(app.handle(Occurrence::Down(made), 0)),
        [Intent::Send(Up::Subscribe {
            session: "fresh".into(),
            after: None
        })]
    );

    // The one that went is not kept behind the new one.
    press(&mut app, control('o'));
    assert!(text(&mut app).contains("no other session was shown yet"));
}

#[test]
fn archiving_a_child_session_tells_the_person_without_a_draft_confirmation() {
    let mut app = following();
    known(&mut app, vec![brief("root", 1), brief("root/helper", 1)], 0);

    // Switch to the child session and type an unsent draft.
    press(&mut app, control('s'));
    kind(&mut app, "helper");
    let _ = enter(&mut app);
    app.handle(head(0), 0);
    kind(&mut app, "child draft");

    // Archiving from the child session tells the user immediately without confirming.
    press(&mut app, control('s'));
    kind(&mut app, "helper");
    assert!(press(&mut app, control('x')).is_empty());
    assert_eq!(app.focus(), Focus::Menu);
    assert!(
        text(&mut app).contains("root/helper: an agent goes with the session that began it"),
        "{}",
        text(&mut app)
    );
    assert!(
        !text(&mut app).contains("discard its unsent draft"),
        "{}",
        text(&mut app)
    );
}
