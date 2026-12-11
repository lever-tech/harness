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

pub(super) fn queue_input(app: &mut App, seq: u64, id: u64, text: &str) {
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
fn withdraw_takes_the_newest_queued_prompt() {
    let mut app = following();
    queue_input(&mut app, 0, 1, "first queued");
    queue_input(&mut app, 1, 2, "second queued");

    // The keys stay in the draft; the command names the session's queue and
    // takes back what was queued last.
    let _ = text(&mut app);
    press(&mut app, control('p'));
    kind(&mut app, "withdraw");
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

/// What waits and is taken back follows what is typed, a blank line below:
/// nothing typed here is ever replaced under the person.
#[test]
fn withdraw_follows_a_non_empty_composer() {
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
    assert!(screen.contains("queued text"), "{screen}");
    assert!(
        screen.contains("withdrawn: added after the draft"),
        "{screen}"
    );

    // One undo takes it back and leaves what was typed.
    press(&mut app, control('z'));
    let screen = text(&mut app);
    assert!(screen.contains("already typing"), "{screen}");
    assert!(!screen.contains("queued text"), "{screen}");
}

#[test]
fn withdraw_is_offered_only_while_a_queued_prompt_waits() {
    let mut app = following();

    // Nothing waits: the command is not in the palette at all.
    press(&mut app, control('p'));
    kind(&mut app, "withdraw");
    assert!(listed(&mut app).is_empty(), "{}", text(&mut app));
    assert!(enter(&mut app).is_empty());
    assert_eq!(app.focus(), Focus::Menu);

    // A prompt in the queue is one to take back.
    press(&mut app, Key::new(Code::Esc));
    queue_input(&mut app, 0, 1, "queued text");
    press(&mut app, control('p'));
    kind(&mut app, "withdraw");
    assert_eq!(listed(&mut app).len(), 1, "{}", text(&mut app));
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
