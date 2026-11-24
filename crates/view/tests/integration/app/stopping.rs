//! Stop and leave are driven through the same keys a terminal sends.
use super::*;

/// Give the app the owner's live-turn status without a question.
fn running(app: &mut App) {
    let [status, _] = asking("pending");
    app.handle(status, 0);
}

/// The draft is the person's: a stop leaves it where it was.
#[test]
fn ctrl_c_stops_the_turn_and_keeps_the_draft() {
    for active in [false, true] {
        let mut app = following();
        if active {
            running(&mut app);
        }
        kind(&mut app, "keep this draft");

        let stop = [Intent::Send(Up::Stop {
            session: "root".into(),
        })];

        if active {
            assert_eq!(press(&mut app, control('c')), stop);
        } else {
            assert!(press(&mut app, control('c')).is_empty());
        }
        assert!(text(&mut app).contains("keep this draft"));

        assert_eq!(
            enter(&mut app),
            [Intent::Send(Up::Prompt {
                tag: 3,
                session: "root".into(),
                key: 1,
                text: "keep this draft".into(),
                load: Vec::new(),
            })]
        );
    }
}

/// An empty draft cancels work, and asks nothing of the person.
#[test]
fn ctrl_c_with_an_empty_draft_stops_the_running_turn_each_time() {
    let mut app = following();
    running(&mut app);
    let stop = [Intent::Send(Up::Stop {
        session: "root".into(),
    })];

    assert_eq!(press(&mut app, control('c')), stop);
    assert_eq!(press(&mut app, control('c')), stop);
    assert!(!text(&mut app).contains("leaves"));
}

/// A client that has just attached does not know yet whether a turn runs.
#[test]
fn ctrl_c_before_the_session_is_followed_stops_whatever_runs() {
    let mut app = app();
    app.open();

    assert_eq!(
        press(&mut app, control('c')),
        [Intent::Send(Up::Stop {
            session: "root".into()
        })]
    );
}

/// History never clears the draft left below it.
#[test]
fn ctrl_c_in_history_stops_work_without_touching_the_draft() {
    let mut app = following();
    running(&mut app);
    kind(&mut app, "still here");
    press(&mut app, Key::new(Code::Esc));

    assert_eq!(
        press(&mut app, control('c')),
        [Intent::Send(Up::Stop {
            session: "root".into()
        })]
    );
    assert!(text(&mut app).contains("still here"));
    assert_eq!(app.focus(), Focus::History);
}

/// With nothing to stop, Ctrl+C neither leaves nor says that it would: the
/// way out has keys of its own.
#[test]
fn an_idle_ctrl_c_neither_leaves_nor_warns() {
    for history in [false, true] {
        let mut app = following();
        kind(&mut app, "not cleared");
        if history {
            press(&mut app, Key::new(Code::Esc));
        }

        assert!(press(&mut app, control('c')).is_empty());
        assert!(!text(&mut app).contains("leaves"));

        // Another session's news and a resize are no intervening key, and
        // twice in a row is no way out either.
        app.handle(
            Occurrence::Resize {
                width: 60,
                height: 20,
            },
            100,
        );
        app.handle(
            event(Event::Status {
                status: None,
                runtime: Default::default(),
            }),
            200,
        );
        assert!(press(&mut app, control('c')).is_empty());
        assert!(!text(&mut app).contains("leaves"));

        // The draft is still there; leaving is a key of its own.
        assert!(text(&mut app).contains("not cleared"));
        if history {
            assert_eq!(press(&mut app, char('q')), [Intent::Quit]);
        }
        assert_eq!(press(&mut app, control('q')), [Intent::Quit]);
    }
}

/// Ctrl+U is the draft's alone: it empties it and stops nothing, a turn
/// running or not. Ctrl+C is still what stops one.
#[test]
fn ctrl_u_empties_the_draft_and_stops_nothing() {
    for active in [false, true] {
        let mut app = following();
        if active {
            running(&mut app);
        }
        kind(&mut app, "an unsent line");
        press(&mut app, control('j'));
        kind(&mut app, "and a second");

        assert!(press(&mut app, control('u')).is_empty());
        let cleared = text(&mut app);
        assert!(!cleared.contains("an unsent line"), "{cleared}");
        assert!(!cleared.contains("and a second"), "{cleared}");

        // The turn is where it was: only Ctrl+C is what stops it.
        let stop = [Intent::Send(Up::Stop {
            session: "root".into(),
        })];
        if active {
            assert_eq!(press(&mut app, control('c')), stop);
        } else {
            assert!(press(&mut app, control('c')).is_empty());
        }
    }
}
