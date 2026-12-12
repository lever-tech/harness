//! What the person is told in passing: it stands on the border of the draft
//! for a moment, takes no row of the history, and is kept to be read again.
use super::*;
use lh_front::width::columns;

/// Every row of the screen at `now_ms`, without what trails them.
fn screen(app: &mut App, now_ms: u64) -> Vec<String> {
    let lines = app.screen(now_ms).lines;

    lines
        .iter()
        .map(|line| line.text().trim_end().to_owned())
        .collect()
}

/// The whole screen at `now_ms`.
fn shown(app: &mut App, now_ms: u64) -> String {
    screen(app, now_ms).join("\n")
}

/// The draft's border at `now_ms`: the row over the draft's one empty row.
fn said(app: &mut App, now_ms: u64) -> String {
    let rows = screen(app, now_ms);

    assert_eq!(rows.last().map(String::as_str), Some(""), "an empty draft");

    rows[rows.len() - 2].clone()
}

/// A refusal not associated with anything this client asked: the person is
/// told `summary`.
fn refused(app: &mut App, summary: &str, now_ms: u64) {
    app.handle(
        Occurrence::Down(Down::Failed {
            tag: 99,
            error: lh_session::protocol::WireError {
                code: "Error".into(),
                summary: summary.into(),
                detail: None,
            },
        }),
        now_ms,
    );
}

/// A session whose history fills more than a row.
fn worked() -> App {
    let mut app = following();
    let records = [
        started(1),
        user("what the border says"),
        answer(
            "a notice stands on the border of the draft, and no row of\nthe history is spent on it",
        ),
        done(1),
    ];

    for (seq, record) in records.into_iter().enumerate() {
        app.handle(recorded(seq as u64, record), 0);
    }

    app
}

/// The border is one row, and the history keeps every row it had: what is
/// said in passing costs no line of what was said and done.
#[test]
fn a_notice_takes_no_row_of_the_history() {
    let mut app = worked();
    let before = screen(&mut app, 0);
    let border_at = before.len() - 2;

    refused(&mut app, "cannot do that", 1_000);
    let after = screen(&mut app, 1_000);

    assert_eq!(before.len(), after.len(), "{after:?}");
    assert_eq!(before[..border_at], after[..border_at], "{after:?}");
    assert!(
        after[border_at].contains("cannot do that"),
        "the notice stands on the border: {:?}",
        after[border_at]
    );
    assert!(!before[border_at].contains("cannot do that"));
}

/// The border says the notice where it said what the session runs on, and
/// says that again once the notice's three seconds are over.
#[test]
fn the_border_says_a_notice_for_three_seconds_and_then_the_session_again() {
    let mut app = following();
    let calm = said(&mut app, 0);

    refused(&mut app, "cannot do that", 1_000);

    assert!(said(&mut app, 1_000).contains("cannot do that"));
    assert!(said(&mut app, 3_999).contains("cannot do that"));
    assert_eq!(said(&mut app, 4_000), calm);
    assert_eq!(app.due(4_000), None);
}

/// An occurrence that comes at the deadline retires the notice before the
/// next screen is asked for.
#[test]
fn a_notice_is_retired_by_an_occurrence_at_its_deadline() {
    let mut app = following();
    refused(&mut app, "cannot do that", 1_000);
    app.handle(
        event(Event::Status {
            status: None,
            runtime: Default::default(),
        }),
        4_000,
    );

    assert_eq!(app.due(4_000), None);
    assert!(!shown(&mut app, 4_000).contains("cannot do that"));
}

/// Repeating the same refusal is a new notice, with its own three seconds.
#[test]
fn identical_notices_restart_their_deadline() {
    let mut app = following();
    refused(&mut app, "cannot do that", 1_000);
    refused(&mut app, "cannot do that", 3_000);

    assert_eq!(app.due(3_000), Some(6_000));
    assert!(shown(&mut app, 5_000).contains("cannot do that"));
    assert!(!shown(&mut app, 6_000).contains("cannot do that"));
}

/// Input takes the notice away before its time, and its deadline with it.
#[test]
fn a_key_or_a_paste_retires_a_notice_before_its_deadline() {
    for occurrence in [Occurrence::Key(char('x')), Occurrence::Paste("x".into())] {
        let mut app = following();
        refused(&mut app, "cannot do that", 1_000);

        assert!(app.handle(occurrence, 1_001).is_empty());
        assert!(!shown(&mut app, 1_001).contains("cannot do that"));
        // What is left due is the save of what was just typed, and not a
        // repaint of the notice.
        assert_eq!(app.due(1_001), Some(1_001 + lh_view::app::SAVE_MS));
    }
}

/// A connection that went says so on the border, and goes on saying it:
/// it is not a notice with a deadline. A notice that comes stands over it
/// for its three seconds, and then it is said again.
#[test]
fn a_lost_connection_stays_on_the_border_under_a_notice() {
    let mut app = following();
    app.handle(Occurrence::Lost(None), 200);
    assert!(
        said(&mut app, 1_000_000).contains("the connection to lh is gone"),
        "a problem that is not resolved does not expire"
    );

    refused(&mut app, "cannot do that", 300);
    let overridden = said(&mut app, 300);
    assert!(overridden.contains("cannot do that"), "{overridden}");
    assert!(!overridden.contains("connection"), "{overridden}");

    assert!(said(&mut app, 3_300).contains("the connection to lh is gone"));

    app.handle(Occurrence::Found, 7_000);
    assert!(!shown(&mut app, 7_000).contains("connection"));
}

/// The log keeps the twenty last said, and no more: what was said before
/// them is gone, and the newest is among what is read.
#[test]
fn the_log_keeps_the_last_twenty_notices() {
    let mut app = App::new("root".into(), ME.into(), origin(), Env::default(), 60, 40).unwrap();
    app.open();
    app.handle(head(0), 0);

    for n in 1_u64..=25 {
        refused(&mut app, &format!("refused {n:02}"), n * 10);
    }

    press(&mut app, control('p'));
    kind(&mut app, "help");
    enter(&mut app);
    kind(&mut app, "refused");

    let rows = listed(&mut app);
    assert_eq!(rows.len(), 20, "{rows:?}");
    for gone in 1..=5 {
        let gone = format!("refused {gone:02}");
        assert!(
            !rows.iter().any(|row| row.contains(&gone)),
            "{gone} is not kept: {rows:?}"
        );
    }
    assert!(
        rows.iter().any(|row| row.contains("refused 25")),
        "{rows:?}"
    );
}

/// Every word on the border stands one space off the rule that fills the
/// row, notices and the problem that does not expire and the keys that wait
/// for their next one alike: a rule that touches a word reads as part of it.
#[test]
fn what_the_border_says_keeps_a_space_from_the_rule() {
    /// The space between the rule and `text`, on the row it stands on.
    fn gap(app: &mut App, at: u64, text: &str) -> String {
        let row = said(app, at);
        let start = row
            .find(text)
            .unwrap_or_else(|| panic!("{text} is on the border: {row:?}"));
        let before = &row[..start];

        assert_eq!(
            before.chars().next_back(),
            Some(' '),
            "a space stands between the rule and {text}: {row:?}"
        );
        assert!(
            before.trim_end_matches(' ').ends_with('─'),
            "and the rule stands before that space: {row:?}"
        );
        before.to_owned()
    }

    let mut app = following();
    refused(&mut app, "cannot do that", 1_000);
    assert!(gap(&mut app, 1_000, "cannot do that").ends_with("─ "));

    app.handle(Occurrence::Lost(None), 1_100);
    assert!(
        gap(&mut app, 5_000, "the connection to lh is gone").ends_with("─ "),
        "a problem that is not resolved keeps the space too"
    );

    let mut app = following();
    press_at(&mut app, key("alt+g"), 1_000);
    assert!(gap(&mut app, 1_100, "alt+g …").ends_with("─ "));
}

/// A notice too long for its room ends in a mark, and the log holds the
/// whole of it for a screen wide enough to say it.
#[test]
fn a_narrow_border_cuts_a_long_notice_and_the_log_keeps_it_whole() {
    let mut app = App::new("root".into(), ME.into(), origin(), Env::default(), 30, 18).unwrap();
    app.open();
    app.handle(head(0), 0);
    let long = "not sent: the answer is longer than the border of the draft";

    refused(&mut app, long, 1_000);
    let cut = said(&mut app, 1_000);

    assert!(columns(&cut) <= 30, "{cut:?}");
    assert!(cut.contains('…'), "a cut notice ends in a mark: {cut:?}");
    assert!(!cut.contains(long), "{cut:?}");

    app.handle(
        Occurrence::Resize {
            width: 120,
            height: 20,
        },
        1_100,
    );
    press(&mut app, control('p'));
    kind(&mut app, "help");
    enter(&mut app);
    kind(&mut app, "not sent");

    let rows = listed(&mut app);
    assert!(
        rows.iter().any(|row| row.contains(long)),
        "the whole notice is in the log: {rows:?}"
    );
}
