//! The zoom changes how every block is folded, and a press on a block's own
//! head folds that block alone.
use super::*;
use lh_core::time::Wall;
use lh_view::page::Zoom;

/// The first rows of the history: the block a person is reading. A zoom
/// says where it is in a notice above it, which is not history.
fn begins(app: &mut App) -> Vec<String> {
    let rows = super::navigation::begins(app);

    let labels = ["everything: ", "story: ", "steps: "];

    (rows.into_iter())
        .filter(|row| labels.iter().all(|label| !row.starts_with(label)))
        .collect()
}

/// A click on the row of a block's head, as the person would give it, well
/// after any click before it: two that close together are a double click.
fn press_head(app: &mut App, row: u16, now: u64) {
    click_at(app, 0, row, now);
}

/// Follow a turn containing a foldable list, results and a turn ledger, at
/// the level that names every call: these tests read the calls a turn made,
/// and that is not the level a client opens at.
pub(super) fn worked() -> App {
    let mut app = following();
    app.set_zoom(Zoom::Steps);
    let records = [
        started(1),
        user("begin"),
        calls(&["a", "b"]),
        result("a"),
        result("b"),
        answer("reply"),
        done(1),
    ];

    for (seq, record) in records.into_iter().enumerate() {
        app.handle(recorded(seq as u64, record), 0);
    }
    text(&mut app);
    press(&mut app, key("ctrl+home"));
    app
}

/// Everything shows result bodies and ledger details; the story hides both.
#[test]
fn the_zoom_opens_and_closes_every_detail_without_losing_the_block_in_sight() {
    let mut app = worked();

    press(&mut app, key("ctrl+t"));
    let shown = text(&mut app);
    assert_eq!(shown.matches("ok").count(), 2);
    assert!(shown.contains("ended ·"));
    assert_eq!(begins(&mut app), ["begin"]);

    press(&mut app, key("ctrl+t"));
    let shown = text(&mut app);
    assert!(shown.contains("2 calls"));
    assert!(!shown.contains("ok"));
    assert!(!shown.contains("ended ·"));
    assert_eq!(begins(&mut app), ["begin"]);

    press(&mut app, key("ctrl+t"));
    assert!(text(&mut app).contains("shell"));
    assert_eq!(begins(&mut app), ["begin"]);
}

/// A small screen keeps the block a person is reading at its top through the
/// zoom, and the keys stay in the draft.
#[test]
fn a_small_screen_keeps_the_block_in_sight_through_the_zoom() {
    let mut app = worked();
    app.handle(
        Occurrence::Resize {
            width: 60,
            height: 7,
        },
        0,
    );

    press(&mut app, key("ctrl+home"));
    assert_eq!(begins(&mut app), ["begin"]);

    press(&mut app, key("ctrl+t"));
    assert_eq!(begins(&mut app), ["begin"]);
    assert!(text(&mut app).contains("shell"));

    press(&mut app, key("ctrl+t"));
    assert_eq!(begins(&mut app), ["begin"]);
    assert!(text(&mut app).contains("2 calls"));
    assert_eq!(app.focus(), Focus::Composer);
}

/// A press on a call's head folds that call; a press on the group's own head
/// folds the group; and each keeps its own fold.
#[test]
fn a_press_on_a_head_folds_a_call_and_its_group_independently() {
    let mut app = worked();
    let head = |app: &mut App, needle: &str| -> u16 {
        let rows: Vec<String> = app.screen(0).lines.iter().map(Line::text).collect();
        let at = rows
            .iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} not on screen: {rows:?}"));

        at as u16
    };

    assert!(!text(&mut app).contains("ok"));

    // The first call opens under its group.
    let call = head(&mut app, "shell");
    press_head(&mut app, call, 0);
    assert_eq!(text(&mut app).matches("ok").count(), 1);
    assert!(text(&mut app).contains("▾ shell"));
    assert!(text(&mut app).contains("▾ 2 calls") || text(&mut app).contains("├"));

    // The opened call moved the short list down, so find its head again.
    let call = head(&mut app, "shell");
    press_head(&mut app, call, 1_000);
    assert!(!text(&mut app).contains("ok"));

    // The group closes onto its summary, and the call it hides keeps the
    // fold it was given.
    let group = head(&mut app, "2 calls");
    press_head(&mut app, group, 2_000);
    assert!(text(&mut app).contains("▸ 2 calls"));
    assert!(!text(&mut app).contains("shell"));

    let group = head(&mut app, "2 calls");
    press_head(&mut app, group, 3_000);
    assert!(text(&mut app).contains("▾ 2 calls"));
    assert!(text(&mut app).contains("shell"));
    assert!(!text(&mut app).contains("ok"), "the call kept its own fold");
}

/// One chord goes around the three levels from the draft, says which it
/// is at, and leaves the level standing on the border while it is not the
/// usual one.
#[test]
fn the_zoom_goes_around_from_the_draft_and_says_where_it_is() {
    let mut app = worked();
    assert_eq!(app.focus(), Focus::Composer);

    press(&mut app, key("ctrl+t"));
    let shown = text(&mut app);
    assert!(shown.contains("everything: every output and thought"));
    assert_eq!(shown.matches("ok").count(), 2);

    press(&mut app, key("ctrl+t"));
    let shown = text(&mut app);
    assert!(shown.contains("story: prompts and answers"));
    assert!(shown.contains("▸ 2 calls"));
    assert!(!shown.contains("shell"));

    press(&mut app, key("ctrl+t"));
    let shown = text(&mut app);
    assert!(shown.contains("steps: a line for each call"));
    assert!(shown.contains("shell"));
    assert!(!shown.contains("ok"));
    assert_eq!(app.focus(), Focus::Composer);
}

/// The zoom goes around its three views without stopping, and a fold made by
/// hand is forgotten when the view changes.
#[test]
fn the_zoom_goes_around_and_forgets_folds_made_by_hand() {
    let mut app = worked();

    // Open the first call by hand.
    let call = (app.screen(0).lines.iter())
        .position(|line| line.text().contains("shell"))
        .expect("the first call on screen") as u16;
    press_head(&mut app, call, 0);
    assert!(text(&mut app).contains("ok"));

    // Another view has every block as it shows it: the call is folded again.
    press(&mut app, key("ctrl+t"));
    let shown = text(&mut app);
    assert!(shown.contains("everything:"));
    assert_eq!(shown.matches("ok").count(), 2);

    press(&mut app, key("ctrl+t"));
    let shown = text(&mut app);
    assert!(shown.contains("story:"));
    assert!(!shown.contains("ok"));

    press(&mut app, key("ctrl+t"));
    let shown = text(&mut app);
    assert!(shown.contains("steps:"));
    assert!(shown.contains("shell"));
    assert!(!shown.contains("ok"));
}

#[test]
fn live_reasoning_keeps_its_fold_when_recorded() {
    use lh_client::protocol::Delta;

    for open in [true, false] {
        let mut app = following();
        app.handle(recorded(0, started(1)), 0);
        app.handle(recorded(1, user("begin")), 0);
        let more = "\nOne more line of reasoning.".repeat(20);
        app.handle(
            event(Event::Live(Live::Delta(Delta::Reasoning(format!(
                "preview\nlive detail{more}",
            ))))),
            0,
        );
        app.handle(
            event(Event::Live(Live::Delta(Delta::Text("reply".into())))),
            0,
        );
        // At the level a client opens at, live reasoning starts folded like
        // any action item; a press on its head opens it, and the screen
        // stays where it is.
        assert!(!text(&mut app).contains("live detail"));
        if open {
            let thought = (app.screen(0).lines.iter())
                .position(|line| line.text().contains("thought · preview"))
                .expect("the thought on screen") as u16;
            press_head(&mut app, thought, 0);
        }
        let before = text(&mut app);
        assert_eq!(before.contains("live detail"), open);
        let at = before
            .lines()
            .position(|line| line.contains("thought · preview"));
        assert!(at.is_some());

        let reply = message(serde_json::json!({
            "role": "assistant", "reasoning": format!("preview\nfinal detail{more}"), "content": "reply",
        }));
        app.handle(recorded(2, reply), 0);
        let after = text(&mut app);
        assert_eq!(after.contains("final detail"), open);
        assert_eq!(
            after
                .lines()
                .position(|line| line.contains("thought · preview")),
            at
        );
        assert!(text(&mut app).contains("thought · preview"));

        let thought = (app.screen(0).lines.iter())
            .position(|line| line.text().contains("thought · preview"))
            .expect("the thought on screen") as u16;
        press_head(&mut app, thought, 1_000);
        assert_eq!(text(&mut app).contains("final detail"), !open);
    }
}

#[test]
fn live_reasoning_follows_zoom_level_like_action_items() {
    use lh_client::protocol::Delta;

    let mut app = following();
    app.set_zoom(Zoom::Steps);
    app.handle(recorded(0, started(1)), 0);
    app.handle(recorded(1, user("begin")), 0);
    app.handle(recorded(2, calls(&["a", "b"])), 0);
    app.handle(recorded(3, result("a")), 0);
    app.handle(recorded(4, result("b")), 0);
    app.handle(
        event(Event::Status {
            status: Some(lh_core::status::Status {
                run: 1,
                phase: lh_core::status::Phase::Thinking,
                phase_elapsed_ms: 0,
                turn_started_unix_ms: Wall::from_millis(0),
                turn_elapsed_ms: 0,
                attempt: 1,
                retry: None,
                call: None,
            }),
            runtime: lh_client::protocol::Runtime::default(),
        }),
        0,
    );
    app.handle(
        event(Event::Live(Live::Delta(Delta::Reasoning(
            "preview\nlive detail".into(),
        )))),
        0,
    );

    // Steps: the work list is open, every call and thinking inside it is folded.
    let steps = text(&mut app);
    assert!(steps.contains("▸ thinking · preview"), "{steps}");
    assert!(!steps.contains("live detail"), "{steps}");
    assert!(!steps.contains("ok"), "{steps}");

    // Everything: calls and live thinking unfold together, and stay unfolded
    // when recorded.
    press(&mut app, key("ctrl+t"));
    let all = text(&mut app);
    assert!(all.contains("▾ thinking · preview"), "{all}");
    assert!(all.contains("live detail"), "{all}");
    assert!(all.contains("ok"), "{all}");

    // Story: the whole work list folds to one summary line, hiding live
    // thinking too.
    press(&mut app, key("ctrl+t"));
    let story = text(&mut app);
    assert!(!story.contains("thinking · preview"), "{story}");
    assert!(!story.contains("live detail"), "{story}");

    // Back to steps, then record the thought: it stays folded rather than
    // popping open.
    press(&mut app, key("ctrl+t"));
    assert!(text(&mut app).contains("▸ thinking · preview"));
    let reply = message(serde_json::json!({
        "role": "assistant", "reasoning": "preview\nfinal detail",
    }));
    app.handle(recorded(5, reply), 0);
    let after = text(&mut app);
    assert!(after.contains("▸ thought · preview"), "{after}");
    assert!(!after.contains("final detail"), "{after}");
}

/// What a turn did is one closed line at the level a client opens at, and a
/// press on its head is what opens the calls it holds.
#[test]
fn a_press_opens_a_closed_turn_at_the_level_a_client_opens_at() {
    let mut app = following();
    let records = [
        started(1),
        user("begin"),
        calls(&["a", "b"]),
        result("a"),
        result("b"),
        answer("reply"),
        done(1),
    ];

    // No `set_zoom`: a file that says nothing opens at the story.
    for (seq, record) in records.into_iter().enumerate() {
        app.handle(recorded(seq as u64, record), 0);
    }
    text(&mut app);
    press(&mut app, key("ctrl+home"));

    let work = |app: &mut App| -> u16 {
        (app.screen(0).lines.iter())
            .position(|line| line.text().contains("2 calls"))
            .expect("the turn's work on screen") as u16
    };

    let closed = text(&mut app);
    assert!(closed.contains("▸ 2 calls"), "{closed}");
    assert!(!closed.contains("shell"), "{closed}");

    // The one line is the only thing to press.
    let at = work(&mut app);
    press_head(&mut app, at, 0);
    let opened = text(&mut app);
    assert!(opened.contains("▾ 2 calls"), "{opened}");
    assert_eq!(opened.matches("shell").count(), 2, "{opened}");
    assert!(!opened.contains("ok"), "a call is a line, not its output");

    // A press again closes them, back to the one line.
    let at = work(&mut app);
    press_head(&mut app, at, 1_000);
    let shut = text(&mut app);
    assert!(shut.contains("▸ 2 calls"), "{shut}");
    assert!(!shut.contains("shell"), "{shut}");
}
