//! The zoom changes how every block is folded, not just the selected call.
use super::navigation::selected;
use super::*;

/// Follow a turn containing a foldable list, results and a turn ledger.
pub(super) fn worked() -> App {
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

    for (seq, record) in records.into_iter().enumerate() {
        app.handle(recorded(seq as u64, record), 0);
    }
    text(&mut app);
    press(&mut app, Key::new(Code::Esc));
    kind(&mut app, "gg");
    app
}

/// Opening all includes result bodies and ledger details; closing all removes both.
#[test]
fn global_fold_keys_open_and_close_every_detail_without_losing_the_prompt() {
    let mut app = worked();

    kind(&mut app, "zR");
    let shown = text(&mut app);
    assert_eq!(shown.matches("ok").count(), 2);
    assert!(shown.contains("ended ·"));
    assert_eq!(selected(&mut app), ["begin"]);

    kind(&mut app, "zM");
    let shown = text(&mut app);
    assert!(shown.contains("2 calls"));
    assert!(!shown.contains("ok"));
    assert!(!shown.contains("ended ·"));
    assert_eq!(selected(&mut app), ["begin"]);

    kind(&mut app, "zR");
    assert_eq!(text(&mut app).matches("ok").count(), 2);
    assert_eq!(selected(&mut app), ["begin"]);
}

/// A child hidden by its closed group is represented by that group's header.
#[test]
fn global_folding_keeps_the_selected_call_or_its_group_in_a_small_screen() {
    let mut app = worked();
    app.handle(
        Occurrence::Resize {
            width: 60,
            height: 7,
        },
        0,
    );
    text(&mut app);
    kind(&mut app, "jj");
    assert!(selected(&mut app)[0].contains("shell"));

    kind(&mut app, "zM");
    assert!(selected(&mut app)[0].contains("2 calls"));
    kind(&mut app, "zR");
    assert!(selected(&mut app)[0].contains("2 calls"));
    assert_eq!(app.focus(), Focus::History);
}

/// Enter toggles the item under the cursor, and its label remains available.
#[test]
fn enter_toggles_a_call_and_its_group_independently() {
    let mut app = worked();
    kind(&mut app, "jj");
    assert!(!text(&mut app).contains("ok"));

    let enter = Key::new(Code::Enter);
    press(&mut app, enter);
    assert!(selected(&mut app).last().unwrap().ends_with(" ok"));
    assert!(text(&mut app).contains("▾ 2 calls"));
    press(&mut app, enter);
    assert!(!text(&mut app).contains("ok"));

    kind(&mut app, "k");
    press(&mut app, enter);
    assert!(text(&mut app).contains("▸ 2 calls"));
    assert!(!text(&mut app).contains("shell"));
    press(&mut app, enter);
    assert!(text(&mut app).contains("▾ 2 calls"));
    assert!(text(&mut app).contains("shell"));
}

/// One chord goes around the three levels from the draft, says which it
/// is at, and leaves the level standing on the border while it is not the
/// usual one.
#[test]
fn the_zoom_goes_around_from_the_draft_and_says_where_it_is() {
    let mut app = worked();
    press(&mut app, char('i'));
    assert_eq!(app.focus(), Focus::Composer);

    press(&mut app, Key::control('t'));
    let shown = text(&mut app);
    assert!(shown.contains("everything: every output and thought"));
    assert_eq!(shown.matches("ok").count(), 2);

    press(&mut app, Key::control('t'));
    let shown = text(&mut app);
    assert!(shown.contains("story: prompts and answers"));
    assert!(shown.contains("▸ 2 calls"));
    assert!(!shown.contains("shell"));

    press(&mut app, Key::control('t'));
    let shown = text(&mut app);
    assert!(shown.contains("steps: a line for each call"));
    assert!(shown.contains("shell"));
    assert!(!shown.contains("ok"));
    assert_eq!(app.focus(), Focus::Composer);
}

/// `z m` and `z r` step and stop at the ends; a fold made by hand is
/// forgotten when the level changes.
#[test]
fn stepping_the_zoom_stops_at_its_ends_and_forgets_folds_made_by_hand() {
    let mut app = worked();

    kind(&mut app, "jjl");
    assert!(text(&mut app).contains("ok"));

    kind(&mut app, "zm");
    assert!(text(&mut app).contains("▸ 2 calls"));
    kind(&mut app, "zm");
    assert!(text(&mut app).contains("story:"));

    // Back at the steps, the call opened by hand is closed as any other.
    kind(&mut app, "zr");
    let shown = text(&mut app);
    assert!(shown.contains("shell"));
    assert!(!shown.contains("ok"));

    kind(&mut app, "zrzr");
    let shown = text(&mut app);
    assert!(shown.contains("everything:"));
    assert_eq!(shown.matches("ok").count(), 2);
}

#[test]
fn live_reasoning_keeps_its_fold_and_selection_when_recorded() {
    use lh_session::machine::Delta;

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
        // At the default zoom (steps), live reasoning starts folded like any action item.
        assert!(!text(&mut app).contains("live detail"));
        press(&mut app, Key::new(Code::Esc));
        kind(&mut app, "Gk");
        if open {
            enter(&mut app);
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
        assert!(selected(&mut app)[0].contains("thought"));

        enter(&mut app);
        assert_eq!(text(&mut app).contains("final detail"), !open);
    }
}

#[test]
fn live_reasoning_follows_zoom_level_like_action_items() {
    use lh_session::machine::Delta;

    let mut app = following();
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
                turn_started_unix_ms: 0,
                turn_elapsed_ms: 0,
                attempt: 1,
                retry: None,
                call: None,
            }),
            runtime: lh_session::protocol::Runtime::default(),
        }),
        0,
    );
    app.handle(
        event(Event::Live(Live::Delta(Delta::Reasoning(
            "preview\nlive detail".into(),
        )))),
        0,
    );

    // Steps (default): the work list is open, every call and thinking inside it is folded.
    let steps = text(&mut app);
    assert!(steps.contains("▸ thinking · preview"), "{steps}");
    assert!(!steps.contains("live detail"), "{steps}");
    assert!(!steps.contains("ok"), "{steps}");

    // Everything: calls and live thinking unfold together, and stay unfolded when recorded.
    press(&mut app, Key::new(Code::Esc));
    kind(&mut app, "zR");
    let all = text(&mut app);
    assert!(all.contains("▾ thinking · preview"), "{all}");
    assert!(all.contains("live detail"), "{all}");
    assert!(all.contains("ok"), "{all}");

    // Story: the whole work list folds to one summary line, hiding live thinking too.
    kind(&mut app, "zM");
    let story = text(&mut app);
    assert!(!story.contains("thinking · preview"), "{story}");
    assert!(!story.contains("live detail"), "{story}");

    // Back to steps, then record the thought: it stays folded rather than popping open.
    kind(&mut app, "zr");
    assert!(text(&mut app).contains("▸ thinking · preview"));
    let reply = message(serde_json::json!({
        "role": "assistant", "reasoning": "preview\nfinal detail",
    }));
    app.handle(recorded(5, reply), 0);
    let after = text(&mut app);
    assert!(after.contains("▸ thought · preview"), "{after}");
    assert!(!after.contains("final detail"), "{after}");
}
