//! Supplied observation times drive the status surface, not clocks or history events.
use super::common::*;
use lh_core::status::{Phase, Retry, Status};
use lh_core::time::Wall;
use lh_front::{Line, line::Style, width::columns};
use lh_session::{
    client::Mirror,
    history::{Called, Id, Part},
    protocol::Event,
};
use lh_view::{
    outline::Content,
    page::{
        Key,
        lines::{
            Env, Lines,
            live::{Live, Waiting},
        },
    },
};
use serde_json::json;

/// Put distinguishable phase and turn ages in a status with an unrelated wall-clock epoch.
fn status(phase: Phase) -> Status {
    Status {
        run: 1,
        phase,
        phase_elapsed_ms: 4000,
        turn_started_unix_ms: Wall::from_millis(9_000_000),
        turn_elapsed_ms: 17000,
        attempt: 1,
        retry: None,
        call: None,
    }
}

/// The question a mirror's state holds, as the panel reads it: the call's
/// record where the history has one, and what the question says.
fn waiting<'a>(mirror: &'a Mirror, call: &'a str, why: &'a str) -> Waiting<'a> {
    Waiting {
        call_id: call,
        call: mirror.history().waiting(call).map(Called::call),
        why,
        loads: &[],
        from: None,
        total: 1,
    }
}

/// Every fact whole, in the order shown.
fn lines(live: &Live<'_>, width: usize, waiting: Option<&Waiting<'_>>) -> Vec<Line> {
    let facts = live.facts_with(width, waiting);

    facts.into_iter().flat_map(|fact| fact.lines).collect()
}

/// Compare a complete rendered surface, retaining its wrapping boundaries.
fn text(lines: Vec<Line>) -> String {
    lines.iter().map(Line::text).collect::<Vec<_>>().join("\n")
}

#[test]
fn compact_phases_stay_on_the_border() {
    // The border says the word alone: the frames are the transcript's, and
    // an animation there spends no cell here.
    let cases = [
        (Phase::Queued, Some("queued")),
        (Phase::Requested, Some("request")),
        (Phase::Thinking, Some("thinking")),
        (Phase::Generating, Some("writing")),
        (Phase::Tool, Some("tool")),
        (Phase::Agents, Some("agents")),
        (Phase::Approval, None),
        (Phase::Retrying, Some("retry 2 in 2s")),
        (Phase::Offline, Some("offline")),
        (Phase::Compacting, Some("compacting")),
        (Phase::Stopping, Some("stopping")),
    ];

    for (phase, expected) in cases {
        let mut mirror = mirror(Vec::new());
        let mut owner = status(phase);
        if phase == Phase::Retrying {
            owner.retry = Some(Retry {
                in_ms: 3000,
                attempt: 2,
            });
        }
        mirror.apply(
            Event::Status {
                status: Some(owner),
                runtime: Default::default(),
            },
            None,
            0,
            0,
        );
        let live = Live::new(&mirror, 1000);

        assert_eq!(live.phase(2000).as_deref(), expected, "{phase:?}");
        if phase == Phase::Offline {
            assert_eq!(
                live.retry_due(2000),
                None,
                "offline phase does not count down"
            );
        }
        assert!(lines(&live, 12, None).is_empty(), "{phase:?}");
    }
}

/// Pending consent says what is asked and why, in the call's own words
/// where the record has them and the question's where it does not.
#[test]
fn a_question_says_what_is_asked_and_why() {
    let mut mirror = mirror(vec![started(1), user("work")]);
    let mut owner = status(Phase::Approval);
    owner.call = Some("rm report".into());
    mirror.status = Some(owner);
    let question = waiting(&mirror, "call-1", "outside workspace");
    let live = Live::new(&mirror, 1000);

    assert_eq!(
        text(lines(&live, 40, Some(&question))),
        "allow? rm report\noutside workspace"
    );
    let narrow = lines(&live, 12, Some(&question));
    assert_eq!(
        text(narrow.clone()),
        "allow? rm\nreport\noutside\nworkspace"
    );
    assert_eq!(narrow[0].spans[0].style, Style::Ask);

    // The history still has no record of the call, and the status left with
    // the phase: what is asked is the question's own name for it.
    mirror.status = None;
    let live = Live::new(&mirror, 2000);
    let question = waiting(&mirror, "call-1", "outside workspace");
    assert!(text(lines(&live, 40, Some(&question))).contains("allow? call-1"));

    // The question says where a command would run when a profile named
    // the shell; the shell of every default says nothing.
    for (shell, asked) in [("db", "allow? db drop it"), ("shell", "allow? drop it")] {
        let records = vec![
            started(1),
            user("work"),
            call(shell, json!({"command": "drop it"})),
        ];
        let named = super::common::mirror(records);
        let question = waiting(&named, "a", "a rule");
        let live = Live::new(&named, 1000);

        assert_eq!(
            text(lines(&live, 40, Some(&question))),
            format!("{asked}\na rule")
        );
    }
}

/// The border's word is the same on every frame of a phase, and none of them
/// asks for one: the transcript's mark moves on its own clock, not this one.
#[test]
fn a_phase_names_itself_and_asks_for_no_frame() {
    let mut mirror = mirror(Vec::new());
    assert_eq!(Live::new(&mirror, 0).retry_due(5), None);

    for phase in [
        Phase::Queued,
        Phase::Approval,
        Phase::Requested,
        Phase::Thinking,
    ] {
        mirror.status = Some(status(phase));
        let live = Live::new(&mirror, 1000);
        let current = live.phase(1030);

        // The border is still on every frame: nothing animates it.
        assert_eq!(current, live.phase(1050));
        assert_eq!(current, live.phase(9000));
        assert_eq!(live.retry_due(1030), None, "{phase:?}");
        assert_eq!(live.retry_due(u64::MAX), None, "{phase:?}");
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
    mirror.status = Some(owner);
    let live = Live::new(&mirror, 1000);

    assert_eq!(live.retry_due(1000), Some(1001));
    assert_eq!(live.retry_due(1001), Some(2001));
    assert_eq!(live.phase(999).as_deref(), Some("retry 2 in 3s"));
    assert_eq!(live.phase(1001).as_deref(), Some("retry 2 in 2s"));
    assert_eq!(live.phase(9000).as_deref(), Some("retry 2 in 0s"));
    assert_eq!(live.phase(u64::MAX), live.phase(9000));
    assert_eq!(live.retry_due(9000), None);
}

#[test]
fn a_status_call_label_does_not_repeat_the_transcript() {
    let mut mirror = mirror(Vec::new());
    let mut owner = status(Phase::Tool);
    owner.call = Some("echo 世界".into());
    mirror.status = Some(owner);
    let tool = Live::new(&mirror, 1000);

    assert_eq!(tool.phase(2000).as_deref(), Some("tool"));
    assert!(lines(&tool, 40, None).is_empty());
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
