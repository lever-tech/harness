//! What the screen's motion asks of the client's clock: one wake for each time
//! a row that moves paints something else, and none for a row no person sees.
use super::*;
use serde_json::json;

/// The rows on the screen at `at`, styles and all: what a draw puts up.
fn rows(app: &mut App, at: u64) -> Vec<Line> {
    app.screen(at).lines
}

/// Wake the way a client does — ask when the screen is due, move the clock
/// there and draw — and count the wakes, and those that painted something the
/// one before did not.
fn waking(app: &mut App, from: u64, span_ms: u64) -> (usize, usize) {
    let end = from + span_ms;
    let mut at = from;
    let mut wakes = 0;
    let mut changed = 0;
    let mut painted = rows(app, at);

    while let Some(due) = app.due(at) {
        if due > end {
            break;
        }

        at = due;
        wakes += 1;

        let now = rows(app, at);
        if now != painted {
            changed += 1;
            painted = now;
        }
    }

    (wakes, changed)
}

fn phase_status(phase: Phase) -> Event {
    Event::Status {
        status: Some(Status { phase, ..working() }),
        runtime: Default::default(),
    }
}

/// A turn whose one call is going: its header shines, and the call is the
/// block the person sees moving.
fn going(command: &str) -> App {
    let mut app = following();

    app.handle(recorded(0, started(1)), 0);
    app.handle(recorded(1, user("go")), 0);
    app.handle(recorded(2, call("shell", json!({"command": command}))), 0);
    app.handle(recorded(3, ruled("a", "allow", None)), 0);
    app.handle(event(phase_status(Phase::Tool)), 0);

    app
}

/// The same turn with its call waiting on a child instead: its header
/// breathes.
fn waiting() -> App {
    let mut app = following();

    app.handle(recorded(0, started(1)), 0);
    app.handle(recorded(1, user("go")), 0);
    app.handle(
        recorded(
            2,
            call("agent", json!({"action": "wait", "names": ["review"]})),
        ),
        0,
    );
    app.handle(recorded(3, ruled("a", "allow", None)), 0);
    app.handle(event(phase_status(Phase::Tool)), 0);

    app
}

/// A header that breathes turns over once a period: it is woken for those two
/// turns in two periods, and for nothing of the sixty-four frames between.
#[test]
fn a_header_that_breathes_wakes_once_for_each_time_it_turns() {
    let mut app = waiting();

    // The mark it wears is a breathe, and the screen says when it turns next.
    assert!(
        rows(&mut app, 0)
            .iter()
            .any(|row| row.text().contains("review"))
    );
    assert_eq!(app.due(0), Some(2_400), "one period of the swell");

    let (wakes, painted) = waking(&mut app, 0, 4_800);

    assert_eq!(wakes, 2, "two turns in two periods, not one a frame");
    assert_eq!(painted, 2, "and each wake paints one of them");
}

/// A window crosses the row it is on: woken for each face it wears there, and
/// for a row too short to fill its travel that is fewer than a frame each time.
#[test]
fn a_window_wakes_only_for_the_faces_it_wears() {
    // Two words: three faces a period, since the window leaves the row before
    // the period ends.
    let mut short = going("ls");
    let (wakes, painted) = waking(&mut short, 0, 4_800);

    assert_eq!(wakes, painted, "every wake paints something else");
    assert_eq!(wakes, 6, "three faces in each of two periods");

    // A row long enough that the window spends the period over it wears a new
    // face on every frame but the last two, where it has left the words.
    let mut long = going(&"x".repeat(48));
    let (wakes, painted) = waking(&mut long, 0, 2_400);

    assert_eq!(wakes, painted);
    assert_eq!(wakes, 30, "one a frame while the window crosses the words");
}

/// Nothing a person cannot see asks for a frame: a row scrolled off the
/// screen, a menu over the transcript, and a session where nothing goes.
#[test]
fn nothing_that_cannot_be_seen_wakes_the_client() {
    // The moving call is behind the prompts that came after it.
    let mut app = following();

    app.handle(recorded(0, started(1)), 0);
    app.handle(recorded(1, user("go")), 0);
    app.handle(recorded(2, call("shell", json!({"command": "ls"}))), 0);
    app.handle(recorded(3, ruled("a", "allow", None)), 0);
    app.handle(event(phase_status(Phase::Tool)), 0);
    for at in 0..40 {
        app.handle(recorded(4 + at, user(&format!("prompt {at}"))), 0);
    }

    let shown = rows(&mut app, 0);
    assert!(
        !shown.iter().any(|row| row.text().starts_with("▸ ls")),
        "the moving row is off the screen"
    );
    assert_eq!(app.due(0), None, "a row no person sees asks for no frame");

    // The same screen, with a menu over it.
    let mut menu = going("ls");
    rows(&mut menu, 0);
    assert_eq!(menu.due(0), Some(375));

    press(&mut menu, control('p'));
    rows(&mut menu, 0);
    assert_eq!(menu.due(0), None, "a menu covers the transcript");

    // And a session where nothing goes: no phase is reported at all.
    let mut quiet = following();
    quiet.handle(recorded(0, started(1)), 0);
    quiet.handle(recorded(1, user("go")), 0);
    quiet.handle(recorded(2, call("shell", json!({"command": "ls"}))), 0);
    quiet.handle(recorded(3, ruled("a", "allow", None)), 0);

    assert_eq!(quiet.due(0), None, "nothing to paint, nothing to wake for");
}
