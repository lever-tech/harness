//! Supplied observation times drive the status surface, not clocks or history events.
use super::common::*;
use lh_core::status::{Phase, Retry, Status};
use lh_front::{Line, line::Style, width::columns};
use lh_session::{
    history::{Id, Part},
    protocol::{Event, Question},
};
use lh_view::{
    outline::Content,
    page::{
        Key,
        lines::{Env, Lines, live::Live},
    },
};
use serde_json::json;

/// Put distinguishable phase and turn ages in a status with an unrelated wall-clock epoch.
fn status(phase: Phase) -> Status {
    Status {
        run: 1,
        phase,
        phase_elapsed_ms: 4000,
        turn_started_unix_ms: 9_000_000,
        turn_elapsed_ms: 17000,
        attempt: 1,
        retry: None,
        call: None,
    }
}

/// Every fact whole, in the order shown.
fn lines(live: &Live, now_ms: u64, width: usize) -> Vec<Line> {
    let facts = live.facts(now_ms, width);

    facts.into_iter().flat_map(|fact| fact.lines).collect()
}

/// Compare a complete rendered surface, retaining its wrapping boundaries.
fn text(lines: Vec<Line>) -> String {
    lines.iter().map(Line::text).collect::<Vec<_>>().join("\n")
}

/// Each owner phase has a wide and a narrow snapshot at the same supplied instant.
#[test]
fn phases_at_two_widths() {
    let cases = [
        (
            Phase::Queued,
            "queued 5s · turn 18s",
            "queued 5s ·\nturn 18s",
        ),
        (
            Phase::Requested,
            "⠹ requested 5s · turn 18s",
            "⠹ requested\n5s · turn\n18s",
        ),
        (
            Phase::Thinking,
            "⠹ thinking 5s · turn 18s",
            "⠹ thinking\n5s · turn\n18s",
        ),
        (
            Phase::Generating,
            "⠹ generating 5s · turn 18s",
            "⠹ generating\n5s · turn\n18s",
        ),
        (Phase::Tool, "⠹ tool 5s · turn 18s", "⠹ tool 5s ·\nturn 18s"),
        (
            Phase::Agents,
            "⠹ agents 5s · turn 18s",
            "⠹ agents 5s\n· turn 18s",
        ),
        (
            Phase::Approval,
            "approval 5s · turn 18s",
            "approval 5s\n· turn 18s",
        ),
        (
            Phase::Retrying,
            "⠹ retrying 5s · retry 2 in 2s · turn 18s",
            "⠹ retrying\n5s · retry 2\nin 2s · turn\n18s",
        ),
        (
            Phase::Compacting,
            "⠹ compacting 5s · turn 18s",
            "⠹ compacting\n5s · turn\n18s",
        ),
        (
            Phase::Stopping,
            "⠹ stopping 5s · turn 18s",
            "⠹ stopping\n5s · turn\n18s",
        ),
    ];

    for (phase, wide, narrow) in cases {
        let mut mirror = mirror(Vec::new());
        let mut owner = status(phase);
        if phase == Phase::Retrying {
            owner.retry = Some(Retry {
                in_ms: 3000,
                attempt: 2,
            });
        }
        mirror.apply(Event::Status(Some(owner)));
        let live = Live::new(&mirror, 1000);

        assert_eq!(text(lines(&live, 2000, 40)), wide, "{phase:?}, 40");
        assert_eq!(text(lines(&live, 2000, 12)), narrow, "{phase:?}, 12");
    }
}

/// Faults and pending consent cannot be folded or scrolled out with history.
#[test]
fn faults_and_questions() {
    let mut mirror = mirror(vec![started(1), user("work")]);
    let mut owner = status(Phase::Approval);
    owner.call = Some("rm report".into());
    mirror.status = Some(owner);
    mirror.question = Some(Question {
        call: "call-1".into(),
        loads: Vec::new(),
        why: "outside workspace".into(),
    });
    mirror.fault = Some("DiskFull: cannot write".into());
    let live = Live::new(&mirror, 1000);

    assert_eq!(
        text(lines(&live, 2000, 40)),
        "fault · DiskFull: cannot write\nallow? rm report\noutside workspace\napproval 5s · turn 18s"
    );
    let narrow = lines(&live, 2000, 12);
    assert_eq!(
        text(narrow.clone()),
        "fault ·\nDiskFull:\ncannot write\nallow? rm\nreport\noutside\nworkspace\napproval 5s\n· turn 18s"
    );
    assert_eq!(narrow[0].spans[0].0, Style::Fault);

    mirror.status = None;
    let live = Live::new(&mirror, 2000);
    assert!(text(lines(&live, 2000, 40)).contains("allow? call-1"));
    assert!(text(lines(&live, 2000, 40)).contains("DiskFull"));

    // The question says where a command would run when a profile named
    // the shell; the shell of every default says nothing.
    for (shell, asked) in [("db", "allow? db drop it"), ("shell", "allow? drop it")] {
        let records = vec![
            started(1),
            user("work"),
            call(shell, json!({"command": "drop it"})),
        ];
        let mut named = super::common::mirror(records);
        named.question = Some(Question {
            call: "a".into(),
            loads: Vec::new(),
            why: "a rule".into(),
        });
        let live = Live::new(&named, 1000);

        assert_eq!(text(lines(&live, 2000, 40)), format!("{asked}\na rule"));
    }
}

/// Working phases animate; queued and approval phases are still between timer boundaries.
#[test]
fn animation_and_still_phases() {
    for phase in [Phase::Queued, Phase::Approval, Phase::Requested] {
        let mut mirror = mirror(Vec::new());
        mirror.status = Some(status(phase));
        let live = Live::new(&mirror, 1000);
        let before = text(lines(&live, 1000, 80));
        let after = text(lines(&live, 1100, 80));

        if phase == Phase::Requested {
            assert_ne!(before, after);
        } else {
            assert_eq!(before, after);
        }
    }
}

/// The surface says when it next changes by itself: painting sooner shows nothing new.
#[test]
fn due_is_the_next_change() {
    let mut mirror = mirror(Vec::new());
    assert_eq!(Live::new(&mirror, 0).due(5), None);

    for phase in [Phase::Queued, Phase::Approval, Phase::Requested] {
        let mut owner = status(phase);
        owner.phase_elapsed_ms = 4250;
        owner.turn_elapsed_ms = 17600;
        mirror.status = Some(owner);

        let live = Live::new(&mirror, 1000);
        let now = text(lines(&live, 1030, 80));
        let due = live.due(1030).unwrap();

        assert_eq!(now, text(lines(&live, due - 1, 80)), "{phase:?}");
        assert_ne!(now, text(lines(&live, due, 80)), "{phase:?}");
    }
}

/// Retry waits round up, reach zero, and all elapsed arithmetic saturates safely.
#[test]
fn timer_boundaries() {
    let mut mirror = mirror(Vec::new());
    let mut owner = status(Phase::Retrying);
    owner.retry = Some(Retry {
        in_ms: 2001,
        attempt: 2,
    });
    mirror.status = Some(owner.clone());
    let live = Live::new(&mirror, 1000);

    assert!(text(lines(&live, 999, 80)).contains("retry 2 in 3s"));
    assert!(text(lines(&live, 1001, 80)).contains("retry 2 in 2s"));
    assert!(text(lines(&live, 9000, 80)).contains("retry 2 in 0s"));
    assert!(text(lines(&live, u64::MAX, 80)).contains("retry 2 in 0s"));

    owner.phase_elapsed_ms = u64::MAX;
    owner.turn_elapsed_ms = u64::MAX;
    mirror.status = Some(owner);
    let saturated = Live::new(&mirror, 0);
    assert!(text(lines(&saturated, u64::MAX, 80)).contains("307445734561825m51s"));
    for width in [40, 12, 1, 0] {
        assert!(
            lines(&saturated, u64::MAX, width)
                .iter()
                .all(|line| columns(&line.text()) <= width)
        );
    }
}

/// A new owner snapshot replaces ages and retry state instead of inheriting a client phase.
#[test]
fn owner_updates_and_call_label() {
    let mut mirror = mirror(Vec::new());
    let first = Live::new(&mirror, 1000);
    assert!(lines(&first, 9999, 40).is_empty());

    let mut owner = status(Phase::Tool);
    owner.call = Some("echo 世界".into());
    mirror.status = Some(owner);
    let tool = Live::new(&mirror, 1000);
    assert_eq!(
        text(lines(&tool, 2000, 40)),
        "⠹ tool 5s · turn 18s\necho 世界"
    );

    mirror.status = Some(status(Phase::Thinking));
    let thinking = Live::new(&mirror, 2000);
    assert_eq!(text(lines(&thinking, 2000, 40)), "⠋ thinking 4s · turn 17s");
    assert!(text(lines(&tool, 2000, 40)).contains("echo 世界"));
}

/// The full local end datetime is durable footer detail, including pre-epoch offsets.
#[test]
fn footer_calendar() {
    for (ms, offset, expected) in [
        (0u64, -3600, "1969-12-31 23:00"),
        (951_782_400_000, 0, "2000-02-29 00:00"),
        (4_107_542_400_000, 0, "2100-03-01 00:00"),
        (1_704_063_600_000, 3600, "2024-01-01 00:00"),
    ] {
        let mirror = mirror(vec![
            started(1),
            json!({"type": "done", "turn": 1, "outcome": "completed",
            "timing": {"total_ms": 0, "ended_unix_ms": ms, "by_phase": {}}}),
        ]);
        let env = Env {
            utc_offset_seconds: offset,
        };
        let lines = Lines::new(&mirror, &env);
        let key = Key::Footer(Id {
            seq: 0,
            part: Part::Turn,
        });

        assert_eq!(
            text(lines.body(&key, 40)),
            format!("ended · {expected}\n0 in · 0 out · 0 cached")
        );
        assert!(
            lines
                .body(&key, 12)
                .iter()
                .all(|line| columns(&line.text()) <= 12)
        );
    }
}
