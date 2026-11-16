//! Few rows and columns: what must be read is whole while it can be, what
//! is cut says so, and the border says a part whole or not at all.
use super::navigation::selected;
use super::sessions::{brief, known};
use super::*;
use crate::common::{call, started};
use lh_core::{model::CacheTtl, usage::UsageTotal};
use lh_front::{border::Part, keys::MouseKind, width::columns};
use serde_json::json;

/// The screen at `width` by `height`, a row an entry, without what trails.
fn rows(app: &mut App, width: u16, height: u16) -> Vec<String> {
    app.handle(Occurrence::Resize { width, height }, 0);

    let lines = app.screen(0).lines;

    lines
        .iter()
        .map(|line| line.text().trim_end().to_owned())
        .collect()
}

/// The session is in `phase`, at `call` if any.
fn status(app: &mut App, phase: Phase, call: Option<&str>) {
    let status = Status {
        run: 1,
        phase,
        phase_elapsed_ms: 0,
        turn_started_unix_ms: 0,
        turn_elapsed_ms: 0,
        attempt: 1,
        retry: None,
        call: call.map(str::to_owned),
    };

    app.handle(event(Event::Status(Some(status))), 0);
}

/// The owner asks whether `command` may run.
fn ask_to_run(app: &mut App, command: &str) {
    let [_, asked] = asking("c1");

    status(app, Phase::Approval, Some(command));
    app.handle(asked, 0);
}

#[test]
fn a_question_is_whole_before_the_history_and_what_else_stands() {
    let mut app = following();
    ask_to_run(&mut app, "rm -rf /tmp/lh-nothing-here");

    // With rows to spare, the rule that asks and the time are said too.
    let wide = rows(&mut app, 60, 18).join("\n");
    assert!(wide.contains("allow? rm -rf /tmp/lh-nothing-here\nshell asks\napproval"));

    assert_eq!(
        rows(&mut app, 20, 6),
        [
            "",
            "",
            "allow? rm -rf",
            "/tmp/lh-nothing-here",
            "─ y allow · n deny ─",
            "",
        ]
    );
}

#[test]
fn what_does_not_fit_ends_in_a_mark() {
    let mut app = following();
    ask_to_run(
        &mut app,
        "rm -rf /tmp/lh-nothing-here /tmp/and-more /tmp/and-yet-more",
    );

    assert_eq!(
        rows(&mut app, 20, 6)[1..4],
        ["allow? rm -rf", "/tmp/lh-nothing-here", "/tmp/and-more… +1"]
    );
}

#[test]
fn a_question_is_its_call_whole_once_the_record_is_here() {
    let mut app = following();
    let script = "cat > /tmp/x <<'EOF'\none\ntwo\nthree\nfour\nfive\nsix\nEOF";
    let said = call("shell", serde_json::json!({"command": script}));
    let [_, asked] = asking("a");

    app.handle(recorded(0, started(1)), 0);
    app.handle(recorded(1, said), 0);

    // The status has only the command's beginning.
    status(&mut app, Phase::Approval, Some("cat > /tmp/x <<'EOF'"));
    app.handle(asked, 0);

    let tall = rows(&mut app, 30, 30).join("\n");
    let whole = "allow? cat > /tmp/x <<'EOF'\none\ntwo\nthree\nfour\nfive\nsix\nEOF\nshell asks";
    assert!(tall.contains(whole), "{tall}");

    // Where the rows are few, what is left out is counted.
    let short = rows(&mut app, 30, 10);
    let asked = short.iter().position(|row| row.starts_with("allow?"));
    assert_eq!(
        short[asked.unwrap()..][..5],
        [
            "allow? cat > /tmp/x <<'EOF'",
            "one",
            "two",
            "three",
            "four… +3"
        ]
    );
}

#[test]
fn the_mark_stands_beside_how_to_begin_only_where_all_of_it_shows() {
    let origin = Origin {
        program: "lever harness v1".into(),
        ..origin()
    };
    let mut app = App::new("root".into(), ME.into(), origin, Env::default(), 60, 18).unwrap();
    let glance = Glance {
        model: "m".into(),
        ..Glance::default()
    };
    let head = Event::Head {
        next: 0,
        glance: Box::new(glance),
        status: None,
    };

    app.open();
    app.handle(event(head), 0);

    // One clear row above it, and two cells at each side, also where
    // there is less to say.
    let screen = rows(&mut app, 80, 18);

    assert_eq!(
        screen[0..4],
        [
            "",
            "      ▄█    ▄█  lever harness v1",
            "    ▄███  ▄███  enter sends · ctrl+p every command · esc ? every key",
            "  ▄█████▄█████",
        ]
    );
    assert!(screen[0..4].iter().all(|line| columns(line) <= 78));
    // The draft stays at the bottom, with its border one row above it.
    assert!(screen[16].starts_with('─'), "{screen:#?}");

    // Too few rows for it whole, or columns for the lines beside it: the
    // lines alone, as wide as the screen.
    for (width, height) in [(80, 8), (80, 9), (53, 18)] {
        let screen = rows(&mut app, width, height).join("\n");

        assert!(!screen.contains('▄'), "{screen}");
        assert!(!screen.contains("lever harness"), "{screen}");
        assert!(screen.contains("enter sends"), "{screen}");
    }
}

#[test]
fn a_session_nothing_happened_in_says_how_to_begin() {
    let mut app = app();
    let glance = Glance {
        profile: "p".into(),
        model: "m".into(),
        shells: vec![Shell {
            name: "shell".into(),
            launcher: vec!["sh".to_owned(), "-c".to_owned()].try_into().unwrap(),
        }],
        ..Glance::default()
    };
    let head = Event::Head {
        next: 0,
        glance: Box::new(glance),
        status: None,
    };

    app.open();
    app.handle(event(head), 0);

    let screen = rows(&mut app, 60, 8);

    assert_eq!(
        screen[0..2],
        [
            "enter sends · ctrl+p every command · esc ? every key",
            "shell runs commands as `sh -c`",
        ]
    );
    assert!(screen[6].starts_with('─'), "{screen:#?}");

    // Few rows: an aside has a third of them, at the top.
    assert_eq!(
        rows(&mut app, 20, 6)[0..2],
        ["enter sends · ctrl+p", "every command · esc…"]
    );

    // The first thing that happens takes its place.
    app.handle(recorded(0, started(1)), 0);
    assert!(!rows(&mut app, 60, 8).join("\n").contains("every command"));
}

#[test]
fn a_session_nothing_happened_in_says_the_servers_it_holds_and_not_the_profiles_an_agent_may_start()
{
    let mut app = app();
    let names = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
    let glance = Glance {
        profile: "p".into(),
        model: "m".into(),
        held: [
            ("mcp".to_owned(), names(&["github"])),
            ("agent".to_owned(), names(&["lead"])),
        ]
        .into(),
        ..Glance::default()
    };
    let head = Event::Head {
        next: 0,
        glance: Box::new(glance),
        status: None,
    };

    app.open();
    app.handle(event(head), 0);

    let screen = rows(&mut app, 60, 12).join("\n");

    assert!(screen.contains("mcp servers: github"), "{screen}");
    assert!(!screen.contains("lead"), "{screen}");
}

#[test]
fn feedback_wraps_and_comes_before_the_status() {
    let mut app = following();
    let error = "cannot do that here, it is too far".into();

    status(&mut app, Phase::Thinking, None);
    app.handle(Occurrence::Down(Down::Failed { tag: 99, error }), 0);

    // The status has what the feedback left of a third of the rows.
    assert_eq!(
        rows(&mut app, 20, 9)[4..7],
        [
            "⠋ thinking 0s · tur…",
            "cannot do that here,",
            "it is too far"
        ]
    );
}

#[test]
fn the_border_says_a_part_whole_or_not_at_all() {
    let mut app = app();
    let glance = Glance {
        profile: "fake".into(),
        model: "fake-model".into(),
        ..Glance::default()
    };

    app.open();
    app.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(glance),
            status: None,
        }),
        0,
    );

    let border = |app: &mut App, width| rows(app, width, 6)[4].clone();

    assert_eq!(border(&mut app, 30), "─ root ─── fake · fake-model ─");

    // Where the person is comes before what the session runs on.
    assert_eq!(border(&mut app, 20), "─ root ────── fake ─");
    assert_eq!(border(&mut app, 12), "─ root ─────");

    // The keys that answer come before both.
    ask_to_run(&mut app, "ls");
    assert_eq!(border(&mut app, 31), " y allow · n deny · esc later ─");
    assert_eq!(border(&mut app, 30), "─ root ──── y allow · n deny ─");
    assert_eq!(border(&mut app, 12), "── y allow ─");
}

#[test]
fn the_border_says_what_a_person_weighs_before_the_next_prompt() {
    let mut app = app();
    let counted = json!({"prompt_tokens": 41_000, "completion_tokens": 200});
    let usage = UsageTotal {
        cost_usd: 1.5,
        priced: true,
        ..UsageTotal::default()
    };
    let glance = Glance {
        profile: "fake".into(),
        model: "m".into(),
        measured: Some(serde_json::from_value(counted).unwrap()),
        // Counted 17 minutes before this client began.
        measured_ms: 10 * DAY_MS - 17 * 60_000,
        cold_usd: Some(0.34),
        cache_ttl: Some(CacheTtl::OneHour),
        usage,
        ..Glance::default()
    };
    let head = |glance: &Glance| {
        event(Event::Head {
            next: 0,
            glance: Box::new(glance.clone()),
            status: None,
        })
    };

    app.open();
    app.handle(head(&glance), 0);
    app.handle(
        Occurrence::Resize {
            width: 50,
            height: 6,
        },
        0,
    );
    let border = |app: &mut App, at| app.screen(at).lines[4].text().trim_end().to_owned();

    // How much the context holds, for how long the provider still has it,
    // what the session has cost: and the minute's end is when it changes.
    assert_eq!(
        border(&mut app, 0),
        "─ root ─────── fake · m · 41k · warm 43m · $1.50 ─"
    );
    assert_eq!(app.due(0), Some(60_000));

    let minute = 60_000;
    assert!(border(&mut app, minute + 1).contains("warm 42m"));
    assert_eq!(app.due(minute + 1), Some(2 * minute));

    assert!(border(&mut app, 43 * minute - 1).contains("warm 1m"));
    assert_eq!(
        border(&mut app, 43 * minute),
        "─ root ───── fake · m · 41k · cold $0.34 · $1.50 ─"
    );
    assert_eq!(app.due(43 * minute), None);

    // With no rates nobody knows the price, and with no lifetime stated
    // nobody knows whether it is there.
    let unpriced = Glance {
        cold_usd: None,
        ..glance.clone()
    };
    app.handle(head(&unpriced), 43 * minute);
    assert!(border(&mut app, 43 * minute).contains("41k · cold · $1.50"));

    let unstated = Glance {
        cache_ttl: None,
        ..glance.clone()
    };
    app.handle(head(&unstated), 0);
    assert!(border(&mut app, 0).ends_with("fake · m · 41k · $1.50 ─"));

    // A turn at work keeps the context there: nothing is said of it.
    app.handle(head(&glance), 0);
    status(&mut app, Phase::Thinking, None);
    assert!(border(&mut app, 0).ends_with("fake · m · 41k · $1.50 ─"));

    // A file lists the parts and their order, and may list none.
    for (parts, said) in [
        (vec![Part::Profile], " fake ─"),
        (vec![Part::Cost, Part::Model, Part::Zoom], "── $1.50 · m ─"),
        (Vec::new(), "─ root ────"),
    ] {
        let origin = Origin {
            border: parts,
            ..origin()
        };
        let mut app = App::new("root".into(), ME.into(), origin, Env::default(), 50, 6).unwrap();

        app.open();
        app.handle(head(&glance), 0);
        assert!(border(&mut app, 0).contains(said), "{said}");
    }
}

#[test]
fn a_question_leaves_the_ways_out_and_up_open() {
    let mut app = following();
    sessions::known(
        &mut app,
        vec![sessions::brief("root", 2), sessions::brief("other", 1)],
        0,
    );
    ask_to_run(&mut app, "ls");
    assert_eq!(app.focus(), Focus::Question);

    // The list of sessions, and from it another one.
    assert!(press(&mut app, control('s')).is_empty());
    assert_eq!(app.focus(), Focus::Menu);
    kind(&mut app, "other");
    assert_eq!(enter(&mut app).len(), 1);
    assert_eq!(app.focus(), Focus::Composer);

    // Back, the question is still the one to answer.
    press(&mut app, control('o'));
    assert_eq!(app.focus(), Focus::Question);

    // The turn can be stopped from it.
    let stop = Intent::Send(Up::Stop {
        session: "root".into(),
    });
    assert_eq!(press(&mut app, control('c')), [stop]);
}

#[test]
fn the_default_border_says_the_effort_the_profile_chose() {
    let origin = Origin {
        border: Part::unsaid(),
        ..origin()
    };
    let mut app = App::new("root".into(), ME.into(), origin, Env::default(), 50, 6).unwrap();
    let head = |effort| {
        let glance = Glance {
            profile: "fake".into(),
            model: "m".into(),
            effort,
            ..Glance::default()
        };

        event(Event::Head {
            next: 0,
            glance: Box::new(glance),
            status: None,
        })
    };

    app.open();
    app.handle(head(Some(Effort::Max)), 0);

    let border = rows(&mut app, 50, 6)[4].clone();
    assert!(border.contains("fake · max"), "{border}");

    // No effort was chosen: the border says no more than the profile.
    app.handle(head(None), 0);

    let border = rows(&mut app, 50, 6)[4].clone();
    assert!(border.contains("fake"), "{border}");
    assert!(!border.contains("fake ·"), "{border}");
}

#[test]
fn the_mark_at_the_top_is_no_row_of_the_history() {
    let origin = Origin {
        program: "lever harness v1".into(),
        ..origin()
    };
    let mut app = App::new("root".into(), ME.into(), origin, Env::default(), 80, 18).unwrap();
    let glance = Glance {
        model: "m".into(),
        ..Glance::default()
    };

    app.open();
    app.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(glance),
            status: None,
        }),
        0,
    );
    known(&mut app, vec![brief("root/child", 3)], 0);

    let screen = rows(&mut app, 80, 18);
    let agents = screen
        .iter()
        .position(|line| line.contains("agents:"))
        .unwrap();

    assert!(agents >= 3, "{screen:#?}");

    // A press on the mark is no press on the block below it.
    app.handle(
        Occurrence::Mouse {
            kind: MouseKind::Press,
            column: 2,
            row: 1,
        },
        0,
    );
    assert_eq!(app.focus(), Focus::Composer);
    assert!(selected(&mut app).is_empty());

    // The block below the mark takes the press.
    app.handle(
        Occurrence::Mouse {
            kind: MouseKind::Press,
            column: 0,
            row: agents as u16,
        },
        0,
    );
    assert!(
        selected(&mut app).join("").contains("agents:"),
        "{screen:#?}"
    );
}

#[test]
fn the_caret_stays_at_the_bottom_under_the_mark() {
    let origin = Origin {
        program: "lever harness v1".into(),
        ..origin()
    };
    let mut app = App::new("root".into(), ME.into(), origin, Env::default(), 80, 18).unwrap();
    let glance = Glance {
        model: "m".into(),
        ..Glance::default()
    };

    app.open();
    app.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(glance),
            status: None,
        }),
        0,
    );

    assert_eq!(app.screen(0).caret, Some((17, 0)));
}
