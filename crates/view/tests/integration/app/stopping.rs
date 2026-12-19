//! Stop and leave are driven through the same keys a terminal sends.
use super::*;
use lh_core::time::Wall;
use lh_front::width::columns;

/// Give the app the owner's live-turn status without a question.
fn running(app: &mut App) {
    let [status, _] = asking("pending");
    app.handle(status, 0);
}

/// The display column where `word` first stands on `row`.
fn column_of(row: &str, word: &str) -> usize {
    columns(&row[..row.find(word).expect("the word is on the row")])
}

/// Ctrl+C clears a non-empty typed draft first (undoable via Ctrl+Z), and a
/// subsequent Ctrl+C stops the running turn.
#[test]
fn ctrl_c_clears_typed_draft_before_stopping_and_undo_restores_it() {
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

        // Step 0: first Ctrl+C clears the draft without stopping the turn,
        // and what it took is kept as a prompt nobody sent.
        let cleared = press(&mut app, control('c'));
        assert!(
            matches!(
                cleared.as_slice(),
                [Intent::Send(Up::Unsent { session, text })]
                    if session == "root" && text == "keep this draft"
            ),
            "{cleared:?}"
        );
        assert!(!text(&mut app).contains("keep this draft"));

        // Step 1: second Ctrl+C with an empty draft stops an active turn.
        if active {
            assert_eq!(press(&mut app, control('c')), stop);
        } else {
            assert!(press(&mut app, control('c')).is_empty());
        }

        // Undo brings back the cleared draft whole.
        press(&mut app, control('z'));
        assert!(text(&mut app).contains("keep this draft"));
        assert_eq!(
            enter(&mut app),
            [Intent::Send(Up::Prompt {
                tag: 3,
                session: "root".into(),
                key: 1,
                text: "keep this draft".into(),
                load: Vec::new(),
                files: Vec::new(),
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

/// Ctrl+C in the draft clears a non-empty draft before stopping work.
#[test]
fn ctrl_c_clears_the_draft_first_then_stops_work() {
    let mut app = following();
    running(&mut app);
    kind(&mut app, "still here");

    let cleared = press(&mut app, control('c'));
    assert!(
        matches!(
            cleared.as_slice(),
            [Intent::Send(Up::Unsent { session, text })]
                if session == "root" && text == "still here"
        ),
        "{cleared:?}"
    );
    assert!(!text(&mut app).contains("still here"));
    assert_eq!(app.focus(), Focus::Composer);

    assert_eq!(
        press(&mut app, control('c')),
        [Intent::Send(Up::Stop {
            session: "root".into(),
            children: false,
        })]
    );
    assert_eq!(app.focus(), Focus::Composer);
}

/// An idle Ctrl+C arms the leaving, and a second within the window spends
/// it: twice Ctrl+C, with nothing left to stop, leaves. Another session's
/// news and a resize are no intervening key.
#[test]
fn an_idle_ctrl_c_twice_leaves() {
    let mut app = following();

    // Nothing to unwind: the first Ctrl+C only arms.
    assert!(press(&mut app, control('c')).is_empty());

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
    assert_eq!(press_at(&mut app, control('c'), 200), [Intent::Quit]);
}

/// Ctrl+C apart by more than the window arms and spends nothing: the gesture
/// is twice in a row, not twice ever.
#[test]
fn an_idle_ctrl_c_apart_does_not_leave() {
    let mut app = following();

    assert!(press_at(&mut app, control('c'), 0).is_empty());
    // Beyond the window: the first of a new pair, no leaving.
    assert!(press_at(&mut app, control('c'), 1_000).is_empty());
    // Within the window of the second: the leaving.
    assert_eq!(press_at(&mut app, control('c'), 1_200), [Intent::Quit]);
}

/// Ctrl+C with work left to do arms nothing: the press that clears a draft
/// is no half of the gesture, and the one after it is the first.
#[test]
fn a_ctrl_c_with_work_to_do_does_not_arm_the_leaving() {
    let mut app = following();
    kind(&mut app, "not cleared");

    // The first clears the draft into recall: work done, nothing armed.
    assert_eq!(press(&mut app, control('c')).len(), 1);
    assert!(!text(&mut app).contains("not cleared"));

    // The second finds nothing to unwind, and only arms.
    assert!(press(&mut app, control('c')).is_empty());

    // The third leaves.
    assert_eq!(press(&mut app, control('c')), [Intent::Quit]);
}

/// Any other key ends the leaving an idle Ctrl+C began: the next Ctrl+C is
/// the first of a new pair.
#[test]
fn an_intervening_key_ends_the_leaving() {
    let mut app = following();

    assert!(press(&mut app, control('c')).is_empty());

    // Any key but Ctrl+C ends the gesture; an arrow leaves no work behind.
    press(&mut app, Key::new(Code::Down));
    assert!(press(&mut app, control('c')).is_empty());

    // The Ctrl+C after it is the first of a new pair, and this one leaves.
    assert_eq!(press(&mut app, control('c')), [Intent::Quit]);
}

/// Ctrl+C that closes an open menu arms nothing: the menu closes, and the
/// next idle Ctrl+C is the first of a pair.
#[test]
fn closing_a_menu_with_ctrl_c_does_not_arm_the_leaving() {
    let mut app = following();

    press(&mut app, control('p'));
    assert_eq!(app.focus(), Focus::Menu);

    // The first closes the menu: no arming.
    assert!(press(&mut app, control('c')).is_empty());
    assert_eq!(app.focus(), Focus::Composer);

    // The next finds nothing to unwind, and only arms.
    assert!(press(&mut app, control('c')).is_empty());

    // And the one after leaves.
    assert_eq!(press(&mut app, control('c')), [Intent::Quit]);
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

        // Cleared into recall as one nobody sent, and nothing stopped.
        let cleared = press(&mut app, control('u'));
        assert!(
            matches!(
                cleared.as_slice(),
                [Intent::Send(Up::Unsent { text, .. }) ] if text == "an unsent line\nand a second"
            ),
            "{cleared:?}"
        );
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
        archived: false,
        attended: true,
        name: None,
        opening: None,
        profile: "child".into(),
        model: "m".into(),
        turns: 1,
        usage: Default::default(),
        context_tokens: None,
        context_used: None,
        active_ms: Wall::from_millis(1),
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

    // 2. Deletes the withdrawn message from draft without touching queue (1),
    // keeping it as one nobody sent.
    assert_eq!(press(&mut app, control('c')).len(), 1);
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

    // 4. Deletes it from draft, keeping it as one nobody sent; primary is
    // still running.
    assert_eq!(press(&mut app, control('c')).len(), 1);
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

/// Ctrl+C in an open menu closes the menu instead of stopping the running turn.
#[test]
fn ctrl_c_closes_open_menu_before_stopping() {
    let mut app = following();
    running(&mut app);

    press(&mut app, control('p'));
    assert_eq!(app.focus(), Focus::Menu);

    // First Ctrl+C closes the menu without sending Up::Stop.
    assert!(press(&mut app, control('c')).is_empty());
    assert_eq!(app.focus(), Focus::Composer);

    // Next Ctrl+C (with no menu and empty draft) stops the running turn.
    assert_eq!(
        press(&mut app, control('c')),
        [Intent::Send(Up::Stop {
            session: "root".into(),
            children: false,
        })]
    );
}

/// With a typed draft and a queued prompt, Ctrl+C clears the typed draft first
/// so withdrawing the queued prompt is never lost against a non-empty composer.
#[test]
fn ctrl_c_clears_typed_draft_before_withdrawing_queued_prompt() {
    let mut app = following();
    running(&mut app);
    queue_prompt(&mut app, 0, 1, "queued prompt");
    kind(&mut app, "typed draft");

    // 1. Clears the typed draft first, keeping it as one nobody sent.
    assert_eq!(press(&mut app, control('c')).len(), 1);
    assert!(!text(&mut app).contains("typed draft"));

    // 2. Withdraws the queued prompt into the now-empty composer.
    assert_eq!(
        press(&mut app, control('c')),
        [Intent::Send(Up::Withdraw {
            session: "root".into(),
            inputs: vec![1],
        })]
    );
    withdrawn_record(&mut app, 1, vec![1]);
    assert!(text(&mut app).contains("queued prompt"));
}

/// Ctrl+C while answering an approval question must not silently wipe an
/// unfocused composer draft.
#[test]
fn ctrl_c_during_question_preserves_composer_draft() {
    let mut app = following();
    running(&mut app);
    kind(&mut app, "keep this draft");

    // Surface an approval so focus switches to Question.
    ask(&mut app, "c1");
    assert_eq!(app.focus(), Focus::Question);

    // Ctrl+C stops the running session directly instead of clearing the draft.
    assert_eq!(
        press(&mut app, control('c')),
        [Intent::Send(Up::Stop {
            session: "root".into(),
            children: false,
        })]
    );
    assert!(text(&mut app).contains("keep this draft"));
}

/// Invoking `stop` from the command palette must stop the running session
/// directly instead of silently clearing a typed draft.
#[test]
fn stop_command_from_palette_preserves_composer_draft() {
    let mut app = following();
    running(&mut app);
    kind(&mut app, "keep this draft");

    // Open command palette (Ctrl+P), run `stop`.
    press(&mut app, control('p'));
    assert_eq!(app.focus(), Focus::Menu);
    kind(&mut app, "stop");
    let intents = press(&mut app, Key::new(Code::Enter));

    assert!(
        intents.contains(&Intent::Send(Up::Stop {
            session: "root".into(),
            children: false,
        })),
        "expected Up::Stop from palette: {intents:?}"
    );
    assert!(text(&mut app).contains("keep this draft"));
}

/// Starting a partial chord then opening the Sessions menu via mouse click
/// must not prevent `Ctrl+C` from closing the menu.
#[test]
fn ctrl_c_closes_menu_even_after_a_partial_chord_and_a_mouse_click() {
    use lh_front::keys::MouseKind;

    let mut app = following();
    running(&mut app);
    let _ = app.screen(0);

    // Click the id on the border's badge to open the Sessions menu.
    let screen = app.screen(0);
    let border = screen
        .lines
        .iter()
        .position(|line| line.text().contains("root"))
        .expect("border row");
    let column = u16::try_from(column_of(&screen.lines[border].text(), "root")).unwrap();
    let border_y = border as u16;
    app.handle(
        Occurrence::Mouse {
            kind: MouseKind::Press,
            column,
            row: border_y,
        },
        0,
    );
    app.handle(
        Occurrence::Mouse {
            kind: MouseKind::Release,
            column,
            row: border_y,
        },
        0,
    );
    assert_eq!(app.focus(), Focus::Menu);

    // Half of a sequence the person bound themselves waits for its second key
    // while the menu stands.
    app.set_keymap(overridden("alt+x s", "stop"));
    press(&mut app, alt('x'));

    // Ctrl+C must close the menu immediately instead of missing on stale pending chord.
    assert!(press(&mut app, control('c')).is_empty());
    assert_ne!(app.focus(), Focus::Menu);
}

/// `/stop` from the command palette and `Ctrl+C` during an approval stop the
/// turn directly even when prompts are queued, instead of withdrawing them.
#[test]
fn stop_from_palette_and_ctrl_c_in_question_stop_instead_of_withdrawing_queue() {
    let queue_record = || {
        recorded(
            0,
            serde_json::json!({
                "type": "input",
                "id": 7,
                "client": ME,
                "key": 1,
                "text": "queued prompt",
                "at_ms": 1,
            }),
        )
    };

    // Palette `/stop` with a queued prompt sends Up::Stop, not Up::Withdraw.
    let mut app = following();
    running(&mut app);
    app.handle(queue_record(), 0);
    press(&mut app, control('p'));
    assert_eq!(app.focus(), Focus::Menu);
    kind(&mut app, "stop");
    let intents = press(&mut app, Key::new(Code::Enter));
    assert!(
        intents.contains(&Intent::Send(Up::Stop {
            session: "root".into(),
            children: false,
        })),
        "expected Up::Stop from palette: {intents:?}"
    );
    assert!(
        !intents
            .iter()
            .any(|intent| matches!(intent, Intent::Send(Up::Withdraw { .. }))),
        "palette stop must not withdraw queued prompt: {intents:?}"
    );

    // Ctrl+C in Focus::Question with a queued prompt sends Up::Stop, not Up::Withdraw.
    let mut app = following();
    let [working, asked] = asking("c1");
    app.handle(working, 0);
    app.handle(asked, 0);
    app.handle(queue_record(), 0);
    assert_eq!(app.focus(), Focus::Question);
    let intents = press(&mut app, control('c'));
    assert!(
        intents.contains(&Intent::Send(Up::Stop {
            session: "root".into(),
            children: false,
        })),
        "expected Up::Stop from question: {intents:?}"
    );
    assert!(
        !intents
            .iter()
            .any(|intent| matches!(intent, Intent::Send(Up::Withdraw { .. }))),
        "question Ctrl+C must not withdraw queued prompt: {intents:?}"
    );
}

/// A paste, an editor return or a withdrawn prompt clears the half of a
/// sequence the keys had begun, so the next key binds cleanly; a paste ends
/// the `esc` gesture too.
#[test]
fn a_paste_and_an_editor_return_clear_a_pending_sequence_and_the_esc_gesture() {
    // Half a sequence, pasted away.
    let mut app = following();
    app.set_keymap(overridden("alt+x s", "stop"));
    press(&mut app, alt('x'));

    app.handle(Occurrence::Paste("hello".into()), 0);
    assert_eq!(app.focus(), Focus::Composer);
    let sent = press(&mut app, Key::new(Code::Enter));
    assert!(
        matches!(&sent[..], [Intent::Send(Up::Prompt { text, .. })] if text == "hello"),
        "a stale sequence swallowed Enter after paste: {sent:?}"
    );

    // Half a sequence, ended by the editor's return.
    let mut app = following();
    app.set_keymap(overridden("alt+x s", "stop"));
    press(&mut app, alt('x'));
    app.handle(Occurrence::Edited(Ok("from editor\n".into())), 0);
    assert_eq!(app.focus(), Focus::Composer);
    let sent = press(&mut app, Key::new(Code::Enter));
    assert!(
        matches!(&sent[..], [Intent::Send(Up::Prompt { text, .. })] if text == "from editor"),
        "a stale sequence swallowed Enter after the editor returned: {sent:?}"
    );

    // Half the `esc` gesture, pasted away: the next `esc` is the first of a
    // new one, not a rewind.
    let mut app = following();
    press(&mut app, Key::new(Code::Esc));
    app.handle(Occurrence::Paste("hello".into()), 0);
    let intents = press(&mut app, Key::new(Code::Esc));
    assert!(did(&intents).is_empty(), "the paste ended the gesture");
    assert!(!text(&mut app).contains("no prompt to go back to"));
}
