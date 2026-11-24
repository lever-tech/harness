//! Withdrawing queued prompts: the selected queued block in history or the
//! latest queued prompt, restoring text into an empty composer on
//! `Record::Withdrawn`.
use super::*;
use serde_json::json;

fn queue_input_from(app: &mut App, seq: u64, id: u64, client: &str, text: &str) {
    let value = json!({
        "type": "input",
        "id": id,
        "client": client,
        "key": id,
        "text": text,
        "at_ms": 1,
    });
    let record: Record = serde_json::from_value(value).unwrap();
    app.handle(
        event(Event::Record {
            seq,
            record: Arc::new(record),
        }),
        0,
    );
}

fn queue_input(app: &mut App, seq: u64, id: u64, text: &str) {
    queue_input_from(app, seq, id, ME, text);
}

fn withdrawn(app: &mut App, seq: u64, inputs: Vec<u64>) {
    let record = Record::Withdrawn { inputs };
    app.handle(
        event(Event::Record {
            seq,
            record: Arc::new(record),
        }),
        0,
    );
}

#[test]
fn withdraw_takes_back_the_latest_queued_prompt_and_restores_into_empty_composer() {
    let mut app = following();
    queue_input(&mut app, 0, 1, "first queued");
    queue_input(&mut app, 1, 2, "second queued");

    kind(&mut app, "/withdraw");
    assert_eq!(
        enter(&mut app),
        [Intent::Send(Up::Withdraw {
            session: "root".into(),
            inputs: vec![2],
        })]
    );

    withdrawn(&mut app, 2, vec![2]);

    let screen = text(&mut app);
    assert_eq!(app.focus(), Focus::Composer);
    assert!(screen.contains("withdrawn: back in the draft"), "{screen}");
    assert!(screen.contains("second queued"), "{screen}");
}

#[test]
fn withdraw_targets_the_selected_queued_block_in_history() {
    let mut app = following();
    queue_input(&mut app, 0, 1, "first queued");
    queue_input(&mut app, 1, 2, "second queued");

    // Lay out the outline so history navigation sees both queued blocks.
    let _ = text(&mut app);

    // Move to history: the first `k` places the cursor on the last queued
    // block, and the second steps up to the first queued block.
    press(&mut app, Key::new(Code::Esc));
    assert_eq!(app.focus(), Focus::History);
    press(&mut app, char('k'));
    press(&mut app, char('k'));

    // Run `withdraw` from the palette while history cursor is on queued #1.
    press(&mut app, char(':'));
    kind(&mut app, "withdraw");
    assert_eq!(
        enter(&mut app),
        [Intent::Send(Up::Withdraw {
            session: "root".into(),
            inputs: vec![1],
        })]
    );

    withdrawn(&mut app, 2, vec![1]);

    let screen = text(&mut app);
    assert_eq!(app.focus(), Focus::Composer);
    assert!(screen.contains("withdrawn: back in the draft"), "{screen}");
    assert!(screen.contains("first queued"), "{screen}");
}

#[test]
fn withdraw_does_not_overwrite_a_non_empty_composer() {
    let mut app = following();
    queue_input(&mut app, 0, 1, "queued text");

    kind(&mut app, "already typing");
    press(&mut app, control('p'));
    kind(&mut app, "withdraw");
    assert_eq!(
        enter(&mut app),
        [Intent::Send(Up::Withdraw {
            session: "root".into(),
            inputs: vec![1],
        })]
    );

    withdrawn(&mut app, 1, vec![1]);

    let screen = text(&mut app);
    assert!(screen.contains("already typing"), "{screen}");
    assert!(!screen.contains("queued text"), "{screen}");
    assert!(screen.contains("withdrawn"), "{screen}");
}

#[test]
fn withdraw_with_no_queued_prompt_tells_the_person() {
    let mut app = following();

    kind(&mut app, "/withdraw");
    assert!(enter(&mut app).is_empty());
    assert!(
        text(&mut app).contains("there is no queued prompt to withdraw"),
        "{}",
        text(&mut app)
    );
}

#[test]
fn withdraw_without_a_connection_is_refused_locally() {
    let mut app = following();
    queue_input(&mut app, 0, 1, "queued text");
    app.handle(Occurrence::Lost(None), 0);

    kind(&mut app, "/withdraw");
    assert!(enter(&mut app).is_empty());
    assert!(
        text(&mut app).contains("not withdrawn: there is no connection to lh yet"),
        "{}",
        text(&mut app)
    );
}

#[test]
fn withdraw_takes_back_another_clients_queued_prompt() {
    let mut app = following();
    queue_input_from(&mut app, 0, 1, "other-client", "from another client");

    kind(&mut app, "/withdraw");
    assert_eq!(
        enter(&mut app),
        [Intent::Send(Up::Withdraw {
            session: "root".into(),
            inputs: vec![1],
        })]
    );

    withdrawn(&mut app, 1, vec![1]);

    let screen = text(&mut app);
    assert_eq!(app.focus(), Focus::Composer);
    assert!(screen.contains("withdrawn: back in the draft"), "{screen}");
    assert!(screen.contains("from another client"), "{screen}");
}

#[test]
fn another_client_withdrawing_our_prompt_while_turn_runs_is_not_a_failed_turn() {
    let mut app = following();
    status(&mut app, Phase::Tool, None);
    queue_input(&mut app, 0, 1, "my queued prompt");

    // Another client withdraws our queued prompt while the turn is still running.
    withdrawn(&mut app, 1, vec![1]);

    let screen = text(&mut app);
    assert!(screen.contains("withdrawn: back in the draft"), "{screen}");
    assert!(!screen.contains("did not end well"), "{screen}");
    assert!(screen.contains("my queued prompt"), "{screen}");
}

#[test]
fn pending_withdraw_is_cleared_on_disconnect_and_when_prompt_is_consumed() {
    // 1. Cleared on disconnect.
    let mut app = following();
    queue_input_from(&mut app, 0, 1, "other-client", "other prompt");
    kind(&mut app, "/withdraw");
    assert_eq!(
        enter(&mut app),
        [Intent::Send(Up::Withdraw {
            session: "root".into(),
            inputs: vec![1],
        })]
    );

    app.handle(Occurrence::Lost(None), 0);
    app.handle(Occurrence::Found, 0);
    app.handle(head(0), 0);
    queue_input_from(&mut app, 0, 1, "other-client", "other prompt");
    withdrawn(&mut app, 1, vec![1]);

    let screen = text(&mut app);
    assert!(!screen.contains("other prompt"), "{screen}");
    assert!(!screen.contains("withdrawn"), "{screen}");

    // 2. Cleared when the queued prompt is consumed by a turn before withdrawal.
    let mut app = following();
    queue_input_from(&mut app, 0, 1, "other-client", "consumed prompt");
    kind(&mut app, "/withdraw");
    assert_eq!(
        enter(&mut app),
        [Intent::Send(Up::Withdraw {
            session: "root".into(),
            inputs: vec![1],
        })]
    );

    // The turn consumes input 1 (removing it from `glance.queue`).
    let consumed: Record = serde_json::from_value(user("consumed prompt")).unwrap();
    app.handle(
        event(Event::Record {
            seq: 1,
            record: Arc::new(consumed),
        }),
        0,
    );

    // If a later record withdraws id 1 (not requested again), it is not treated as ours.
    queue_input_from(&mut app, 2, 1, "other-client", "reused id");
    withdrawn(&mut app, 3, vec![1]);

    let screen = text(&mut app);
    assert!(!screen.contains("reused id"), "{screen}");
    assert!(!screen.contains("withdrawn"), "{screen}");
}
