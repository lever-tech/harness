//! What stands where: the history's rows are its own, and what waits on the
//! person stands over the draft rather than above the transcript.
use super::reviewing::{reading, wide};
use super::*;
use lh_client::protocol::WireError;
use lh_core::value::{Id, Kind as ValueKind, Load, Ref};

/// The screen at `now_ms`, a row an entry.
fn rows_of(app: &mut App, now_ms: u64) -> Vec<String> {
    let lines = app.screen(now_ms).lines;

    (lines.iter()).map(Line::text).collect()
}

/// An app whose history is longer than its pane, read from its first row:
/// the prompt, and a reply of thirty rows under it.
fn reading_from_the_top() -> App {
    let mut app = wide();
    let reply: Vec<String> = (1..=30).map(|n| format!("reply row {n}")).collect();
    for (seq, record) in [
        started(1),
        user("the prompt"),
        answer(&reply.join("\n")),
        done(1),
    ]
    .into_iter()
    .enumerate()
    {
        app.handle(recorded(seq as u64, record), 0);
    }

    let _ = app.screen(0);
    press(&mut app, key("ctrl+home"));
    app
}

/// The session is asked about the call `c1`, which the log holds from `from`
/// on as the model wrote it, and which would be given `loads`.
fn ask_with(app: &mut App, from: u64, arguments: &str, why: &str, loads: Vec<Load>) {
    let call = serde_json::json!({
        "role": "assistant",
        "tool_calls": [{
            "id": "c1",
            "type": "function",
            "function": {"name": "shell", "arguments": arguments},
        }],
    });

    app.handle(recorded(from, started(2)), 0);
    app.handle(recorded(from + 1, message(call)), 0);
    app.handle(
        event(Event::Live(Live::Asked {
            call: "c1".into(),
            why: why.into(),
            loads,
        })),
        0,
    );
}

/// One input a call would be given, frozen as a question holds it.
fn given(slot: &str) -> Load {
    Load {
        slot: slot.into(),
        name: format!("{slot}.md"),
        value: Ref {
            id: Id::of(&[7; 32]),
            kind: ValueKind::Bytes,
            bytes: 4096,
            media: Some("text/markdown".into()),
            partial: false,
            lines: Some(120),
        },
    }
}

/// What waits on the person is two rows over the draft's border — what is
/// asked, and why — and the history gives them away from its bottom.
#[test]
fn a_question_stands_over_the_draft_and_the_history_keeps_its_rows() {
    let mut app = reading_from_the_top();
    let quiet = rows_of(&mut app, 0);
    assert_eq!(quiet[0], "the prompt", "{quiet:?}");

    ask_with(&mut app, 4, r#"{"command":"ls"}"#, "it lists", Vec::new());
    let asked = rows_of(&mut app, 0);

    // The last two rows over the border say what is asked and why.
    assert_eq!(&asked[14..16], ["allow? ls", "it lists"], "{asked:?}");

    // And every row above them is the history's own, in its own place: the
    // pane took the rows the history showed at its bottom. The last of them
    // stands under the way back to the end.
    assert_eq!(&asked[..13], &quiet[..13], "no row of the history moved");
    assert!(asked[13].starts_with(&quiet[13]), "{asked:?}");
}

/// Read whole, the request grows that pane up to the bound a header had, and
/// the history above it keeps its first row where it was.
#[test]
fn reading_the_whole_request_grows_the_pane_to_its_bound() {
    let mut app = reading_from_the_top();
    let loads: Vec<Load> = (1..=30).map(|n| given(&format!("slot{n}"))).collect();
    let quiet = rows_of(&mut app, 0);

    ask_with(
        &mut app,
        4,
        r#"{"command":"ls"}"#,
        "it runs a long one",
        loads,
    );
    let asked = rows_of(&mut app, 0);
    assert_eq!(asked[15], "it runs a long one", "{asked:?}");

    press(&mut app, reading());
    let read = rows_of(&mut app, 0);

    // Nine rows is the bound here: half a screen of eighteen, less than the
    // sixteen over the draft.
    assert_eq!(read[7], "tool · shell", "{read:?}");
    assert!(
        read[15].starts_with("… +"),
        "the pane ends in the mark of what stands beyond it: {read:?}"
    );
    assert_eq!(&read[..6], &quiet[..6], "the history keeps its first rows");
    assert!(read[6].starts_with(&quiet[6]), "{read:?}");

    // Closed, the pane is what it was and the history has its rows again.
    press(&mut app, reading());
    assert_eq!(rows_of(&mut app, 0), asked);
}

/// Nothing under the history moves it: a fault arriving, a question arriving
/// or leaving, and a request read whole all leave the history's first row on
/// the row it was on, saying what it said.
/// A history read at its bottom follows the newest row when a question takes
/// two rows over the draft: the window moves up by what the pane needs and
/// the last row it showed is still over it, and the row that comes after it
/// takes that same place, which a pinned history does not give up.
#[test]
fn a_question_over_a_followed_history_keeps_the_newest_row_above_it() {
    let mut app = reading_from_the_top();
    press(&mut app, key("ctrl+end"));
    let bottom = rows_of(&mut app, 0);
    assert_eq!(bottom[12], "reply row 30", "{bottom:?}");

    ask_with(&mut app, 4, r#"{"command":"ls"}"#, "it lists", Vec::new());
    let asked = rows_of(&mut app, 0);

    // The newest row the block wrote is still read over the pane, which
    // stands on the two rows over the border.
    let newest =
        |rows: &[String]| (rows.iter().rev().find(|row| row.starts_with("reply row"))).cloned();

    assert_eq!(&asked[14..16], ["allow? ls", "it lists"], "{asked:?}");
    assert_eq!(newest(&asked).as_deref(), Some("reply row 30"), "{asked:?}");
    assert_ne!(asked[0], bottom[0], "the window moved up, not on");

    // Still following: the row that comes next is the one over the pane.
    app.handle(recorded(6, user("one more")), 1);
    let more = rows_of(&mut app, 1);
    assert_eq!(&more[14..16], ["allow? ls", "it lists"], "{more:?}");
    assert_eq!(more[12], "one more", "{more:?}");
    assert_eq!(newest(&more).as_deref(), Some("reply row 30"), "{more:?}");
}

/// Nothing under the history moves it: a fault arriving, a question arriving
/// or leaving, and a request read whole all leave the history's first row on
/// the row it was on, saying what it said.
#[test]
fn nothing_under_the_history_moves_its_first_row() {
    let mut app = reading_from_the_top();
    let first = |app: &mut App| app.screen(0).lines[0].text();
    assert_eq!(first(&mut app), "the prompt");

    // Scrolled away from its first row, the history holds the row it was
    // scrolled to in place, through the same three.
    press(&mut app, key("ctrl+down"));
    press(&mut app, key("ctrl+down"));
    assert_eq!(first(&mut app), "reply row 1");

    // A fault, and the session running again after it.
    app.handle(
        event(Event::Fault(WireError {
            code: "IoError".into(),
            summary: "DiskFull: cannot write".into(),
            detail: None,
        })),
        1,
    );
    assert_eq!(first(&mut app), "reply row 1");

    app.handle(recorded(4, started(2)), 2);
    assert_eq!(first(&mut app), "reply row 1");

    // A question arriving, read whole, closed, and answered.
    ask_with(&mut app, 5, r#"{"command":"ls"}"#, "it lists", Vec::new());
    assert_eq!(first(&mut app), "reply row 1");

    press(&mut app, reading());
    assert_eq!(first(&mut app), "reply row 1");

    press(&mut app, reading());
    assert_eq!(first(&mut app), "reply row 1");

    press(&mut app, char('n'));
    assert_eq!(first(&mut app), "reply row 1");
    assert!(!text(&mut app).contains("allow?"), "the question went");
}
