//! What the screen's motion asks of the client's clock: one wake for each time
//! a row that moves paints something else, and none for a row no person sees.
use super::*;
use lh_front::line::Style;
use lh_session::machine::Delta;
use lh_view::page::Zoom;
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

/// The same turn with its call waiting on a child instead: its work is still
/// going, and its header moves like any other.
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

/// A reply being written: its reasoning and the call it is naming are two
/// rows of one list, and both of them move.
fn writing() -> App {
    let mut app = following();

    app.set_zoom(Zoom::Steps);
    app.handle(recorded(0, started(1)), 0);
    app.handle(recorded(1, user("go")), 0);
    app.handle(recorded(2, calls(&["a"])), 0);
    app.handle(
        event(Event::Live(Live::Delta(Delta::Reasoning("hm".into())))),
        0,
    );
    app.handle(
        event(Event::Live(Live::Delta(Delta::Call(Some("shell".into()))))),
        0,
    );
    app.handle(event(phase_status(Phase::Thinking)), 0);

    app
}

/// The rows on the screen at `at` that wear the mark of work still going.
fn moving_rows(app: &mut App, at: u64) -> usize {
    let going = |style: Style| {
        matches!(
            style,
            Style::ShineBase | Style::ShineEdge | Style::ShineCore
        )
    };

    (rows(app, at).iter())
        .filter(|row| row.spans.iter().any(|span| going(span.style)))
        .count()
}

/// The change the screen makes next, found the slow way: draw every
/// millisecond until the rows differ from the ones at `from`, within two
/// periods of the motion.
fn changed_by(app: &mut App, from: u64) -> Option<u64> {
    let painted = rows(app, from);

    (from + 1..=from + 2 * 2_400).find(|at| rows(app, *at) != painted)
}

/// The time the screen names is the frame that changes it: at every frame of
/// a period, and between two of them, on one moving row, on two at once, and
/// where a fold decides which row moves.
#[test]
fn the_time_the_screen_names_is_the_frame_that_changes_it() {
    let mut shapes = vec![("one mover", going("ls"), 1), ("two movers", writing(), 2)];

    // The same two rows, with the list they stand in closed: the list is what
    // moves now, and the rows under it are not on the screen at all.
    let mut folded = writing();
    folded.set_zoom(Zoom::Story);
    shapes.push(("a mover under a fold", folded, 1));

    for (shape, mut app, moving) in shapes {
        assert_eq!(moving_rows(&mut app, 0), moving, "{shape}");
        let mut times: Vec<u64> = (0..32).map(|frame| frame * 50).collect();
        // A time between two frames asks for the frame after it.
        times.push(1_037);

        for now in times {
            // A client draws, and then asks when it has to draw again.
            rows(&mut app, now);
            let named = app.due(now);
            let found = changed_by(&mut app, now);

            assert_eq!(named, found, "{shape} at {now}");
        }
    }
}

/// A lay from a time already past is drawn again at once, rather than leaving
/// the mark it laid to stand still for ever.
#[test]
fn a_screen_laid_in_the_past_is_drawn_again() {
    let mut app = going("ls");

    // Laid at nothing, the light's next cell comes a frame later.
    rows(&mut app, 0);
    assert_eq!(app.due(0), Some(50));

    // Asked at a time past that, the screen says to draw it now.
    assert_eq!(app.due(500), Some(500));
}

/// The end of the clock is no frame at all: asking there names nothing, and
/// wraps round to no frame it has been in.
#[test]
fn the_end_of_the_clock_names_no_time() {
    let mut app = going("ls");

    rows(&mut app, u64::MAX);
    assert_eq!(app.due(u64::MAX), None);
}

/// Work paused on a child is work still going: the header carries the same
/// light as any other, and is woken for on the frames it paints.
#[test]
fn a_header_that_waits_on_a_child_shines_like_any_other() {
    let mut app = waiting();

    assert!(
        rows(&mut app, 0)
            .iter()
            .any(|row| row.text().contains("review"))
    );
    assert_eq!(app.due(0), Some(50), "the next frame of the light");

    let (wakes, painted) = waking(&mut app, 0, 1_000);

    assert_eq!(wakes, painted, "every wake paints something else");
    assert_eq!(
        wakes, 15,
        "one a frame while the light is on its fifteen cells"
    );
}

/// A light moves a cell a frame: a row long enough to hold one is woken for on
/// every frame, and a row too short for that only for the frames it is lit.
#[test]
fn a_light_wakes_only_the_frames_it_is_on_the_row_for() {
    // Two words: lit for seven frames of each spacing of forty-eight, and no
    // wake for the forty-one it rests.
    let mut short = going("ls");
    let (wakes, painted) = waking(&mut short, 0, 2_400);

    assert_eq!(wakes, painted, "every wake paints something else");
    assert_eq!(
        wakes, 3,
        "the crown on either word, the frame it leaves them, and the one it comes back on"
    );

    // A row long enough to hold a whole light is crossed on every frame.
    let mut long = going(&"x".repeat(48));
    let (wakes, painted) = waking(&mut long, 0, 2_400);

    assert_eq!(wakes, painted);
    assert_eq!(wakes, 48, "one a frame for one period");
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
    assert_eq!(menu.due(0), Some(50));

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
