//! The border spends its cells on what it says, not on saying it.
//!
//! Where one piece ends and the next begins is a space and a change of
//! style; the rule that fills the row says the rest of it is a rule, so no
//! mark stands between parts. A rule and a space frame each side that says
//! something while the text fits beside them, and give way to the text when
//! they would cost a word of it. A side that says nothing has no rule, so
//! the fill runs to the row's end. What is left is a count of glyphs, which
//! a test holds without locking the words.
use super::sessions::{at, brief, known};
use super::*;
use lh_core::time::Wall;
use lh_core::usage::UsageTotal;
use lh_front::line::Style;
use lh_session::protocol::Runtime;
use lh_view::page::Zoom;
use serde_json::json;
use std::collections::BTreeSet;

/// The glyphs of `row` that no word or number carries: what a border spends
/// on saying where one thing ends and the next begins. A value names its own
/// notation in `$1.24` and `24%`, so that is no such glyph.
fn glyphs(row: &str) -> BTreeSet<char> {
    row.chars()
        .filter(|ch| !ch.is_alphanumeric() && !ch.is_whitespace() && !"$./".contains(*ch))
        .collect()
}

/// Whether `ch` is a word of the border: neither a space nor a rule.
fn is_word(ch: char) -> bool {
    !ch.is_whitespace() && ch != '─'
}

/// Whether `row` holds a frame of the animation the transcript spends.
fn animated(row: &str) -> bool {
    row.chars().any(|ch| "⠋⠙⠹⠸⠼⠴⠦⠧".contains(ch))
}

/// The border as it stands: the draft is empty, so it is the one row under
/// the border, and a row that fills its width exactly leaves no rule to find
/// it by.
fn edge(app: &mut App) -> String {
    let lines = app.screen(0).lines;
    let rows: Vec<String> = lines.iter().map(Line::text).collect();
    let at = rows.len() - 2;

    assert_eq!(rows.last().map(String::as_str), Some(""), "an empty draft");

    rows[at].trim_end().to_owned()
}

/// The level the border's right names, where it names one. Its word is the
/// last before the session's name, which closes the row ahead of its rule.
fn named(app: &mut App) -> Option<Zoom> {
    zoom_before_name(&border(app))
}

/// The level a row names just before the session's name, if it names one.
/// The name is the row's last word before its rule, the one the fixture's
/// session has, so the word before it is the zoom.
fn zoom_before_name(row: &str) -> Option<Zoom> {
    let row = row.trim_end_matches(['─', ' ']);
    let row = row.rsplit_once(' ').map_or(row, |(before, _)| before);

    [Zoom::Story, Zoom::Steps, Zoom::All]
        .into_iter()
        .find(|level| row.ends_with(level.name()))
}

/// The level the border's right names at `now_ms`. The key that moves it
/// says so in the status slot for its three seconds, which takes that side
/// of the border while it is live: what the border itself says is read
/// once the notice has gone.
fn named_at(app: &mut App, now_ms: u64) -> Option<Zoom> {
    let rows: Vec<String> = app.screen(now_ms).lines.iter().map(Line::text).collect();

    zoom_before_name(&rows[rows.len() - 2])
}

/// A brief that spent `usd` on responses the provider priced.
fn paid(id: &str, usd: f64) -> Brief {
    Brief {
        usage: UsageTotal {
            cost_usd: usd,
            reported: 1,
            ..UsageTotal::default()
        },
        ..brief(id, 1)
    }
}

/// A session with every piece the left can say: what its tree spent, how full
/// its context is, an agent of its own at work, another session waiting on
/// the person and a third one running.
fn spent() -> App {
    let mut app = app();
    let glance = Glance {
        profile: "fake".into(),
        effort: Some(Effort::Max),
        ..Glance::default()
    };

    app.open();
    app.handle(
        event(Event::Head {
            next: 0,
            glance: Box::new(glance),
            status: None,
            runtime: Runtime {
                context_used: Some(48_000),
                context_tokens: Some(200_000),
                ..Runtime::default()
            },
            catchup: Vec::new(),
        }),
        0,
    );
    known(
        &mut app,
        vec![
            paid("root", 1.24),
            at(brief("root/dev", 1), Phase::Thinking),
            at(brief("asks", 2), Phase::Approval),
            at(brief("works", 9), Phase::Tool),
        ],
        0,
    );

    app
}

#[test]
fn the_border_names_no_separator_and_spends_two_glyphs_at_most() {
    // Narrow to wide, at the three states a session is in: idle, at work, and
    // asking the person something.
    for width in [12, 24, 40, 60, 80, 120] {
        let mut app = spent();

        for phase in [None, Some(Phase::Tool), Some(Phase::Approval)] {
            match phase {
                None => {}
                Some(Phase::Approval) => ask_to_run(&mut app, "ls"),
                Some(phase) => status(&mut app, phase, None),
            }

            app.handle(Occurrence::Resize { width, height: 18 }, 0);
            let row = edge(&mut app);

            // No mark stands between two parts, and none closes the row.
            assert!(!row.contains('·'), "{width} {phase:?}: {row}");

            // Nor is a cell spent on an animation: the phase is its word.
            assert!(!animated(&row), "{width} {phase:?}: {row}");

            // The rule that fills the row never touches a word of the
            // right: a space stands between them.
            let touching = row
                .chars()
                .zip(row.chars().skip(1))
                .any(|(fill, word)| fill == '─' && word.is_alphanumeric());

            assert!(!touching, "{width} {phase:?}: {row}");

            // Each end is judged on its own. Where the head opens on a rule and
            // its space, a word stands after that space: a frame around nothing
            // is no frame. The tail is the same at the other end. A rule never
            // sits across a space from another rule.
            let raw = app.screen(0).lines[16].text();
            if let Some(after) = raw.strip_prefix("─ ") {
                assert!(after.starts_with(is_word), "{width} {phase:?}: {raw:?}");
            }
            if let Some(before) = raw.strip_suffix(" ─") {
                assert!(before.ends_with(is_word), "{width} {phase:?}: {raw:?}");
            }
            assert!(!raw.contains("─ ─"), "{width} {phase:?}: {raw:?}");

            // The fill is the frame, and the whole of what a row with
            // nothing cut and nothing hidden needs.
            let spent = glyphs(&row);
            assert!(spent.len() <= 2, "{width} {phase:?}: {spent:?} in {row}");
        }
    }
}

#[test]
fn the_frame_is_a_rule_and_a_space_at_each_end_and_gives_way_to_the_text() {
    let mut app = spent();

    // Wide enough, the frame stands at both ends beside the text it holds.
    app.handle(
        Occurrence::Resize {
            width: 80,
            height: 18,
        },
        0,
    );
    let row = app.screen(0).lines[16].text();
    assert!(row.starts_with("─ $1.24 "), "{row:?}");
    assert!(row.ends_with(" fake max root ─"), "{row:?}");

    // Where the frame would cost a word, the words take its columns: the
    // whole text stands at the edges and the rule fills what is left.
    app.handle(
        Occurrence::Resize {
            width: 24,
            height: 18,
        },
        0,
    );
    let row = app.screen(0).lines[16].text();
    assert_eq!(row, "$1.24 ──── fake max root");
}

/// A side that says nothing has no rule beside it, so the fill runs to the
/// row's end and no gap of a space stands between two rules. The identity
/// stands at the right end, so the left is the side that is empty here: the
/// row is the fill, then the name and its frame.
#[test]
fn an_empty_side_has_no_edge_and_no_gap() {
    for width in [12u16, 24, 40, 80] {
        let mut origin = origin();
        origin.status.left = Vec::new();
        let mut app =
            App::new("root".into(), ME.into(), origin, Env::default(), width, 18).unwrap();

        app.open();
        let raw = app.screen(0).lines[16].text();

        // The frame stands at the tail, beside the identity, and it fills the
        // row exactly.
        assert_eq!(raw.chars().count(), usize::from(width), "{width}: {raw:?}");
        assert!(raw.ends_with(" root ─"), "{width}: {raw:?}");

        // The head is the fill itself: a rule with no space after the row's
        // start, and no gap anywhere.
        assert!(raw.starts_with('─'), "{width}: {raw:?}");
        assert!(!raw.starts_with("─ "), "{width}: {raw:?}");
        assert!(!raw.contains("─ ─"), "{width}: {raw:?}");
    }
}

/// A notice speaks over the right of the border for its three seconds, and
/// the left keeps every piece it said, in the columns it said it in.
#[test]
fn a_notice_takes_the_right_of_the_border_and_no_piece_of_the_left() {
    let mut app = spent();
    app.handle(
        Occurrence::Resize {
            width: 80,
            height: 18,
        },
        0,
    );
    let at_rest = edge(&mut app);
    let piece = "24%";
    let at = at_rest.find(piece).expect(&at_rest);

    assert!(at_rest.starts_with("─ $1.24 "), "{at_rest:?}");
    assert!(at_rest.ends_with(" fake max root ─"), "{at_rest:?}");

    app.handle(
        Occurrence::Down(Down::Failed {
            tag: 99,
            error: lh_session::protocol::WireError {
                code: "Error".into(),
                summary: "cannot do that".into(),
                detail: None,
            },
        }),
        0,
    );
    let notice = edge(&mut app);

    // The right says the notice where it said what the session runs on, and
    // replaces every other part of the right with it.
    assert!(notice.contains("cannot do that"), "{notice:?}");
    assert!(!notice.ends_with(" fake max root ─"), "{notice:?}");

    // The left says what it said, where it said it; the name and the right's
    // parts are gone.
    assert!(notice.ends_with(" cannot do that ─"), "{notice:?}");
    assert!(!notice.contains("fake"), "{notice:?}");
    assert!(!notice.contains("root"), "{notice:?}");
    assert!(notice.starts_with("─ $1.24 "), "{notice:?}");
    assert!(notice[at..].starts_with(piece), "{notice:?}");
}

/// The zoom a client was opened at by its own file is the level the border
/// keeps silent about: it says a level only once the person has moved off it,
/// and falls silent again when they come back around.
#[test]
fn a_zoom_says_itself_only_off_the_level_the_client_opened_at() {
    let mut app = following();
    app.set_zoom(Zoom::Steps);

    // Here is where this client opened: nothing to say.
    assert_eq!(named(&mut app), None);

    press(&mut app, control('t'));
    assert_eq!(named_at(&mut app, 3_000), Some(Zoom::All));

    press_at(&mut app, control('t'), 4_000);
    assert_eq!(named_at(&mut app, 7_000), Some(Zoom::Story));

    // One more goes around back to the level the file chose.
    press_at(&mut app, control('t'), 8_000);
    assert_eq!(named_at(&mut app, 11_000), None);
}

/// A file that says no `zoom` opens at the story, which is therefore the
/// level its border never names.
#[test]
fn a_zoom_says_nothing_at_the_level_a_file_with_no_zoom_opens_at() {
    let mut app = following();

    assert_eq!(named(&mut app), None);

    press(&mut app, control('t'));
    assert_eq!(named_at(&mut app, 3_000), Some(Zoom::Steps));

    press_at(&mut app, control('t'), 4_000);
    assert_eq!(named_at(&mut app, 7_000), Some(Zoom::All));

    press_at(&mut app, control('t'), 8_000);
    assert_eq!(named_at(&mut app, 11_000), None);
}

/// A miss says what the last request found until the lifetime lh counted for
/// it is out, and gives up the minute tick only: a plan's window still wakes
/// the border when it resets, sooner or later.
#[test]
fn a_miss_gives_up_the_minute_tick_and_not_the_plans() {
    use lh_core::model::CacheTtl;
    use lh_session::protocol::CacheOutcome;

    let mut app = app();
    let counted = json!({"prompt_tokens": 41_000, "completion_tokens": 1_400});
    let glance = |outcome| Glance {
        profile: "fake".into(),
        model: "m".into(),
        measured: Some(serde_json::from_value(counted.clone()).unwrap()),
        // Counted 17 minutes before this client began, of an hour.
        measured_ms: Wall::from_millis(10 * DAY_MS - 17 * 60_000),
        cold_usd: Some(0.34),
        cache_ttl: Some(CacheTtl::OneHour),
        cache_outcome: Some(outcome),
        usage: UsageTotal {
            cost_usd: 1.5,
            reported: 1,
            ..UsageTotal::default()
        },
        ..Glance::default()
    };
    let head = |glance: &Glance| {
        event(Event::Head {
            next: 0,
            glance: Box::new(glance.clone()),
            status: None,
            runtime: Runtime {
                context_used: Some(48_000),
                context_tokens: Some(200_000),
                ..Runtime::default()
            },
            catchup: Vec::new(),
        })
    };
    let wall = |ms: u64| 10 * DAY_MS + ms;

    app.open();
    app.handle(head(&glance(CacheOutcome::Unexplained)), 0);

    // The miss stands, and nothing on the clock changes it but the end of the
    // countdown lh counted for it.
    assert_eq!(app.due(0), Some(43 * 60_000));

    // A window resetting in half a minute still wakes it: what a miss gives up
    // is the minute tick, not the plan's.
    planned(&mut app, vec![window(0.37, Some(wall(30_000)))]);
    assert_eq!(app.due(0), Some(30_000));

    // A window resetting past the countdown is the later of the two: the miss
    // is the one that turns first.
    planned(&mut app, vec![window(0.37, Some(wall(60 * 60_000)))]);
    assert_eq!(app.due(0), Some(43 * 60_000));

    // A hit keeps the minute tick, and the sooner of the two still wins.
    app.handle(head(&glance(CacheOutcome::Hit)), 0);
    assert_eq!(app.due(0), Some(60_000));

    planned(&mut app, vec![window(0.37, Some(wall(30_000)))]);
    assert_eq!(app.due(0), Some(30_000));
}

/// What the daemon says of a plan at this moment: `windows` as the provider
/// last put them, and when.
fn planned(app: &mut App, windows: Vec<lh_core::limits::Window>) {
    app.handle(
        event(Event::Status {
            status: None,
            runtime: Runtime {
                context_used: Some(48_000),
                context_tokens: Some(200_000),
                limits: Some(lh_core::limits::Limits { windows }),
                ..Runtime::default()
            },
        }),
        0,
    );
}

/// One window of a plan, `used` of it spent.
fn window(used: f64, reset_ms: Option<u64>) -> lh_core::limits::Window {
    lh_core::limits::Window {
        label: "5h".into(),
        used,
        reset_ms: reset_ms.map(Wall::from_millis),
    }
}

#[test]
fn a_border_with_no_reading_is_the_border_it_was() {
    for (width, row) in [
        (24, "$1.24 ──── fake max root"),
        (40, "─ $1.24 24% ──────────── fake max root ─"),
        (
            60,
            "$1.24 24% 1 agent at work 1 asks 1 running ─── fake max root",
        ),
        (
            80,
            "─ $1.24 24% 1 agent at work 1 asks 1 running ─────────────────── fake max root ─",
        ),
        (
            120,
            "─ $1.24 24% 1 agent at work 1 asks 1 running ─────────────────────────────────────────────────────────── fake max root ─",
        ),
    ] {
        let mut app = spent();
        app.handle(Occurrence::Resize { width, height: 18 }, 0);
        assert_eq!(edge(&mut app), row, "at {width}");

        // A reading with no window in it, and one whose only window reset
        // before the wall this session began on, spend no cell either.
        for windows in [Vec::new(), vec![window(0.37, Some(2))]] {
            let mut app = spent();
            planned(&mut app, windows);
            app.handle(Occurrence::Resize { width, height: 18 }, 0);

            assert_eq!(edge(&mut app), row, "said nothing at {width}");
        }
    }
}

/// The border at `width`, with a plan reading `used` of one window where one
/// is given.
fn row_at(width: usize, used: Option<f64>) -> String {
    let mut app = spent();
    if let Some(used) = used {
        planned(&mut app, vec![window(used, None)]);
    }
    app.handle(
        Occurrence::Resize {
            width: width.try_into().expect("a width"),
            height: 18,
        },
        0,
    );
    edge(&mut app)
}

/// A reading is the last thing on the left and the first given up: what
/// stands without one stands with one, at every width, and the frame is the
/// frame either way.
#[test]
fn a_reading_costs_no_count_and_flips_no_frame() {
    for (width, without, with) in [
        (
            40,
            "─ $1.24 24% ──────────── fake max root ─",
            "─ $1.24 24% ──────────── fake max root ─",
        ),
        (
            48,
            "$1.24 24% 1 agent at work 1 asks ─ fake max root",
            "$1.24 24% 1 agent at work 1 asks ─ fake max root",
        ),
        (
            52,
            "─ $1.24 24% 1 agent at work 1 asks ─ fake max root ─",
            "─ $1.24 24% 1 agent at work 1 asks ─ fake max root ─",
        ),
        (
            60,
            "$1.24 24% 1 agent at work 1 asks 1 running ─── fake max root",
            "$1.24 24% 1 agent at work 1 asks 1 running ─── fake max root",
        ),
        (
            80,
            "─ $1.24 24% 1 agent at work 1 asks 1 running ─────────────────── fake max root ─",
            "─ $1.24 24% 1 agent at work 1 asks 1 running 5h 37% ──────────── fake max root ─",
        ),
    ] {
        assert_eq!(row_at(width, None), without, "at {width}");
        assert_eq!(row_at(width, Some(0.37)), with, "at {width}");

        // At every width, a reading costs no piece and no frame: where it
        // does not fit, the row is the one it was.
        let bare = row_at(width, None);
        let read = row_at(width, Some(0.37));
        for piece in ["root", "$1.24", "24%", "fake max"] {
            assert_eq!(
                read.contains(piece),
                bare.contains(piece),
                "{piece} at {width}: {read:?}"
            );
        }
        assert_eq!(
            read.starts_with("─ "),
            bare.starts_with("─ "),
            "the frame at {width}: {read:?}"
        );
    }
}

#[test]
fn a_plan_reading_stands_after_the_counts_and_never_stale() {
    // Room for everything, so the reading stands after the counts.
    assert_eq!(
        row_at(80, Some(0.37)),
        "─ $1.24 24% 1 agent at work 1 asks 1 running 5h 37% ──────────── fake max root ─"
    );
    // A window that reset is gone, and what is left of a reading still
    // stands: the second window has no reset to pass.
    let mut app = spent();
    planned(
        &mut app,
        vec![
            window(0.37, Some(2)),
            lh_core::limits::Window {
                label: "7d".into(),
                used: 0.12,
                reset_ms: None,
            },
        ],
    );
    app.handle(
        Occurrence::Resize {
            width: 80,
            height: 18,
        },
        0,
    );

    assert_eq!(
        edge(&mut app),
        "─ $1.24 24% 1 agent at work 1 asks 1 running 7d 12% ──────────── fake max root ─"
    );

    // Four fifths used is said in the voice of a question, and nineteen
    // twentieths in the voice of a fault: the palette's own words.
    for (used, style) in [
        (0.37, Style::Muted),
        (0.80, Style::Ask),
        (0.95, Style::Fault),
    ] {
        let mut app = spent();
        planned(&mut app, vec![window(used, None)]);
        app.handle(
            Occurrence::Resize {
                width: 80,
                height: 18,
            },
            0,
        );
        let mut screen = app.screen(0);
        let border = screen.lines.swap_remove(screen.lines.len() - 2);
        let said = border
            .spans
            .iter()
            .find(|span| span.text.contains("5h "))
            .expect("the window's words");

        assert_eq!(said.style, style, "{used}: {:?}", border.text());
    }
}

/// A reading that names a reset is a reason for a frame at the instant the
/// window closes, and at no other: the border asks for the one frame that
/// takes the spent window off it, and for none after that.
#[test]
fn the_border_is_due_when_its_window_has_reset() {
    let mut app = spent();

    assert_eq!(
        app.due(0),
        None,
        "a session with nothing to pass asks for none"
    );

    // Thirty seconds after the wall this client began on, the window closes.
    planned(&mut app, vec![window(0.37, Some(10 * DAY_MS + 30_000))]);
    assert_eq!(app.due(0), Some(30_000));

    // The frame it asked for is the one it stands at: the window is spent,
    // and the border asks for nothing more.
    app.screen(30_000);
    assert_eq!(app.due(30_000), None);

    // A window that names no reset names no instant either: nothing on the
    // wall makes it due.
    let mut app = spent();
    planned(&mut app, vec![window(0.37, None)]);
    assert_eq!(app.due(0), None);

    // Two windows due at different instants: the first it is due is the
    // first of them.
    let mut app = spent();
    planned(
        &mut app,
        vec![
            window(0.37, Some(10 * DAY_MS + 90_000)),
            lh_core::limits::Window {
                label: "7d".into(),
                used: 0.12,
                reset_ms: Some(Wall::from_millis(10 * DAY_MS + 30_000)),
            },
        ],
    );
    assert_eq!(app.due(0), Some(30_000));
}
