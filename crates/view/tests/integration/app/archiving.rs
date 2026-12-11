//! Sessions put away: asked for from the palette or the list, and what
//! the app does once the owner says they are gone.
use super::{
    sessions::{brief, choose, known},
    *,
};

fn gone(app: &mut App, sessions: &[&str]) -> Vec<Intent> {
    let sessions = sessions.iter().map(|id| (*id).to_owned()).collect();

    asked(app.handle(Occurrence::Down(Down::Gone { sessions }), 0))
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

    assert_eq!(gone(&mut app, &["other"]), [leave("other")]);

    let screen = text(&mut app);
    assert!(screen.contains("kept"), "{screen}");
    assert!(
        screen.contains("archived other: \"lh restore other\" brings it back"),
        "{screen}"
    );

    // It is not one to go back to.
    press(&mut app, control('o'));
    assert!(text(&mut app).contains("no other session was shown yet"));
}

#[test]
fn going_back_skips_a_session_that_was_put_away() {
    let mut app = following();
    known(
        &mut app,
        vec![brief("root", 3), brief("other", 2), brief("third", 1)],
        0,
    );
    choose(&mut app, "other");
    choose(&mut app, "third");

    assert_eq!(gone(&mut app, &["other"]), [leave("other")]);
    press(&mut app, control('o'));
    assert_eq!(app.session(), "root");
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
    assert!(gone(&mut app, &["third", "third/helper"]).is_empty());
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
        gone(&mut app, &["root"]),
        [
            leave("root"),
            Intent::Send(Up::Subscribe {
                session: "other".into(),
                after: None
            })
        ]
    );
    assert_eq!(app.focus(), Focus::Menu);

    press(&mut app, Key::new(Code::Esc));
    assert!(
        border(&mut app).starts_with("─ other "),
        "{}",
        text(&mut app)
    );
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

    // The owner keeps one in which something runs, and says so.
    for _ in "root".chars() {
        press(&mut app, Key::new(Code::Backspace));
    }
    kind(&mut app, "other");
    let asked = press(&mut app, control('x'));
    let [Intent::Send(Up::Archive { tag, .. })] = asked[..] else {
        panic!("an archive, not {asked:?}");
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

    assert_eq!(over_border(&mut app), "SessionRuns: stop it first");
    assert!(text(&mut app).contains("other"));
}

#[test]
fn with_no_session_left_a_new_one_is_made_and_shown() {
    let mut app = following();
    known(&mut app, vec![brief("root", 1), brief("root/helper", 1)], 0);

    let sent = gone(&mut app, &["root", "root/helper"]);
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
