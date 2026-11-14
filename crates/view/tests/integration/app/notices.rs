//! Feedback uses the surface's clock, not elapsed wall time.
use super::*;

/// Read the screen at a chosen instant without advancing any other state.
fn shown(app: &mut App, now_ms: u64) -> String {
    app.screen(now_ms)
        .lines
        .iter()
        .map(Line::text)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Give the app a refusal not associated with a history request.
fn failed(app: &mut App, now_ms: u64) {
    app.handle(
        Occurrence::Down(Down::Failed {
            tag: 99,
            error: "cannot do that".into(),
        }),
        now_ms,
    );
}

/// Repaints and unrelated occurrences leave the original six-second deadline alone.
#[test]
fn feedback_expires_exactly_six_seconds_after_the_occurrence() {
    let mut app = following();
    failed(&mut app, 1_700);

    assert_eq!(app.due(1_700), Some(7_700));
    assert!(shown(&mut app, 2_000).contains("cannot do that"));
    app.handle(
        Occurrence::Resize {
            width: 60,
            height: 18,
        },
        3_000,
    );
    app.handle(event(Event::Status(None)), 4_000);
    assert_eq!(app.due(4_000), Some(7_700));
    assert!(shown(&mut app, 7_699).contains("cannot do that"));
    assert!(!shown(&mut app, 7_700).contains("cannot do that"));
    assert_eq!(app.due(7_700), None);
}

/// Repeating the same refusal is new feedback, not the old notice's clock.
#[test]
fn identical_feedback_restarts_its_deadline_without_needing_a_repaint() {
    let mut app = following();
    failed(&mut app, 1_000);
    failed(&mut app, 5_000);

    assert_eq!(app.due(5_000), Some(11_000));
    assert!(shown(&mut app, 7_000).contains("cannot do that"));
    assert!(!shown(&mut app, 11_000).contains("cannot do that"));
    assert_eq!(app.due(11_000), None);
}

/// Input dismisses feedback immediately and cancels its scheduled repaint.
#[test]
fn a_key_or_paste_clears_feedback_before_its_deadline() {
    for occurrence in [Occurrence::Key(char('x')), Occurrence::Paste("x".into())] {
        let mut app = following();
        failed(&mut app, 1_000);

        assert!(app.handle(occurrence, 1_001).is_empty());
        assert!(!shown(&mut app, 1_001).contains("cannot do that"));
        assert_eq!(app.due(1_001), None);
    }
}

/// Keyboard feedback is timed just like feedback from the owner.
#[test]
fn the_idle_stop_notice_uses_the_key_occurrences_clock() {
    let mut app = following();
    assert!(asked(app.handle(Occurrence::Key(control('c')), 250)).is_empty());

    assert_eq!(app.due(250), Some(6_250));
    assert!(shown(&mut app, 6_249).contains("ctrl+c again leaves; the session goes on"));
    assert!(!shown(&mut app, 6_250).contains("ctrl+c again leaves"));
    assert_eq!(app.due(6_250), None);
}

/// The next repaint is whichever happens first: a status tick or feedback expiring.
#[test]
fn feedback_and_live_status_share_the_earliest_repaint_deadline() {
    let mut app = following();
    let [status, _] = asking("pending");
    app.handle(status, 0);
    failed(&mut app, 1);

    assert_eq!(app.due(1), Some(1_000));
    assert_eq!(app.due(6_000), Some(6_001));
    assert!(shown(&mut app, 6_000).contains("cannot do that"));
    assert!(!shown(&mut app, 6_001).contains("cannot do that"));
    assert_eq!(app.due(6_001), Some(7_000));
}

/// A lost connection is said for as long as it lasts; feedback shows over it and leaves.
#[test]
fn a_lost_connection_is_said_until_it_is_found_again() {
    let mut app = following();
    app.handle(Occurrence::Lost(None), 200);
    assert!(shown(&mut app, u64::MAX).contains("the connection to lh is gone"));

    failed(&mut app, 300);
    assert!(!shown(&mut app, 300).contains("the connection to lh is gone"));
    assert!(shown(&mut app, 300 + 6_000).contains("the connection to lh is gone"));

    app.handle(Occurrence::Found, 7_000);
    assert!(!shown(&mut app, 7_000).contains("connection"));
}

/// Expiration also happens while a menu, rather than history, is being painted.
#[test]
fn feedback_expires_behind_an_open_menu() {
    let mut app = following();
    app.handle(Occurrence::Key(char('/')), 0);
    failed(&mut app, 1_000);
    assert_eq!(app.focus(), Focus::Menu);

    shown(&mut app, 7_000);
    assert_eq!(app.due(7_000), None);
}

/// An occurrence can retire expired feedback before the next screen is requested.
#[test]
fn handling_an_occurrence_at_the_deadline_retires_feedback() {
    let mut app = following();
    failed(&mut app, 1_000);
    app.handle(event(Event::Status(None)), 7_000);

    assert_eq!(app.due(7_000), None);
    assert!(!shown(&mut app, 7_000).contains("cannot do that"));
}
