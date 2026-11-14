//! Few rows and columns: what must be read is whole while it can be, what
//! is cut says so, and the border says a part whole or not at all.
use super::*;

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
        ["allow? rm -rf", "/tmp/lh-nothing-here", "/tmp/and-more…"]
    );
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
