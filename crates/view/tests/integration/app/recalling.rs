//! The prompts written before, in any session: stepped back through in a
//! draft, and listed to choose one from.
use super::*;

/// An app whose owner recalls two prompts, the newest first.
fn recalling() -> App {
    let mut app = following();
    let prompts = vec![
        lh_session::protocol::Recalled::sent("go on"),
        lh_session::protocol::Recalled::sent("fix the\nlogin"),
    ];

    let recalled = Occurrence::Down(Down::Recall { tag: 1, prompts });
    assert!(app.handle(recalled, 0).is_empty());
    app
}

/// The last rows of the screen: the draft.
fn draft(app: &mut App, rows: usize) -> Vec<String> {
    let screen = text(app);
    let lines: Vec<&str> = screen.lines().collect();

    lines[lines.len() - rows..]
        .iter()
        .map(|line| line.trim_end().to_owned())
        .collect()
}

#[test]
fn up_steps_back_through_what_the_owner_recalls() {
    let mut app = recalling();
    let up = Key::new(Code::Up);

    assert!(press(&mut app, up).is_empty());
    assert_eq!(draft(&mut app, 1), ["go on"]);

    // The one before it: the caret is in its last line, so one more step
    // is a step up in it.
    assert!(press(&mut app, up).is_empty());
    assert_eq!(draft(&mut app, 2), ["fix the", "login"]);
}

#[test]
fn the_command_lists_them_and_the_one_chosen_goes_in_the_draft() {
    let mut app = recalling();
    kind(&mut app, "please ");

    press(&mut app, control('p'));
    kind(&mut app, "recall");
    assert!(enter(&mut app).is_empty());

    let top = border(&mut app);
    assert!(
        top.starts_with("─ recall · a prompt written before ─"),
        "{top}"
    );
    assert!(top.ends_with(" 2/2 ─"), "{top}");

    // The list grows up from the query: the newest prompt is the one
    // against it, and the one before climbs away above.
    let listed = listed(&mut app);
    assert!(listed[0].starts_with("fix the") && listed[0].ends_with("2 lines"));
    assert_eq!(listed[1], "go on");

    // Any word of it finds it.
    kind(&mut app, "login");
    assert!(enter(&mut app).is_empty());
    assert_eq!(app.focus(), Focus::Composer);
    assert_eq!(draft(&mut app, 2), ["please fix the", "login"]);
}

#[test]
fn a_prompt_sent_in_one_session_is_the_nearest_in_every_other() {
    let mut app = recalling();
    sessions::known(
        &mut app,
        vec![sessions::brief("root", 2), sessions::brief("other", 1)],
        0,
    );

    // Shown once, the other session holds what was recalled then.
    sessions::choose(&mut app, "other");
    press(&mut app, control('o'));

    kind(&mut app, "fix the tests");
    assert_eq!(enter(&mut app).len(), 1);

    for _ in 0..2 {
        press(&mut app, control('o'));
        press(&mut app, Key::new(Code::Up));
        assert_eq!(draft(&mut app, 1), ["fix the tests"]);
    }

    // One begun now holds them all. The clock has moved past the last Up, so
    // this one is a press of its own rather than the key held before it.
    sessions::known(&mut app, vec![sessions::brief("third", 1)], 0);
    sessions::choose(&mut app, "third");
    press_at(&mut app, Key::new(Code::Up), 1_000);
    assert_eq!(draft(&mut app, 1), ["fix the tests"]);
    press(&mut app, Key::new(Code::Up));
    assert_eq!(draft(&mut app, 1), ["go on"]);
}

/// A held key repeats far faster than a person presses, and a terminal that
/// reports no event types sends the two alike: the same arrow within `HOLD_MS`
/// of the last is the key held, which stops at the start of the draft rather
/// than running back through what was sent.
#[test]
fn a_held_up_stops_at_the_start_of_the_draft() {
    let mut app = recalling();
    kind(&mut app, "draft");
    press(&mut app, Key::new(Code::Left));

    // The first press completes the draft, and the row it lands in is no step
    // into what was sent.
    press_at(&mut app, Key::new(Code::Up), 1_000);
    assert_eq!(draft(&mut app, 1), ["draft"]);

    // The key still down arrives again inside the span: it goes no further.
    press_at(&mut app, Key::new(Code::Up), 1_050);
    assert_eq!(draft(&mut app, 1), ["draft"]);

    // Let go of it, and the press after is a press of its own.
    press_at(&mut app, Key::new(Code::Up), 1_200);
    assert_eq!(draft(&mut app, 1), ["go on"]);

    // A terminal that says which key is held needs no clock to say it.
    let mut app = recalling();
    kind(&mut app, "draft");
    let held = Key {
        repeat: true,
        ..Key::new(Code::Up)
    };
    press_at(&mut app, held, 0);
    press_at(&mut app, held, 0);
    assert_eq!(draft(&mut app, 1), ["draft"]);
}

#[test]
fn with_nothing_written_before_the_command_says_so() {
    let mut app = following();

    kind(&mut app, "/recall");
    assert!(enter(&mut app).is_empty());
    assert_eq!(app.focus(), Focus::Composer);
    assert!(text(&mut app).contains("no prompt was written before"));
}

#[test]
fn recall_from_the_palette_comes_back_to_the_draft() {
    let mut app = recalling();

    press(&mut app, control('p'));
    kind(&mut app, "recall");
    enter(&mut app);
    // The prompt against the query is the one chosen: the first of them.
    enter(&mut app);

    assert_eq!(app.focus(), Focus::Composer);
    assert_eq!(draft(&mut app, 1), ["go on"]);
}

/// A prompt dropped from a draft is listed with the prompts written before,
/// and the list says it was never sent.
#[test]
fn the_list_says_which_prompt_nobody_sent() {
    let mut app = following();
    let prompts = vec![
        lh_session::protocol::Recalled::sent("go on"),
        lh_session::protocol::Recalled {
            text: "half a thought".into(),
            unsent: true,
        },
    ];
    let recalled = Occurrence::Down(Down::Recall { tag: 1, prompts });
    assert!(app.handle(recalled, 0).is_empty());

    press(&mut app, control('p'));
    kind(&mut app, "recall");
    assert!(enter(&mut app).is_empty());

    let listed = listed(&mut app);
    assert!(listed[0].starts_with("half a thought") && listed[0].ends_with("unsent"));
    assert_eq!(listed[1], "go on", "{listed:?}");

    // The list grows up from the query, and the row against it is the older
    // one: a step up is the prompt nobody sent, and it goes into the draft
    // as any recalled prompt does.
    press(&mut app, Key::new(Code::Up));
    assert!(enter(&mut app).is_empty());
    assert_eq!(app.focus(), Focus::Composer);
    assert_eq!(draft(&mut app, 1), ["half a thought"]);
}
