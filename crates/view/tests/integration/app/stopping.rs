//! Stop and leave are driven through the same keys a terminal sends.
use super::*;

/// Give the app the owner's live-turn status without a question.
fn running(app: &mut App) {
    let [status, _] = asking("pending");
    app.handle(status, 0);
}

/// Clearing is an editor action even while the session runs.
#[test]
fn ctrl_c_clears_the_draft_without_stopping_and_up_recalls_it() {
    for active in [false, true] {
        let mut app = following();
        if active {
            running(&mut app);
        }
        kind(&mut app, "keep this draft");

        assert!(press(&mut app, control('c')).is_empty());
        assert!(!text(&mut app).contains("keep this draft"));
        assert!(!text(&mut app).contains("ctrl+c again leaves"));

        assert!(press(&mut app, Key::new(Code::Up)).is_empty());
        assert!(text(&mut app).contains("keep this draft"));
        assert_eq!(
            enter(&mut app),
            [Intent::Send(Up::Prompt {
                session: "root".into(),
                key: 1,
                text: "keep this draft".into(),
                load: Vec::new(),
            })]
        );
    }
}

/// An empty draft cancels work, never arms an idle exit.
#[test]
fn ctrl_c_with_an_empty_draft_stops_the_running_turn_each_time() {
    let mut app = following();
    running(&mut app);
    let stop = [Intent::Send(Up::Stop {
        session: "root".into(),
    })];

    assert_eq!(press(&mut app, control('c')), stop);
    assert_eq!(press(&mut app, control('c')), stop);
    assert!(!text(&mut app).contains("ctrl+c again leaves"));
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
    assert!(!text(&mut app).contains("ctrl+c again leaves"));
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

/// Owner updates and resizes are not intervening keys.
#[test]
fn two_consecutive_idle_ctrl_c_keys_leave_from_draft_or_history() {
    for history in [false, true] {
        let mut app = following();
        if history {
            kind(&mut app, "not cleared in history");
            press(&mut app, Key::new(Code::Esc));
        }

        assert!(press(&mut app, control('c')).is_empty());
        assert!(text(&mut app).contains("ctrl+c again leaves; the session goes on"));
        app.handle(
            Occurrence::Resize {
                width: 60,
                height: 20,
            },
            100,
        );
        app.handle(event(Event::Status(None)), 200);
        assert_eq!(press(&mut app, control('c')), [Intent::Quit]);
    }
}

/// An intervening key, including a chord prefix, forgets the first stop.
#[test]
fn any_other_key_makes_the_next_idle_ctrl_c_ask_again() {
    let mut app = following();
    press(&mut app, Key::new(Code::Esc));
    assert!(press(&mut app, control('c')).is_empty());

    assert!(press(&mut app, char('g')).is_empty());
    assert!(!text(&mut app).contains("ctrl+c again leaves"));
    assert!(press(&mut app, control('c')).is_empty());
    assert!(text(&mut app).contains("ctrl+c again leaves; the session goes on"));
    assert_eq!(press(&mut app, control('c')), [Intent::Quit]);
}

/// The second key leaves only while the screen still says that it will.
#[test]
fn a_ctrl_c_after_the_notice_is_gone_asks_again() {
    let mut app = following();
    assert!(asked(app.handle(Occurrence::Key(control('c')), 0)).is_empty());

    assert!(asked(app.handle(Occurrence::Key(control('c')), 6_000)).is_empty());
    assert!(text(&mut app).contains("ctrl+c again leaves; the session goes on"));

    app.handle(
        Occurrence::Down(Down::Failed {
            tag: 99,
            error: "cannot do that".into(),
        }),
        6_100,
    );
    assert!(asked(app.handle(Occurrence::Key(control('c')), 6_200)).is_empty());
    assert_eq!(
        app.handle(Occurrence::Key(control('c')), 6_300),
        [Intent::Quit]
    );
}
