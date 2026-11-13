//! Timer-only repaints never enter the history content/layout path.
use super::common::*;
use lh_core::status::{Phase, Retry, Status};
use lh_front::Line;
use lh_session::protocol::Question;
use lh_view::{
    outline::{Content, Outline, Step},
    page::{
        self, Key,
        lines::{Env, Lines, live::Live},
    },
    paint::Frame,
};
use std::cell::Cell;

struct Counted<C> {
    content: C,
    heads: Cell<usize>,
    bodies: Cell<usize>,
}

impl<C: Content<Key, Line = Line>> Content<Key> for Counted<C> {
    type Line = Line;

    /// Count every history header materialization, including streamed and queued blocks.
    fn head(&self, key: &Key, width: usize) -> Vec<Line> {
        self.heads.set(self.heads.get() + 1);
        self.content.head(key, width)
    }

    /// Count every open history detail materialization separately.
    fn body(&self, key: &Key, width: usize) -> Vec<Line> {
        self.bodies.set(self.bodies.get() + 1);
        self.content.body(key, width)
    }
}

/// Compare status surfaces without hiding wrap or animation changes.
fn words(lines: &[Line]) -> Vec<String> {
    lines.iter().map(Line::text).collect()
}

/// Time-only updates preserve the history allocation, viewport and layout-call counters.
#[test]
fn ticks_do_not_lay_history() {
    let mut mirror = mirror(vec![
        started(1),
        user("inspect"),
        answer("one"),
        answer("two"),
        done(1),
    ]);
    mirror.status = Some(Status {
        run: 2,
        phase: Phase::Retrying,
        phase_elapsed_ms: 1000,
        turn_started_unix_ms: 1_700_000_000_000,
        turn_elapsed_ms: 5000,
        attempt: 1,
        retry: Some(Retry {
            in_ms: 3000,
            attempt: 2,
        }),
        call: None,
    });
    let blocks = page::blocks(&mirror, page::Zoom::Steps);
    let env = Env::default();
    let content = Counted {
        content: Lines::new(&mirror, &env),
        heads: Cell::new(0),
        bodies: Cell::new(0),
    };
    let mut outline = Outline::default();
    outline.toggle(blocks.last().unwrap().key);
    outline.lay(&blocks, &content, 40, 4);
    outline.step(Step::First);
    let place = (outline.top(), outline.cursor(), outline.follows());
    let calls = (content.heads.get(), content.bodies.get());
    assert_eq!(calls, (4, 1));

    let mut frame = Frame::new(&outline, Live::new(&mirror, 1000), 1000, 40, 4);
    let history = frame.history().to_vec();
    let allocation = frame.history().as_ptr();
    assert_eq!(
        words(frame.status()),
        ["⠋ retrying 1s · retry 2 in 3s · turn 5s"]
    );

    frame.tick(1100);
    assert_eq!(
        words(frame.status()),
        ["⠙ retrying 1s · retry 2 in 3s · turn 5s"]
    );
    frame.tick(2000);
    assert_eq!(
        words(frame.status()),
        ["⠹ retrying 2s · retry 2 in 2s · turn 6s"]
    );

    assert_eq!((content.heads.get(), content.bodies.get()), calls);
    assert_eq!(frame.history(), history);
    assert_eq!(frame.history().as_ptr(), allocation);
    assert_eq!((outline.top(), outline.cursor(), outline.follows()), place);
}

/// Faults and consent remain outside even a zero-height or deeply scrolled history viewport.
#[test]
fn critical_status_survives_history_scrolling() {
    let mut mirror = mirror(vec![
        started(1),
        user("one"),
        answer("two"),
        answer("three"),
    ]);
    mirror.question = Some(Question {
        call: "call-1".into(),
        loads: Vec::new(),
        why: "approval reason".into(),
    });
    mirror.fault = Some("LogWriteFailed".into());
    let env = Env::default();
    let mut outline = Outline::default();
    outline.lay(
        &page::blocks(&mirror, page::Zoom::Steps),
        &Lines::new(&mirror, &env),
        40,
        1,
    );
    outline.scroll(-100);
    let mut frame = Frame::new(&outline, Live::new(&mirror, 1000), 1000, 12, 0);
    frame.tick(2000);

    assert!(frame.history().is_empty());
    assert_eq!(
        words(frame.status()),
        [
            "fault ·",
            "LogWriteFail",
            "ed",
            "approval",
            "required ·",
            "call-1",
            "approval",
            "reason",
        ]
    );
}
