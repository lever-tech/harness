//! Few rows and columns: what must be read is whole while it can be, what
//! is cut says so, and the border says a part whole or not at all.
use super::sessions::{brief, known};
use super::*;
use crate::common::{call, started, user};
use lh_client::protocol::CacheOutcome;
use lh_core::time::Wall;
use lh_core::{model::CacheTtl, tool::Builtin, usage::UsageTotal};
use lh_front::{border::Part, keys::MouseKind, width::columns};
use serde_json::json;

/// The screen at `width` by `height`, a row an entry, without what trails.
fn rows(app: &mut App, width: u16, height: u16) -> Vec<String> {
    rows_at(app, width, height, 0)
}

/// That screen at `now_ms`.
fn rows_at(app: &mut App, width: u16, height: u16, now_ms: u64) -> Vec<String> {
    app.handle(Occurrence::Resize { width, height }, now_ms);

    let lines = app.screen(now_ms).lines;

    lines
        .iter()
        .map(|line| line.text().trim_end().to_owned())
        .collect()
}

#[test]
fn a_question_is_whole_over_the_draft_and_what_else_stands() {
    let mut app = following();
    ask_to_run(&mut app, "rm -rf /tmp/lh-nothing-here");

    // With rows to spare, show the rule that asks too: the question is the
    // last rows over the draft's border, here two of them.
    let wide = rows(&mut app, 60, 18);
    assert_eq!(
        &wide[14..16],
        ["allow? rm -rf /tmp/lh-nothing-here", "shell asks"],
        "{wide:?}"
    );

    // Six rows: the question takes the last two over the border, the rule
    // that asks gives way, and the history keeps what is left above them.
    assert_eq!(
        rows(&mut app, 20, 6),
        [
            "",
            "",
            "allow? rm -rf",
            "/tmp/lh-nothing-here",
            " y allow n deny root",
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
fn the_banner_aligns_three_lines_with_the_mark_and_clips_on_narrow_screens() {
    let origin = Origin {
        program: "lever harness v1".into(),
        ..origin()
    };
    let mut app = App::new("root".into(), ME.into(), origin, Env::default(), 80, 18).unwrap();
    let names = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
    let mut primary = shell("shell", &["/bin/sh", "-c"]);
    primary.cwd = Some("/work/project".into());
    let mut db = shell("db", &["psql"]);
    db.cwd = Some("/srv/db".into());
    let glance = Glance {
        model: "m".into(),
        shells: vec![primary, db],
        held: [(
            Builtin::Mcp,
            names(&[
                "airtable",
                "calendars",
                "figma",
                "gmail",
                "mixpanel",
                "slack",
            ]),
        )]
        .into(),
        ..Glance::default()
    };
    let head = Event::Head {
        next: 0,
        glance: Box::new(glance),
        status: None,
        runtime: Default::default(),
        catchup: Vec::new(),
    };

    app.open();
    app.handle(event(head), 0);

    // One clear row above the 3-row mark, two cells of horizontal padding,
    // and exactly 3 content lines aligned with the mark: version, shells, mcp.
    let screen = rows(&mut app, 80, 18);

    assert_eq!(
        screen[0..5],
        [
            "",
            "      ▄█    ▄█  lever harness v1",
            "    ▄███  ▄███  shell: cwd=/work/project · db: cwd=/srv/db",
            "  ▄█████▄█████  mcp: airtable, calendars, figma, gmail, mixpanel, slack",
            "",
        ]
    );
    assert!(screen[0..4].iter().all(|line| columns(line) <= 78));
    // The version suffix in the banner is styled muted (gray).
    let styled = app.screen(0);
    assert!(
        styled.lines[1].spans.iter().any(
            |span| span.style == lh_front::line::Style::Heading && span.text == "lever harness"
        ),
        "{:?}",
        styled.lines[1].spans
    );
    assert!(
        styled.lines[1]
            .spans
            .iter()
            .any(|span| span.style == lh_front::line::Style::Muted && span.text == " v1"),
        "{:?}",
        styled.lines[1].spans
    );
    // The draft stays at the bottom, with its border one row above it.
    assert!(screen[16].ends_with(" m root ─"), "{screen:#?}");

    // Short screens still show the banner in the scrollable history (no height cap).
    let short = rows(&mut app, 80, 8);
    assert!(short[1].contains("lever harness v1"), "{short:#?}");

    // Too few columns for the 3-row mark: show the compact 2-triangle mark `🭊🭊`
    // and `[N more]` when shell/mcp items do not fit.
    let narrow = rows(&mut app, 30, 10);
    assert_eq!(
        narrow[0..4],
        [
            "🭊🭊 lever harness v1",
            "shell: cwd=/work/pro… [1 more]",
            "mcp: airtable [5 more]",
            "",
        ]
    );
    assert!(narrow[0..3].iter().all(|line| !line.contains('▄')));
}

#[test]
fn a_session_with_no_shells_and_no_servers_says_so_beside_the_mark() {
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
            runtime: Default::default(),
            catchup: Vec::new(),
        }),
        0,
    );

    // A session with nothing to run commands in and no server says so on
    // its own row, beside the whole mark.
    let screen = rows(&mut app, 80, 18);

    assert_eq!(
        screen[0..5],
        [
            "",
            "      ▄█    ▄█  lever harness v1",
            "    ▄███  ▄███  no shells",
            "  ▄█████▄█████  no mcp",
            "",
        ]
    );
}

#[test]
fn a_directory_under_the_hosts_home_reads_from_the_tilde_and_no_other_does() {
    let at = |name: &str, cwd: &str| {
        let mut shell = shell(name, &["/bin/sh", "-c"]);
        shell.cwd = Some(cwd.into());

        shell
    };
    let banner = |home: Option<&str>| {
        let origin = Origin {
            program: "lever harness v1".into(),
            ..origin()
        };
        let mut app = App::new("root".into(), ME.into(), origin, Env::default(), 100, 18).unwrap();
        let glance = Glance {
            home: home.map(Into::into),
            shells: vec![
                at("shell", "/home/user/me"),
                at("db", "/home/userX"),
                at("api", "/home/user"),
            ],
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

        rows(&mut app, 100, 18)[2].clone()
    };

    // The host's home, and a directory under it, read from the `~`. Only
    // whole components are the home: a directory that begins with the same
    // letters is another one and stays whole.
    assert_eq!(
        banner(Some("/home/user")),
        "    ▄███  ▄███  shell: cwd=~/me · db: cwd=/home/userX · api: cwd=~"
    );

    // A host that names no home shows every directory whole.
    assert_eq!(
        banner(None),
        "    ▄███  ▄███  shell: cwd=/home/user/me · db: cwd=/home/userX · api: cwd=/home/user"
    );
}

#[test]
fn the_banner_stays_at_the_top_of_the_scrollable_conversation() {
    let origin = Origin {
        program: "lever harness v1".into(),
        ..origin()
    };
    let mut app = App::new("root".into(), ME.into(), origin, Env::default(), 80, 12).unwrap();
    let mut sh = shell("shell", &["sh", "-c"]);
    sh.cwd = Some("/work".into());
    let glance = Glance {
        profile: "p".into(),
        model: "m".into(),
        shells: vec![sh],
        ..Glance::default()
    };
    let head = Event::Head {
        next: 0,
        glance: Box::new(glance),
        status: None,
        runtime: Default::default(),
        catchup: Vec::new(),
    };

    app.open();
    app.handle(event(head), 0);

    // Before any message: banner at top, with the shells it runs, the MCP
    // servers it has none of said so, and the whole mark beside them.
    let before = rows(&mut app, 80, 12);
    assert_eq!(
        before[0..5],
        [
            "",
            "      ▄█    ▄█  lever harness v1",
            "    ▄███  ▄███  shell: cwd=/work",
            "  ▄█████▄█████  no mcp",
            "",
        ]
    );

    // First message arrives: the banner is NOT replaced, and the short
    // conversation stands right under it, at the top of the screen.
    app.handle(recorded(0, started(1)), 0);
    app.handle(recorded(1, user("hello there")), 0);
    let after_first = rows(&mut app, 80, 12);
    assert_eq!(after_first[1], "      ▄█    ▄█  lever harness v1");
    assert_eq!(after_first[3], "  ▄█████▄█████  no mcp");
    assert_eq!(after_first[5], "hello there");

    // Conversation grows past the viewport: the banner scrolls off the top.
    let mut seq = 2;
    for n in 0..8 {
        app.handle(recorded(seq, user(&format!("prompt {n}"))), 0);
        seq += 1;
        app.handle(recorded(seq, answer(&format!("reply {n}"))), 0);
        seq += 1;
    }
    let scrolled = rows(&mut app, 80, 12);
    assert!(!scrolled.join("\n").contains("lever harness v1"));
    assert!(scrolled.join("\n").contains("reply 7"));

    // Scrolling back up brings the banner into sight and pins the top when more arrives.
    for _ in 0..6 {
        press(&mut app, Key::new(Code::PageUp));
    }
    let at_top = rows(&mut app, 80, 12);
    assert_eq!(at_top[1], "      ▄█    ▄█  lever harness v1");
    assert_eq!(at_top[5], "hello there");

    app.handle(recorded(seq, user("more later")), 0);
    let still_top = rows(&mut app, 80, 12);
    assert_eq!(still_top[1], "      ▄█    ▄█  lever harness v1");
}

#[test]
fn a_session_nothing_happened_in_says_the_servers_it_holds_and_not_the_profiles_an_agent_may_start()
{
    let origin = Origin {
        program: "lever harness v1".into(),
        ..origin()
    };
    let mut app = App::new("root".into(), ME.into(), origin, Env::default(), 60, 12).unwrap();
    let names = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
    let glance = Glance {
        profile: "p".into(),
        model: "m".into(),
        held: [
            (Builtin::Mcp, names(&["github"])),
            (Builtin::Agent, names(&["lead"])),
        ]
        .into(),
        ..Glance::default()
    };
    let head = Event::Head {
        next: 0,
        glance: Box::new(glance),
        status: None,
        runtime: Default::default(),
        catchup: Vec::new(),
    };

    app.open();
    app.handle(event(head), 0);

    let screen = rows(&mut app, 60, 12).join("\n");

    assert!(screen.contains("no shells"), "{screen}");
    assert!(screen.contains("mcp: github"), "{screen}");
    assert!(!screen.contains("lead"), "{screen}");
}

#[test]
fn feedback_is_cut_on_the_border_and_the_phase_takes_its_side_back() {
    let mut app = following();
    let error = lh_client::protocol::WireError {
        code: "Error".into(),
        summary: "cannot do that here, it is too far".into(),
        detail: None,
    };

    status(&mut app, Phase::Thinking, None);
    app.handle(Occurrence::Down(Down::Failed { tag: 99, error }), 0);

    // A notice replaces everything on the right of the border for its three
    // seconds. At this width it leaves no room for a rule or the name, and
    // one too long for the row ends in a mark. It costs the history no row.
    let lines = rows(&mut app, 20, 9);
    assert_eq!(lines[7], " cannot do that her…", "{lines:?}");

    // The phase is the word alone: the frames are the transcript's. A space
    // keeps the rule that fills the row off it.
    let later = rows_at(&mut app, 20, 9, 3_000);
    assert_eq!(later[7], "──── thinking root ─", "{later:?}");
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
            runtime: Default::default(),
            catchup: Vec::new(),
        }),
        0,
    );

    let border = |app: &mut App, width| rows(app, width, 6)[4].clone();
    let rule = |columns: usize| "─".repeat(columns);

    assert_eq!(
        border(&mut app, 30),
        format!("{} fake fake-model root ─", rule(7))
    );

    // The name stands at the right end. The profile and the model are each
    // said whole or not at all.
    assert_eq!(border(&mut app, 20), format!("{} fake root ─", rule(8)));
    assert_eq!(border(&mut app, 13), "─ fake root ─");

    // The keys that answer sit before the name, and the profile gives way to them.
    ask_to_run(&mut app, "ls");
    assert_eq!(border(&mut app, 33), "─ y allow n deny esc later root ─");
    // At 30 the answers leave the name whole, with no rule before them.
    assert_eq!(border(&mut app, 30), " y allow n deny esc later root");

    // At 13 the name stands whole beside the first answer.
    assert_eq!(border(&mut app, 13), " y allow root");
    // At 12 the name is cut, and the first answer stays whole.
    assert_eq!(border(&mut app, 12), " y allow ro…");
}

#[test]
fn the_border_says_what_a_person_weighs_before_the_next_prompt() {
    let mut app = app();
    let counted = json!({"prompt_tokens": 41_000, "completion_tokens": 1_400});
    let usage = UsageTotal {
        cost_usd: 1.5,
        reported: 1,
        ..UsageTotal::default()
    };
    let glance = Glance {
        profile: "fake".into(),
        model: "m".into(),
        measured: Some(serde_json::from_value(counted).unwrap()),
        // Counted 17 minutes before this client began.
        measured_ms: Wall::from_millis(10 * DAY_MS - 17 * 60_000),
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
            runtime: Default::default(),
            catchup: Vec::new(),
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

    // What the session spent and how full its context is stand after where
    // the person is, and for how long the provider still has the context
    // after what it runs on: the minute's end is when it changes.
    let spent = "─ $1.50 42k ";
    let rule = |columns: usize| "─".repeat(columns);

    assert_eq!(
        border(&mut app, 0),
        format!("{spent}{} fake m warm 43m root ─", rule(15))
    );
    assert_eq!(app.due(0), Some(60_000));

    let minute = 60_000;
    assert!(border(&mut app, minute + 1).contains("warm 42m"));
    assert_eq!(app.due(minute + 1), Some(2 * minute));

    assert!(border(&mut app, 43 * minute - 1).contains("warm 1m"));
    // lh's countdown is out. Whether the provider still holds it, only a
    // request that finds none says: the row says which clock ran out.
    assert_eq!(
        border(&mut app, 43 * minute),
        format!("{spent}{} fake m stale $0.34 root ─", rule(12))
    );
    assert_eq!(app.due(43 * minute), None);

    // With no rates nobody knows the price, and with no lifetime stated
    // nobody knows whether it is there.
    let unpriced = Glance {
        cold_usd: None,
        ..glance.clone()
    };
    app.handle(head(&unpriced), 43 * minute);
    assert!(border(&mut app, 43 * minute).contains("fake m stale"));

    let unstated = Glance {
        cache_ttl: None,
        ..glance.clone()
    };
    app.handle(head(&unstated), 0);
    assert!(border(&mut app, 0).ends_with(" fake m root ─"));

    // A turn at work keeps the context there: nothing is said of it.
    app.handle(head(&glance), 0);
    status(&mut app, Phase::Thinking, None);
    assert!(border(&mut app, 0).ends_with("thinking fake m root ─"));

    // A file lists the parts of the right and their order, and may list
    // none: the cost and the context stand at the left either way.
    for (parts, said) in [
        (
            vec![Part::Profile],
            format!("{spent}{} fake root ─", rule(26)),
        ),
        (
            vec![Part::Model, Part::Profile],
            format!("{spent}{} m fake root ─", rule(24)),
        ),
        // Nothing on the right but the name, so the fill runs up to it.
        (Vec::new(), format!("{spent}{} root ─", rule(31))),
    ] {
        let mut origin = origin();
        origin.status.right = parts;
        let mut app = App::new("root".into(), ME.into(), origin, Env::default(), 50, 6).unwrap();

        app.open();
        app.handle(head(&glance), 0);
        assert_eq!(border(&mut app, 0), said);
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
        children: false,
    });
    assert_eq!(press(&mut app, control('c')), [stop]);
}

#[test]
fn the_default_border_says_the_effort_the_profile_chose() {
    let mut origin = origin();
    origin.status = lh_front::border::Status::default();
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
            runtime: Default::default(),
            catchup: Vec::new(),
        })
    };

    app.open();
    app.handle(head(Some(Effort::Max)), 0);

    let border = rows(&mut app, 50, 6)[4].clone();
    assert!(
        border.starts_with("─ fake m max ") && border.ends_with(" root ─"),
        "{border}"
    );

    // No effort was chosen: the border says no more than the profile.
    app.handle(head(None), 0);

    let border = rows(&mut app, 50, 6)[4].clone();
    assert!(
        border.starts_with("─ fake m ") && border.ends_with(" root ─"),
        "{border}"
    );
    assert!(!border.contains(" max"), "{border}");

    // What the session spent stands after the model, on the left, whatever the
    // right lists.
    known(
        &mut app,
        vec![Brief {
            usage: UsageTotal {
                cost_usd: 1.5,
                reported: 1,
                ..UsageTotal::default()
            },
            ..brief("root", 0)
        }],
        0,
    );

    let border = rows(&mut app, 50, 6)[4].clone();
    assert!(
        border.starts_with("─ fake m $1.50 ") && border.ends_with(" root ─"),
        "{border}"
    );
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
            runtime: Default::default(),
            catchup: Vec::new(),
        }),
        0,
    );

    // The mark stands in the rows the history has not begun at.
    let screen = rows(&mut app, 80, 18);
    assert!(screen[1].contains('▄'), "{screen:#?}");

    // A press on it is a press on no block: nothing folds, nothing moves.
    let before = rows(&mut app, 80, 18);
    app.handle(
        Occurrence::Mouse {
            kind: MouseKind::Press,
            column: 2,
            row: 1,
        },
        0,
    );
    assert_eq!(app.focus(), Focus::Composer);
    assert_eq!(rows(&mut app, 80, 18), before, "a banner is no block");

    // Once something was said, the banner remains above it and still ignores presses,
    // while the prompt below takes the press.
    app.handle(recorded(0, started(1)), 0);
    app.handle(recorded(1, user("hello there")), 0);

    let screen = rows(&mut app, 80, 18);
    assert!(screen[1].contains('▄'), "{screen:#?}");
    app.handle(
        Occurrence::Mouse {
            kind: MouseKind::Press,
            column: 2,
            row: 1,
        },
        0,
    );
    assert_eq!(app.focus(), Focus::Composer);
    assert_eq!(rows(&mut app, 80, 18), screen, "a banner is no block");

    let said = screen
        .iter()
        .position(|line| line.contains("hello there"))
        .unwrap();
    assert_eq!(said, 5, "{screen:#?}");

    app.handle(
        Occurrence::Mouse {
            kind: MouseKind::Press,
            column: 0,
            row: said as u16,
        },
        0,
    );
    assert_eq!(app.focus(), Focus::Composer);
    assert_eq!(
        read_here(&mut app).as_deref(),
        Some("hello there"),
        "the block pressed is the one read"
    );
}

#[test]
fn a_menu_keeps_the_query_at_the_bottom_and_the_list_over_its_border() {
    let mut app = following();
    kind(&mut app, "/e");

    // Rows to spare: the list over the border, and the query under it.
    let screen = rows(&mut app, 40, 10);
    assert!(screen[8].starts_with("─ commands "), "{screen:#?}");
    assert_eq!(screen[9], "e");
    assert_eq!(app.screen(0).caret, Some((9, 1)));

    // Few rows: the list gives way first, then the border, and the query is
    // what stays with the caret on it.
    let screen = rows(&mut app, 40, 3);
    assert!(!screen[0].is_empty() && !screen[0].starts_with('─'));
    assert!(screen[1].starts_with("─ commands "), "{screen:#?}");
    assert_eq!(screen[2], "e");
    assert_eq!(app.screen(0).caret, Some((2, 1)));

    let screen = rows(&mut app, 40, 2);
    assert!(screen[0].starts_with("─ commands ") && screen[1] == "e");

    assert_eq!(rows(&mut app, 40, 1), ["e"]);
    assert_eq!(app.screen(0).caret, Some((0, 1)));
}

#[test]
fn a_menu_is_exactly_as_tall_as_asked_with_the_caret_in_the_query() {
    let mut app = following();
    kind(&mut app, "/");

    for height in [0u16, 1, 2, 3, 6, 18] {
        for width in [0u16, 1, 2, 5, 12, 40] {
            let screen = rows(&mut app, width, height);

            assert_eq!(screen.len(), usize::from(height), "{width}x{height}");
            assert!(
                screen
                    .iter()
                    .all(|row| columns(row) <= usize::from(width) || width == 0),
                "{width}x{height}: {screen:#?}"
            );

            if width == 0 || height == 0 {
                continue;
            }

            // The border stands over the query, and the caret is on the
            // last row, which is the query's.
            assert_eq!(
                app.screen(0).caret,
                Some((height - 1, 0)),
                "{width}x{height}: {screen:#?}"
            );
            if height > 1 {
                assert!(
                    screen[usize::from(height) - 2].starts_with('─'),
                    "{width}x{height}: {screen:#?}"
                );
            }

            // Rows to spare: what the menu lists stands over the border.
            if width >= 12 && height > 2 {
                assert!(
                    !screen[0].is_empty() && !screen[0].starts_with('─'),
                    "{width}x{height}: {screen:#?}"
                );
            }
        }
    }
}

#[test]
fn what_is_typed_stands_under_the_border_with_the_caret_on_it() {
    let mut app = following();
    kind(&mut app, "/effort");

    for (width, height) in [(40u16, 18u16), (12, 6), (8, 4)] {
        let screen = rows(&mut app, width, height);

        assert_eq!(
            screen[usize::from(height) - 1],
            "effort",
            "{width}x{height}"
        );
        assert_eq!(
            app.screen(0).caret,
            Some((height - 1, 6)),
            "{width}x{height}"
        );
    }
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
            runtime: Default::default(),
            catchup: Vec::new(),
        }),
        0,
    );

    assert_eq!(app.screen(0).caret, Some((17, 0)));
}

#[test]
fn the_border_says_why_the_cache_is_cold() {
    let mut app = app();
    let counted = json!({"prompt_tokens": 41_000, "completion_tokens": 1_400});
    let usage = UsageTotal {
        cost_usd: 1.5,
        reported: 1,
        ..UsageTotal::default()
    };
    let glance = |outcome| Glance {
        profile: "fake".into(),
        model: "m".into(),
        measured: Some(serde_json::from_value(counted.clone()).unwrap()),
        // Counted 17 minutes before this client began.
        measured_ms: Wall::from_millis(10 * DAY_MS - 17 * 60_000),
        cold_usd: Some(0.34),
        cache_ttl: Some(CacheTtl::OneHour),
        cache_outcome: outcome,
        usage: usage.clone(),
        ..Glance::default()
    };
    let head = |glance: &Glance| {
        event(Event::Head {
            next: 0,
            glance: Box::new(glance.clone()),
            status: None,
            runtime: Default::default(),
            catchup: Vec::new(),
        })
    };
    let at = |app: &mut App, glance: &Glance, width, now_ms| {
        app.handle(head(glance), now_ms);
        app.handle(Occurrence::Resize { width, height: 6 }, now_ms);
        app.screen(now_ms).lines[4].text().trim_end().to_owned()
    };
    let spent = "─ $1.50 42k ";
    let rule = |columns: usize| "─".repeat(columns);

    app.open();

    // A request that found the cache says what the border always said, from
    // the minute the provider was given the prompt. So does one that wrote the
    // prefix again: the next request finds a cache either way.
    for found in [
        CacheOutcome::Hit,
        CacheOutcome::Wrote,
        // A wire that counts no cache, or a session's first request, leaves
        // lh's countdown alone.
        CacheOutcome::Unknown,
    ] {
        let row = at(&mut app, &glance(Some(found)), 50, 0);
        assert_eq!(row, format!("{spent}{} fake m warm 43m root ─", rule(15)));
        assert_eq!(app.due(0), Some(60_000));
    }

    // One that found none says so, and why, whatever lh's countdown says: the
    // provider's own count is the fact, and no minute of the countdown changes
    // it. The end of that countdown does, and is when the border turns.
    for (miss, said) in [
        (CacheOutcome::Rebuilt, "miss:new"),
        (CacheOutcome::Lapsed, "miss:timer"),
        (CacheOutcome::Unexplained, "miss"),
    ] {
        let row = at(&mut app, &glance(Some(miss)), 50, 0);
        assert_eq!(
            row,
            format!("{spent}{} fake m {said} root ─", rule(23 - columns(said)))
        );
        // lh's countdown for that request was 17 minutes old, of the hour it
        // counted: the part turns when the rest of it is out.
        assert_eq!(app.due(0), Some(43 * 60_000));
        assert_eq!(
            at(&mut app, &glance(Some(miss)), 50, 60_000),
            format!("{spent}{} fake m {said} root ─", rule(23 - columns(said)))
        );
        assert_eq!(app.due(60_000), Some(43 * 60_000));

        // Past it, the miss is older than the lifetime lh counted for it, and
        // the part says what the countdown says.
        assert_eq!(
            at(&mut app, &glance(Some(miss)), 50, 43 * 60_000),
            format!("{spent}{} fake m stale $0.34 root ─", rule(12))
        );
        assert_eq!(app.due(43 * 60_000), None);
    }

    // A column the words cost, where the columns run short: the count goes
    // first, the identity stays at the right end and goes last, and a part
    // itself always goes whole. Each row here is one app's, laid once, so nothing
    // but the width and the words decides it.
    let row = |outcome, width, now_ms| {
        let mut fresh = super::app();
        fresh.open();
        at(&mut fresh, &glance(outcome), width, now_ms)
    };
    let timer = Some(CacheOutcome::Lapsed);
    assert_eq!(row(timer, 34, 0), "$1.50 42k ─ fake m miss:timer root");
    assert_eq!(row(timer, 33, 0), "$1.50 ──── fake m miss:timer root");
    let stale_at = 43 * 60_000;
    assert_eq!(
        row(None, 35, stale_at),
        "$1.50 42k ─ fake m stale $0.34 root"
    );
    assert_eq!(
        row(None, 34, stale_at),
        "$1.50 ──── fake m stale $0.34 root"
    );
    // The shorter reason keeps the count at these narrower widths.
    assert_eq!(
        row(Some(CacheOutcome::Unexplained), 32, 0),
        "─ $1.50 42k ─ fake m miss root ─"
    );
    assert_eq!(
        row(Some(CacheOutcome::Unexplained), 31, 0),
        "$1.50 42k ──── fake m miss root"
    );
    assert_eq!(
        row(Some(CacheOutcome::Unexplained), 30, 0),
        "$1.50 42k ─── fake m miss root"
    );

    // A reason is a part of the right like any other: whole or not at all, and
    // never cut into a word that says something else.
    let miss = glance(Some(CacheOutcome::Unexplained));
    assert_eq!(
        at(&mut app, &miss, 44, 0),
        format!("{spent}{} fake m miss root ─", rule(13))
    );
    assert_eq!(at(&mut app, &miss, 30, 0), "$1.50 42k ─── fake m miss root");
    assert_eq!(at(&mut app, &miss, 18, 0), "─ fake m miss root");

    let rebuilt = glance(Some(CacheOutcome::Rebuilt));
    assert_eq!(
        at(&mut app, &rebuilt, 36, 0),
        format!("{spent}{} fake m miss:new root ─", rule(1))
    );
    assert_eq!(
        at(&mut app, &rebuilt, 32, 0),
        "$1.50 42k ─ fake m miss:new root"
    );
    // Narrow enough to lose the cost and the reason: the name and the model stay
    // whole, and the reason goes rather than a part of it standing for the whole.
    assert_eq!(at(&mut app, &rebuilt, 18, 0), "──── fake m root ─");

    // With nothing measured of the cache, the row is the one it always was.
    let unstated = glance(None);
    assert_eq!(
        at(&mut app, &unstated, 50, 0),
        format!("{spent}{} fake m warm 43m root ─", rule(15))
    );
    let stale = 43 * 60_000;
    assert_eq!(
        at(&mut app, &unstated, 50, stale),
        format!("{spent}{} fake m stale $0.34 root ─", rule(12))
    );
}

#[test]
fn a_sessions_first_request_says_what_the_countdown_says() {
    use lh_client::record::Record;

    // OpenAI's shape: a cache read counted, no write counted. The first
    // request of a session reads nothing because nothing is there yet, and lh
    // has no cache of its own to have seen go: the border keeps its countdown.
    let log = |read: u64| {
        let log: Vec<Record> = vec![
            serde_json::from_value(json!({"type": "session", "version": lh_client::record::VERSION,
                "shells": [{"name": "shell", "launcher": ["sh", "-c"]}],
                "directory": "/", "created_ms": 1}))
            .unwrap(),
            serde_json::from_value(json!({"type": "frame", "endpoint": "https://example.test/v1",
                "wire": "chat_completions", "model": "gpt", "max_tokens": null,
                "instructions": "be brief", "tools": [{"name": "shell", "parameters": {"properties": {}}}],
                "extra_body": null, "cache_ttl": "1h"}))
            .unwrap(),
            serde_json::from_value(json!({"type": "attempt", "attempt": 1, "http_status": 200,
                "error": null, "bytes": 10, "ms": 0, "retry_ms": null, "output_ms": null,
                "answer_ms": null, "timings": null,
                "usage": {"prompt_tokens": 41_000, "completion_tokens": 1_400, "cached_tokens": read},
                "cold_usd_estimate": 0.34, "ended_unix_ms": 10 * DAY_MS - 17 * 60_000}))
            .unwrap(),
        ];
        log
    };
    let from = |records: &[Record]| {
        let mut glance = Glance::of(records);
        glance.profile = "fake".into();
        glance.usage = UsageTotal {
            cost_usd: 1.5,
            reported: 1,
            ..UsageTotal::default()
        };

        glance
    };
    let mut app = app();
    let head = |glance: &Glance| {
        event(Event::Head {
            next: 0,
            glance: Box::new(glance.clone()),
            status: None,
            runtime: Default::default(),
            catchup: Vec::new(),
        })
    };
    let row = |app: &mut App, glance: &Glance| {
        app.handle(head(glance), 0);
        app.handle(
            Occurrence::Resize {
                width: 50,
                height: 6,
            },
            0,
        );
        app.screen(0).lines[4].text().trim_end().to_owned()
    };
    let spent = "─ $1.50 42k ";
    let rule = |columns: usize| "─".repeat(columns);

    app.open();

    // Read nothing, nothing measured before it: no cache of lh's went.
    let first = from(&log(0));
    assert_eq!(first.cache_outcome, Some(CacheOutcome::Unknown));
    assert_eq!(
        row(&mut app, &first),
        format!("{spent}{} fake gpt warm 43m root ─", rule(13))
    );
    assert_eq!(app.due(0), Some(60_000));

    // Read some of it: a hit, and warm, as any other.
    let found = from(&log(39_000));
    assert_eq!(found.cache_outcome, Some(CacheOutcome::Hit));
    assert_eq!(
        row(&mut app, &found),
        format!("{spent}{} fake gpt warm 43m root ─", rule(13))
    );
}

#[test]
fn the_bar_says_a_shells_variables_and_a_long_directory_by_its_end() {
    use lh_front::border::Variable;

    let variable = |shell: Option<&str>, name: &str| {
        Part::Variable(Variable {
            shell: shell.map(str::to_owned),
            name: name.into(),
        })
    };
    let bar = |cwd: &str| {
        let mut origin = origin();
        origin.status.left = vec![
            variable(None, "cwd"),
            variable(Some("db"), "PGDATABASE"),
            variable(Some("gone"), "cwd"),
            variable(None, "UNSET"),
        ];
        origin.status.right = Vec::new();

        let mut app = App::new("root".into(), ME.into(), origin, Env::default(), 90, 8).unwrap();
        let mut main = shell("shell", &["/bin/sh", "-c"]);
        main.cwd = Some(cwd.into());
        let mut db = shell("db", &["psql"]);
        db.env = [("PGDATABASE".to_owned(), "orders".to_owned())].into();
        let glance = Glance {
            home: Some("/home/user".into()),
            shells: vec![main, db],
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
        border(&mut app)
    };

    assert!(bar("/home/user/work").starts_with("─ ~/work orders ──"));

    let long = bar("/srv/one/two/three/four/five/six/seven/eight/nine/project");
    assert!(long.contains("…"), "{long}");
    assert!(long.contains("/nine/project orders"), "{long}");
}
