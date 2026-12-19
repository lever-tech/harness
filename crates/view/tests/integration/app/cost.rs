//! The border's cost and context: the session tree, compaction gauge and fit.
use super::sessions::{at, brief, known};
use super::*;
use crate::common::attempt;
use lh_core::time::Wall;
use lh_core::usage::{Billing, UsageTotal};
use serde_json::json;

/// The rule the border is drawn with, `columns` wide.
fn rule(columns: usize) -> String {
    "─".repeat(columns)
}

/// The border row at `width` columns, without what trails.
fn border(app: &mut App, width: u16) -> String {
    app.handle(Occurrence::Resize { width, height: 6 }, 0);

    app.screen(0).lines[4].text().trim_end().to_owned()
}

/// A brief for `id` that spent `usd` on responses the provider priced.
fn paid(id: &str, usd: f64) -> Brief {
    Brief {
        usage: UsageTotal {
            cost_usd: usd,
            reported: 1,
            ..UsageTotal::default()
        },
        ..brief(id, 0)
    }
}

/// A brief with the input count and the corresponding compaction threshold.
fn gauge(mut brief: Brief, used: u64, threshold: u64) -> Brief {
    brief.context_used = Some(used);
    brief.context_tokens = Some(threshold);
    brief
}

/// A session that spent $1.50 over itself and one agent at work, for 42k
/// of a million tokens counted.
fn spending(app: &mut App) {
    let glance = Glance {
        profile: "fake".into(),
        effort: Some(Effort::Max),
        measured: Some(
            serde_json::from_value(json!({
                "prompt_tokens": 41_000,
                "completion_tokens": 1_400,
            }))
            .unwrap(),
        ),
        measured_ms: Wall::from_millis(1),
        ..Glance::default()
    };
    let head = Event::Head {
        next: 0,
        glance: Box::new(glance),
        status: None,
        runtime: lh_session::protocol::Runtime {
            context_used: Some(42_400),
            context_tokens: Some(1_000_000),
            ..Default::default()
        },
        catchup: Vec::new(),
    };

    app.open();
    app.handle(event(head), 0);
    known(
        app,
        vec![
            gauge(paid("root", 1.2), 42_400, 1_000_000),
            at(paid("root/kid", 0.3), Phase::Thinking),
        ],
        0,
    );
}

#[test]
fn the_border_gives_way_in_the_order_it_says_things() {
    let mut app = app();
    spending(&mut app);

    // What the session spent, how full its context is and how many agents
    // work come first. Where the person is stands last, at the right end.
    let spent = "─ $1.50 4% 1 agent at work ";

    assert_eq!(
        border(&mut app, 80),
        format!("{spent}{} fake max root ─", rule(37))
    );

    // The counts give way first, then the cost and the context together, then
    // the effort. The place at the right end is the last to go.
    assert_eq!(
        border(&mut app, 50),
        format!("{spent}{} fake max root ─", rule(7))
    );
    assert_eq!(
        border(&mut app, 40),
        format!("$1.50 4% 1 agent at work {} fake max root", rule(1))
    );
    assert_eq!(
        border(&mut app, 30),
        format!("─ $1.50 4% {} fake max root ─", rule(3))
    );
    assert_eq!(
        border(&mut app, 24),
        format!("$1.50 4% {} fake max root", rule(1))
    );

    // The effort goes before the profile, and the identity at the right end is cut last.
    assert_eq!(border(&mut app, 20), format!("{} fake max root ─", rule(4)));
    assert_eq!(border(&mut app, 13), "─ fake root ─");

    // The answers sit just before the name, and the left keeps what their
    // room holds whole.
    ask_to_run(&mut app, "ls");
    app.handle(
        event(Event::Status {
            status: Some(lh_core::status::Status {
                phase: Phase::Approval,
                call: Some("ls".into()),
                ..working()
            }),
            runtime: lh_session::protocol::Runtime {
                context_used: Some(42_400),
                context_tokens: Some(1_000_000),
                ..Default::default()
            },
        }),
        0,
    );
    let answers = "y allow n deny esc later";

    assert_eq!(
        border(&mut app, 80),
        format!("{spent}{} fake max {answers} root ─", rule(12))
    );
    assert_eq!(
        border(&mut app, 96),
        format!("{spent}{} fake max {answers} root ─", rule(28))
    );

    // Too little for both: the spend and the profile give way. At 32 the
    // answers and the name stay whole; at 12 the name is cut and the first
    // answer stays.
    assert_eq!(
        border(&mut app, 32),
        format!("{} y allow n deny esc later root", rule(2))
    );
    assert_eq!(border(&mut app, 12), " y allow ro…");
}

#[test]
fn the_cost_is_what_the_tree_of_the_session_spent() {
    let tree = |shown: &str, change: Vec<Brief>| {
        let mut app = App::new(shown.into(), ME.into(), origin(), Env::default(), 100, 6).unwrap();
        let mut briefs = vec![
            paid("root", 1.2),
            paid("root/kid", 0.3),
            paid("root/kid/grandkid", 0.1),
            paid("root/sib", 0.9),
            paid("other", 5.0),
        ];
        briefs.extend(change);

        app.open();
        known(&mut app, briefs, 0);

        border(&mut app, 100)
    };

    // The root counts every agent beneath it, and no other session.
    let line = tree("root", Vec::new());
    assert!(line.contains("$2.50 "), "{line}");

    // Shown as the child, it counts its own tree and no parent or sibling,
    // and the root above it runs.
    let line = tree("root/kid", vec![at(paid("root", 1.2), Phase::Thinking)]);
    assert!(line.contains("$0.40 "), "{line}");
    assert!(line.contains("1 running "), "{line}");
}

#[test]
fn the_cost_is_said_once_a_response_had_a_price() {
    let mut app = app();
    known(
        &mut app,
        vec![brief("root", 0), at(brief("root/kid", 0), Phase::Thinking)],
        0,
    );

    // No response had a price: nothing is said of a cost.
    let line = border(&mut app, 100);
    assert!(!line.contains('$'), "{line}");

    // The shown session's own brief is unpriced, but its agent's had a
    // price: the tree's known sum.
    known(&mut app, vec![brief("root", 0), paid("root/kid", 0.25)], 0);

    let line = border(&mut app, 100);
    assert!(line.contains("$0.25 "), "{line}");

    // A priced response beside one that had no price: the known sum, with
    // no mark for what the other may have spent.
    known(&mut app, vec![paid("root", 1.0), brief("root/kid", 0)], 0);

    let line = border(&mut app, 100);
    assert!(line.contains("$1.00 "), "{line}");
    assert!(!line.contains('\u{2265}'), "{line}");

    // A free response is a price known to be nothing: the provider gave it
    // with tokens spent, and it shows as the exact nothing it is.
    let free = Brief {
        usage: UsageTotal {
            prompt: 4_000,
            included: 1,
            ..UsageTotal::default()
        },
        ..brief("root", 0)
    };
    known(&mut app, vec![free], 0);

    let line = border(&mut app, 100);
    assert!(line.contains("$0.00 "), "{line}");
}

#[test]
fn an_estimate_and_the_exact_sum_are_one_total_without_a_mark() {
    let mut app = app();
    let guessed = Brief {
        usage: UsageTotal {
            estimated: 1,
            estimated_usd: 0.42,
            ..UsageTotal::default()
        },
        ..brief("root/kid", 0)
    };
    known(&mut app, vec![paid("root", 0.25), guessed], 0);

    // The exact sum and the local estimate add to one total, with no mark
    // beside it saying which part was guessed.
    let line = border(&mut app, 100);
    assert!(line.contains(" $0.67 "), "{line}");
    assert!(!line.contains('~'), "{line}");
    assert!(!line.contains("est."), "{line}");
}

#[test]
fn a_plan_session_spends_nothing_in_dollars() {
    let mut app = app();
    let plan = Brief {
        usage: UsageTotal {
            billing: Billing::Plan,
            prompt: 151_000_000,
            completion: 2_000_000,
            included: 2,
            ..UsageTotal::default()
        },
        ..brief("root", 0)
    };
    known(&mut app, vec![plan], 0);

    // A subscription bills by the month: the tokens are its own, and no
    // figure of money stands for them.
    let line = border(&mut app, 100);
    assert!(!line.contains('$'), "{line}");
}

#[test]
fn a_plan_turn_footer_counts_tokens_instead_of_unknown_spend() {
    let mut app = app();
    let glance = Glance {
        profile: "fake".into(),
        usage: UsageTotal {
            billing: Billing::Plan,
            ..UsageTotal::default()
        },
        ..Glance::default()
    };

    app.open();
    app.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(glance),
            status: None,
            runtime: lh_session::protocol::Runtime::default(),
            catchup: Vec::new(),
        }),
        0,
    );

    let records = [
        json!({"type": "started", "turn": 1, "at_ms": 0}),
        json!({
            "type": "message",
            "input": 1,
            "message": {"role": "user", "content": "hi"}
        }),
        attempt(json!({
            "usage": {"prompt_tokens": 2400, "completion_tokens": 100}
        })),
        json!({
            "type": "message",
            "message": {"role": "assistant", "content": "hello"}
        }),
        json!({
            "type": "done",
            "turn": 1,
            "outcome": "completed",
            "timing": {"total_ms": 1000, "ended_unix_ms": 0, "by_phase": {}}
        }),
    ];

    for (seq, value) in records.into_iter().enumerate() {
        let record: Record = serde_json::from_value(value).unwrap();
        app.handle(
            event(Event::Record {
                seq: seq as u64,
                record: std::sync::Arc::new(record),
            }),
            1_000,
        );
    }

    let screen = app.screen(1_000);
    let rows: Vec<String> = screen.lines.iter().map(Line::text).collect();
    let footer = rows
        .iter()
        .find(|row| row.contains("1s · "))
        .expect("turn footer");

    assert!(footer.contains("2.5k tok"), "{footer}");
    assert!(!footer.contains("unknown"), "{footer}");
}

#[test]
fn a_question_put_off_keeps_the_cost_and_the_context() {
    let mut app = app();
    spending(&mut app);
    ask_to_run(&mut app, "ls");
    app.handle(
        event(Event::Status {
            status: Some(lh_core::status::Status {
                phase: Phase::Approval,
                call: Some("ls".into()),
                ..working()
            }),
            runtime: lh_session::protocol::Runtime {
                context_used: Some(42_400),
                context_tokens: Some(1_000_000),
                ..Default::default()
            },
        }),
        0,
    );

    // Esc puts the question off without replacing the session facts.
    press(&mut app, Key::new(Code::Esc));

    let line = border(&mut app, 80);
    assert!(line.starts_with("─ $1.50 4% 1 agent at work "), "{line}");
    assert!(line.contains("approval deferred"), "{line}");
}

#[test]
fn a_profile_switch_clears_the_context_until_the_next_count() {
    let mut app = app();
    let measured = json!({"prompt_tokens": 41_000, "completion_tokens": 1_400});
    let glance = Glance {
        measured: Some(serde_json::from_value(measured).unwrap()),
        measured_ms: Wall::from_millis(1),
        ..Glance::default()
    };
    let frame = json!({
        "type": "frame",
        "endpoint": "https://example.test/v1",
        "wire": "chat_completions",
        "model": "m2",
        "max_tokens": null,
        "instructions": "be brief",
        "tools": [],
        "extra_body": null,
        "cache_ttl": null,
    });
    let recounted = attempt(json!({
        "usage": {"prompt_tokens": 41_200, "completion_tokens": 100},
        "ended_unix_ms": 2,
    }));

    app.open();
    app.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(glance),
            status: None,
            runtime: lh_session::protocol::Runtime {
                context_used: Some(42_400),
                context_tokens: Some(200_000),
                ..Default::default()
            },
            catchup: Vec::new(),
        }),
        0,
    );
    known(&mut app, vec![gauge(paid("root", 1.2), 42_400, 200_000)], 0);

    let line = border(&mut app, 100);
    assert!(line.contains("21% "), "{line}");

    // A profile switch writes a frame: what the old model was asked is no
    // longer what this one is.
    app.handle(recorded(0, frame), 0);
    app.handle(
        event(Event::Status {
            status: None,
            runtime: lh_session::protocol::Runtime {
                context_used: None,
                context_tokens: Some(200_000),
                ..Default::default()
            },
        }),
        0,
    );
    known(&mut app, vec![paid("root", 1.2)], 0);

    let line = border(&mut app, 100);
    assert!(!line.contains("42k"), "{line}");

    // The next provider count can stand alone until the owner reports
    // current input and the threshold on the new model.
    app.handle(recorded(1, recounted), 0);
    assert!(border(&mut app, 100).contains("41k "));
    app.handle(
        event(Event::Status {
            status: None,
            runtime: lh_session::protocol::Runtime {
                context_used: Some(41_300),
                context_tokens: Some(200_000),
                ..Default::default()
            },
        }),
        0,
    );

    let line = border(&mut app, 100);
    assert!(line.contains("20% "), "{line}");
}

#[test]
fn the_cost_before_the_brief_comes_is_what_the_view_holds() {
    let mut app = app();
    let usage = UsageTotal {
        cost_usd: 1.5,
        reported: 1,
        ..UsageTotal::default()
    };
    let glance = Glance {
        usage,
        ..Glance::default()
    };

    app.open();
    app.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(glance),
            status: None,
            runtime: Default::default(),
            catchup: Vec::new(),
        }),
        0,
    );

    // The session's own brief is not here yet: what the view holds, and
    // the agent's brief beneath it.
    known(&mut app, vec![paid("root/kid", 0.25)], 0);

    let line = border(&mut app, 100);
    assert!(line.contains("$1.75 "), "{line}");

    // Its brief comes: that is what it spent, not the view and the brief
    // both.
    known(&mut app, vec![paid("root", 1.2)], 0);

    let line = border(&mut app, 100);
    assert!(line.contains("$1.45 "), "{line}");
}

#[test]
fn the_compaction_gauge_uses_both_numbers_from_the_brief() {
    let mut app = app();
    let measured = json!({"prompt_tokens": 41_000, "completion_tokens": 1_400});
    let glance = Glance {
        measured: Some(serde_json::from_value(measured).unwrap()),
        ..Glance::default()
    };

    app.open();
    app.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(glance),
            status: None,
            runtime: Default::default(),
            catchup: Vec::new(),
        }),
        0,
    );

    // A brief heard before the actor's report states no window: what the
    // provider counted, alone.
    known(&mut app, vec![paid("root", 1.2)], 0);

    let line = border(&mut app, 100);
    assert!(line.contains("42k "), "{line}");

    // The owner counts additions made after the last provider measurement.
    app.handle(
        event(Event::Status {
            status: None,
            runtime: lh_session::protocol::Runtime {
                context_used: Some(80_000),
                context_tokens: Some(160_000),
                ..Default::default()
            },
        }),
        0,
    );

    let line = border(&mut app, 100);
    assert!(line.contains("50% "), "{line}");
}
