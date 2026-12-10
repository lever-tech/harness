//! The prompts written before, in any session: stepped back through in a
//! draft, and listed to choose one from.
use super::*;

/// An app whose owner recalls two prompts, the newest first.
fn recalling() -> App {
    let mut app = following();
    let prompts = vec!["go on".into(), "fix the\nlogin".into()];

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

    // One begun now holds them all.
    sessions::known(&mut app, vec![sessions::brief("third", 1)], 0);
    sessions::choose(&mut app, "third");
    press(&mut app, Key::new(Code::Up));
    assert_eq!(draft(&mut app, 1), ["fix the tests"]);
    press(&mut app, Key::new(Code::Up));
    assert_eq!(draft(&mut app, 1), ["go on"]);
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
