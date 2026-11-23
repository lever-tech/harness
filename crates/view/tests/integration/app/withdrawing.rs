//! Withdrawing queued prompts: the selected queued block in history or the
//! latest queued prompt, restoring text into an empty composer on
//! `Record::Withdrawn`.
use super::*;
use serde_json::json;

fn queue_input(app: &mut App, seq: u64, id: u64, text: &str) {
    let value = json!({
        "type": "input",
        "id": id,
        "client": ME,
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
