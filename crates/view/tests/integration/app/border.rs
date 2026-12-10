//! The border spends its cells on what it says, not on saying it.
//!
//! Where one piece ends and the next begins is a space and a change of
//! style; the rule that fills the row says the rest of it is a rule, so no
//! mark stands between parts. At either end a rule and a space frame the row
//! while the text fits beside them, and give way to the text when they would
//! cost a word of it. What is left is a count of glyphs, which a test holds
//! without locking the words.
use super::sessions::{at, brief, known};
use super::*;
use lh_core::usage::UsageTotal;
use lh_session::protocol::Runtime;
use lh_view::page::Zoom;
use std::collections::BTreeSet;

/// The glyphs of `row` that no word or number carries: what a border spends
/// on saying where one thing ends and the next begins. A value names its own
/// notation in `$1.24` and `48k/200k`, so that is no such glyph.
fn glyphs(row: &str) -> BTreeSet<char> {
    row.chars()
        .filter(|ch| !ch.is_alphanumeric() && !ch.is_whitespace() && !"$./".contains(*ch))
        .collect()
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
/// last on the row, ahead of the rule that closes it.
fn named(app: &mut App) -> Option<Zoom> {
    let row = border(app);
    let row = row.trim_end_matches(['─', ' ']);

    [Zoom::Story, Zoom::Steps, Zoom::All]
        .into_iter()
        .find(|level| row.ends_with(level.name()))
}

/// A brief that spent `usd` on priced responses.
fn paid(id: &str, usd: f64) -> Brief {
    Brief {
        usage: UsageTotal {
            cost_usd: usd,
            priced: true,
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

            // The frame is a rule and a space at each end, or neither end.
            let raw = app.screen(0).lines[16].text();
            assert_eq!(
                raw.starts_with("─ "),
                raw.ends_with(" ─"),
                "{width} {phase:?}: {raw:?}"
            );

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
    assert!(row.starts_with("─ root $1.24 "), "{row:?}");
    assert!(row.ends_with(" fake max ─"), "{row:?}");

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
    assert_eq!(row, "root $1.24 ──── fake max");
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
    assert_eq!(named(&mut app), Some(Zoom::All));

    press(&mut app, control('t'));
    assert_eq!(named(&mut app), Some(Zoom::Story));

    // One more goes around back to the level the file chose.
    press(&mut app, control('t'));
    assert_eq!(named(&mut app), None);
}

/// A file that says no `zoom` opens at the story, which is therefore the
/// level its border never names.
#[test]
fn a_zoom_says_nothing_at_the_level_a_file_with_no_zoom_opens_at() {
    let mut app = following();

    assert_eq!(named(&mut app), None);

    press(&mut app, control('t'));
    assert_eq!(named(&mut app), Some(Zoom::Steps));

    press(&mut app, control('t'));
    assert_eq!(named(&mut app), Some(Zoom::All));

    press(&mut app, control('t'));
    assert_eq!(named(&mut app), None);
}
