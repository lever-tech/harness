//! A reply arrives in the lumps the transport sends it in and is shown a
//! little more of itself as the stream takes its time, at the speed the
//! session is writing at rather than the speed of the client's own invention.
use super::*;
use lh_session::machine::{Delta, Live};

/// The rows on the screen at `at`, as the person reads them.
fn rows(app: &mut App, at: u64) -> String {
    let lines: Vec<String> = app.screen(at).lines.iter().map(Line::text).collect();

    lines.join("\n")
}

/// A turn begun, waiting on its answer.
fn asked() -> App {
    let mut app = following();

    app.handle(recorded(0, started(1)), 0);
    app.handle(recorded(1, user("begin")), 0);
    app
}

/// One lump of the answer, arriving at `at`.
fn say(app: &mut App, lump: &str, at: u64) {
    app.handle(
        event(Event::Live(Live::Delta(Delta::Text(lump.into())))),
        at,
    );
}

const REPLY: &str = "It is a cat";

/// How much of the answer the screen has on it: the longest run of it to be
/// read, which is what the client has shown of what arrived.
fn front(app: &mut App, at: u64) -> usize {
    let read = rows(app, at);

    (1..=REPLY.len())
        .rev()
        .find(|at| read.contains(&REPLY[..*at]))
        .unwrap_or(0)
}

#[test]
fn a_reply_shows_a_little_more_of_itself_as_the_stream_takes_its_time() {
    let mut app = asked();

    say(&mut app, "It", 0);
    assert_eq!(front(&mut app, 0), 2, "the first lump is whole");

    // Three more bytes, 100ms after those two: the stream says they are
    // worth that span, so half of them show in half of it. The third of the
    // three is a space, and a space at the edge of what has arrived may be
    // followed by more words, so it draws nothing until `is` is there.
    say(&mut app, " is", 100);
    assert_eq!(front(&mut app, 100), 2);
    assert_eq!(front(&mut app, 150), 2, "a space of its own draws nothing");
    assert_eq!(front(&mut app, 200), 5, "whole by the next lump's time");

    say(&mut app, " a", 200);
    say(&mut app, " cat", 300);
    assert_eq!(front(&mut app, 350), 9);

    // The whole answer is on the screen one span after the last lump, which
    // is as long as the stream took to send it and no longer.
    assert_eq!(front(&mut app, 400), REPLY.len());
}

#[test]
fn the_screen_is_asked_again_when_there_is_more_to_show() {
    let mut app = asked();

    for (part, lump) in ["It", " is", " a", " cat"].iter().enumerate() {
        say(&mut app, lump, part as u64 * 100);
    }

    // The front has bytes left at 350, so the screen is asked again, within
    // the span. Once it has them all nothing on the answer's account asks.
    let next = app.due(350).expect("the front is behind the stream");

    assert!(next > 350 && next <= 400, "within the span: {next}");
    assert_eq!(app.due(400), None);
}

#[test]
fn a_reply_is_never_shown_further_than_it_has_arrived() {
    let mut app = asked();
    let mut arrived = 0;

    for (part, lump) in ["It", " is", " a", " cat"].iter().enumerate() {
        let at = part as u64 * 100;

        say(&mut app, lump, at);
        arrived += lump.len();

        // Until the next lump is sent, nothing past what has arrived is read.
        for later in at..at + 99 {
            let shown = front(&mut app, later);

            assert!(shown <= arrived, "showed {shown} of {arrived} at {later}");
        }
    }

    assert_eq!(front(&mut app, 400), REPLY.len());
}

#[test]
fn a_reply_that_arrived_before_the_client_did_is_shown_whole() {
    let mut app = asked();

    // A view joining a session mid-reply is told all of it at once, and
    // withholds none of what it did not watch arrive.
    say(&mut app, "a whole sentence already written", 0);

    assert!(rows(&mut app, 0).contains("a whole sentence already written"));
    assert_eq!(app.due(0), None);
}

#[test]
fn a_reply_becomes_whole_the_moment_it_is_recorded() {
    let mut app = asked();

    say(&mut app, "one two three", 0);
    say(&mut app, " four five", 100);

    // Held back mid-lump, then the record of the answer arrives.
    let held = rows(&mut app, 110);
    assert!(!held.contains("one two three four five"), "{held}");

    app.handle(recorded(2, answer("one two three four five")), 120);

    assert!(rows(&mut app, 120).contains("one two three four five"));
    assert_eq!(app.due(120), None, "and no frame is asked for after it");
}

/// What is searched is the text on the screen, and the whole of a recorded
/// answer is still what a person copies.
#[test]
fn what_lines_say_is_as_far_as_they_show() {
    use lh_view::page::{
        Key, Shown,
        lines::{Env, Lines},
    };

    let mut mirror = mirror(Vec::new());

    for (part, lump) in ["It", " is", " a", " cat"].iter().enumerate() {
        mirror.apply(
            Event::Live(Live::Delta(Delta::Text((*lump).into()))),
            None,
            part as u64 * 100,
            0,
        );
    }

    let env = Env::default();
    let held = Lines::new(&mirror, &env).showing(Shown {
        text: 5,
        reasoning: 0,
    });

    // Search reads its lines from the same front the screen lays out, so a
    // line it lists is a line there is somewhere to go to.
    assert_eq!(held.source(&Key::Saying), "It is");

    // Lines with no front say all of it, which is what copying is built from.
    assert_eq!(
        Lines::new(&mirror, &env).source(&Key::Saying),
        REPLY,
        "a surface that invents no pace says the whole answer"
    );
}

/// The rows the reply stands on: what the screen holds between the prompt's
/// row and the border under the transcript.
fn reply_rows(app: &mut App, at: u64) -> Vec<String> {
    let rows: Vec<String> = app.screen(at).lines.iter().map(Line::text).collect();
    let start = rows
        .iter()
        .position(|row| row.contains("begin"))
        .expect("the prompt's row")
        + 2;
    let mut reply: Vec<String> = rows[start..]
        .iter()
        .take_while(|row| !row.starts_with('\u{2500}'))
        .cloned()
        .collect();

    while reply.last().is_some_and(String::is_empty) {
        reply.pop();
    }

    reply
}

/// Whether what stands now holds all that stood before: every row but the
/// last as it was, and the last of those the head of the one that grew.
fn advances(before: &[String], now: &[String]) -> bool {
    match before.split_last() {
        None => true,
        Some((last, rest)) => {
            now.len() > rest.len()
                && now[..rest.len()] == *rest
                && now[rest.len()].starts_with(last.as_str())
        }
    }
}

/// A reply that arrives with blank lines above it and spaces below draws
/// neither: the whitespace at its edges is no row of its own, and what has
/// arrived of it is shown a little further along without ever going back.
#[test]
fn a_reply_that_arrives_with_whitespace_at_its_edges_draws_only_its_words() {
    let mut app = asked();
    let mut read: Vec<String> = Vec::new();

    for (part, lump) in ["\n\nhel", "lo  \n"].iter().enumerate() {
        let at = part as u64 * 100;
        say(&mut app, lump, at);

        for now in at..at + 100 {
            let rows = reply_rows(&mut app, now);

            assert!(
                rows.first().is_none_or(|row| !row.trim().is_empty()),
                "a blank row above the reply at {now}: {rows:?}"
            );
            assert!(
                advances(&read, &rows),
                "the front went back at {now}: {read:?} then {rows:?}"
            );
            read = rows;
        }
    }

    assert_eq!(read, ["hello"], "and no row of the whitespace it came in");
}

/// A reply that arrives with four columns under it draws no row until the word
/// those columns stand before is there: an indentation is no line of its own,
/// and what has arrived of the reply is shown a little further along without
/// ever going back into the code block it opens.
#[test]
fn a_reply_that_arrives_indented_draws_no_row_before_its_first_word() {
    let mut app = asked();
    let mut read: Vec<String> = Vec::new();

    for (part, lump) in ["\n\n    ", "code  \n"].iter().enumerate() {
        let at = part as u64 * 100;
        say(&mut app, lump, at);

        for now in at..at + 100 {
            let rows = reply_rows(&mut app, now);

            assert!(
                rows.iter().all(|row| !row.trim().is_empty()),
                "a row of no words at {now}: {rows:?}"
            );
            assert!(
                advances(&read, &rows),
                "the front went back at {now}: {read:?} then {rows:?}"
            );
            read = rows;
        }
    }

    assert_eq!(read, ["    code"], "and its indentation is what it says");
}
