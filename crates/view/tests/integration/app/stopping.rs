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
            children: false,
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
        children: false,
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
            session: "root".into(),
            children: false,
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
            session: "root".into(),
            children: false,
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
            children: false,
        })];
        if active {
            assert_eq!(press(&mut app, control('c')), stop);
        } else {
            assert!(press(&mut app, control('c')).is_empty());
        }
    }
}

fn queue_prompt(app: &mut App, seq: u64, id: u64, text: &str) {
    let record: Record = serde_json::from_value(serde_json::json!({
        "type": "input",
        "id": id,
        "client": ME,
        "key": id,
        "text": text,
        "at_ms": 1,
    }))
    .unwrap();
    app.handle(
        event(Event::Record {
            seq,
            record: Arc::new(record),
        }),
        0,
    );
}

fn withdrawn_record(app: &mut App, seq: u64, inputs: Vec<u64>) {
    app.handle(
        event(Event::Record {
            seq,
            record: Arc::new(Record::Withdrawn { inputs }),
        }),
        0,
    );
}

fn child_running(app: &mut App, phase: Option<Phase>) {
    let child = lh_session::roster::Brief {
        id: "root/worker".into(),
        saved: true,
        name: None,
        profile: "child".into(),
        model: "m".into(),
        turns: 1,
        usage: Default::default(),
        context_tokens: None,
        context_used: None,
        active_ms: 1,
        phase,
        call: None,
        ended: None,
        seen: None,
        fault: None,
    };
    app.handle(
        Occurrence::Down(Down::Briefs {
            briefs: vec![child],
        }),
        0,
    );
}

/// Pressing Enter on an empty draft with a queued message force-sends it.
#[test]
fn enter_on_empty_draft_with_queued_prompt_steers() {
    let mut app = following();
    running(&mut app);

    // Empty draft + empty queue does nothing.
    assert!(enter(&mut app).is_empty());

    // Queue a prompt, then press Enter on empty draft -> Up::Steer.
    queue_prompt(&mut app, 0, 1, "do this instead");
    assert_eq!(
        enter(&mut app),
        [Intent::Send(Up::Steer {
            session: "root".into(),
        })]
    );

    // Disconnected refuses locally.
    app.handle(Occurrence::Lost(None), 0);
    assert!(enter(&mut app).is_empty());
    assert!(text(&mut app).contains("not sent: there is no connection to lh yet"));
}

/// Repeated Ctrl+C unwinds queued messages one by one (move to draft, then
/// delete), then stops primary only, then stops running children too.
#[test]
fn staged_ctrl_c_unwinds_queue_then_primary_then_children() {
    let mut app = following();
    running(&mut app);
    child_running(&mut app, Some(Phase::Generating));
    queue_prompt(&mut app, 0, 1, "first queued");
    queue_prompt(&mut app, 1, 2, "second queued");

    // 1. Withdraws latest queued message (2) and moves it to draft for editing.
    assert_eq!(
        press(&mut app, control('c')),
        [Intent::Send(Up::Withdraw {
            session: "root".into(),
            inputs: vec![2],
        })]
    );
    withdrawn_record(&mut app, 2, vec![2]);
    assert!(text(&mut app).contains("second queued"));

    // 2. Deletes the withdrawn message from draft without touching queue (1).
    assert!(press(&mut app, control('c')).is_empty());
    assert!(!text(&mut app).contains("second queued"));

    // 3. Reverts the next queued message (1) into draft.
    assert_eq!(
        press(&mut app, control('c')),
        [Intent::Send(Up::Withdraw {
            session: "root".into(),
            inputs: vec![1],
        })]
    );
    withdrawn_record(&mut app, 3, vec![1]);
    assert!(text(&mut app).contains("first queued"));

    // 4. Deletes it from draft; primary is still running.
    assert!(press(&mut app, control('c')).is_empty());
    assert!(!text(&mut app).contains("first queued"));

    // 5. Queue is empty: stops ONLY primary agent, not children.
    assert_eq!(
        press(&mut app, control('c')),
        [Intent::Send(Up::Stop {
            session: "root".into(),
            children: false,
        })]
    );

    // 6. Another Ctrl+C while primary is still stopping stops children too.
    assert_eq!(
        press(&mut app, control('c')),
        [Intent::Send(Up::Stop {
            session: "root".into(),
            children: true,
        })]
    );

    // Also works when primary has already finished stopping and only child runs.
    app.handle(
        event(Event::Status {
            status: None,
            runtime: Default::default(),
        }),
        0,
    );
    assert_eq!(
        press(&mut app, control('c')),
        [Intent::Send(Up::Stop {
            session: "root".into(),
            children: true,
        })]
    );

    // Once child finishes too, Ctrl+C does nothing.
    child_running(&mut app, None);
    assert!(press(&mut app, control('c')).is_empty());
}
