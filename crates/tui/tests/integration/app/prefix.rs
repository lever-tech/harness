//! A sequence of two keys: the first waits on the border for the second,
//! and a key it does not name reaches nothing.
use super::*;

/// How long a notice stands on the border: the tests here say what a
/// sequence adds to the clock, not what a notice already does.
const NOTICE_MS: u64 = 3_000;

#[test]
fn alt_g_j_opens_the_model_choice_and_asks_the_owner_for_the_models() {
    let mut app = following();
    assert!(press_at(&mut app, key("alt+g"), 1_000).is_empty());

    let sent = press_at(&mut app, char('j'), 1_100);
    assert_eq!(sent, [Intent::Send(Up::Models { tag: 3 })]);
    assert!(border_at(&mut app, 1_100).starts_with("─ model ·"));
}

#[test]
fn ctrl_m_opens_the_model_choice_and_asks_the_owner_for_the_models() {
    let mut app = following();
    let sent = press(&mut app, control('m'));

    assert_eq!(sent, [Intent::Send(Up::Models { tag: 3 })]);
    assert!(border(&mut app).starts_with("─ model ·"));
}

#[test]
fn the_letter_after_the_prefix_runs_its_command() {
    // `help`, from the two keys, once the first has waited on the border.
    let mut app = following();

    assert!(press_at(&mut app, key("alt+g"), 1_000).is_empty());
    assert_eq!(app.focus(), Focus::Composer, "the first key runs nothing");

    assert!(press_at(&mut app, char('h'), 1_100).is_empty());
    assert_eq!(app.focus(), Focus::Menu);
    assert!(
        border(&mut app).starts_with("─ keys"),
        "{}",
        border(&mut app)
    );

    // A command that says what it could not do says it from a sequence too.
    let mut app = following();
    press_at(&mut app, key("alt+g"), 1_000);
    press_at(&mut app, char('t'), 1_100);

    assert!(
        border_at(&mut app, 1_100).contains("there is no prompt to go back to yet"),
        "{:?}",
        border_at(&mut app, 1_100)
    );
}

#[test]
fn a_sequence_shows_the_keys_that_wait_for_their_next_one() {
    let mut app = following();
    press_at(&mut app, key("alt+g"), 1_000);
    let waiting = border_at(&mut app, 1_100);

    assert!(waiting.contains("alt+g …"), "{waiting:?}");

    // The second key is the answer: what waited is gone with it.
    press_at(&mut app, char('s'), 1_200);
    assert!(!border_at(&mut app, 1_200).contains("alt+g …"));
}

#[test]
fn a_sequence_that_waits_too_long_reaches_nothing_and_says_so() {
    let mut app = following();
    press_at(&mut app, key("alt+g"), 1_000);

    // It ends on its own clock, and the border is where the person reads
    // that it did.
    assert_eq!(app.due(1_000), Some(1_000 + PENDING_MS));
    assert!(border_at(&mut app, 1_000 + PENDING_MS - 1).contains("alt+g …"));

    let after = border_at(&mut app, 1_000 + PENDING_MS);
    assert!(!after.contains("alt+g …"), "{after:?}");
    assert!(after.contains("alt+g: no command"), "{after:?}");

    // What it says is a notice as any other: its own three seconds, then
    // the border is the session's again.
    let over = 1_000 + PENDING_MS + NOTICE_MS;
    assert_eq!(app.due(1_000 + PENDING_MS), Some(over));
    assert!(!border_at(&mut app, over).contains("no command"));
    assert_eq!(app.due(over), None);
}

#[test]
fn a_key_no_sequence_names_ends_it_without_being_typed() {
    let mut app = following();
    kind(&mut app, "hi");
    press_at(&mut app, key("alt+g"), 1_000);

    assert!(press_at(&mut app, char('q'), 1_100).is_empty());

    let said = border_at(&mut app, 1_100);
    assert!(said.contains("alt+g q: no command"), "{said:?}");

    // `q` was the second key of a sequence, not text in the draft.
    let draft = text(&mut app);
    assert!(draft.contains("hi"), "{draft:?}");
    assert!(!draft.contains("hiq"), "{draft:?}");
}

#[test]
fn esc_puts_a_sequence_down_and_says_nothing() {
    let mut app = following();
    press_at(&mut app, key("alt+g"), 1_000);

    assert!(did(&app.handle(Occurrence::Key(Key::new(Code::Esc)), 1_100)).is_empty());

    let said = border_at(&mut app, 1_100);
    assert!(!said.contains("alt+g"), "{said:?}");
    assert!(!said.contains("no command"), "{said:?}");
    assert_eq!(app.due(1_100), None);

    // The cancel is no first `esc` of the gesture: the next one is, and
    // the one after it opens the timeline.
    assert!(did(&app.handle(Occurrence::Key(Key::new(Code::Esc)), 1_200)).is_empty());
    assert_eq!(
        did(&app.handle(Occurrence::Key(Key::new(Code::Esc)), 1_300)),
        [("root", "timeline")]
    );
}

#[test]
fn a_config_file_rebinds_and_unbinds_both_rows() {
    // The letter after the prefix may be given to another command, and the
    // one it reached before is no longer there.
    let mut app = following();
    app.set_keymap(overridden("alt+g t", "help"));
    press_at(&mut app, key("alt+g"), 1_000);
    assert!(press_at(&mut app, char('t'), 1_100).is_empty());
    assert_eq!(app.focus(), Focus::Menu);
    assert!(border(&mut app).starts_with("─ keys"));

    // A row with no command reaches nothing, and names the keys it was.
    let mut app = following();
    app.set_keymap(overridden("alt+g t", ""));
    press_at(&mut app, key("alt+g"), 1_000);
    assert!(press_at(&mut app, char('t'), 1_100).is_empty());
    assert!(
        border_at(&mut app, 1_100).contains("alt+g t: no command"),
        "{:?}",
        border_at(&mut app, 1_100)
    );

    // A single row unbinds the same way, and the keys are the draft's again.
    let mut app = following();
    app.set_keymap(overridden("ctrl+s", ""));
    assert!(press_at(&mut app, control('s'), 1_000).is_empty());
    assert_eq!(app.focus(), Focus::Composer);
}

#[test]
fn the_help_menu_lists_a_sequence_as_the_keys_that_reach_it() {
    // A screen tall enough for every key: help cuts the rest like any list.
    let mut app = App::new("root".into(), ME.into(), origin(), Env::default(), 60, 80).unwrap();
    app.open();
    app.handle(head(0), 0);
    press(&mut app, control('p'));
    kind(&mut app, "help");
    enter(&mut app);

    let rows = listed(&mut app);

    for keys in ["alt+g t", "alt+y", "alt+n", "alt+.", "alt+,"] {
        assert!(
            rows.iter()
                .any(|row| row.trim_start().starts_with(keys) && row.contains("in the draft")),
            "{keys} is not listed: {rows:?}"
        );
    }
}

#[test]
fn a_lost_connection_ends_a_sequence_and_is_said_in_its_place() {
    let mut app = following();
    press_at(&mut app, key("alt+g"), 1_000);

    // The connection goes: what waited is put down, and the slot says what
    // matters more than half a key.
    app.handle(Occurrence::Lost(None), 1_100);

    let said = border_at(&mut app, 1_100);
    assert!(said.contains("the connection to lh is gone"), "{said:?}");
    assert!(!said.contains("alt+g"), "{said:?}");

    // Its second letter is a key of the draft again, and runs nothing.
    assert!(press_at(&mut app, char('t'), 1_200).is_empty());

    // A sequence begun while it is gone waits its time and goes in silence:
    // the slot is the problem's, not a half-key's.
    press_at(&mut app, key("alt+g"), 2_000);

    let said = border_at(&mut app, 2_100);
    assert!(said.contains("the connection to lh is gone"), "{said:?}");
    assert!(!said.contains("alt+g …"), "{said:?}");

    let said = border_at(&mut app, 2_000 + PENDING_MS);
    assert!(said.contains("the connection to lh is gone"), "{said:?}");
    assert!(!said.contains("no command"), "{said:?}");
}
