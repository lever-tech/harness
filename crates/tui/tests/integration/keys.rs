//! Keys reach commands through the one table.
use lh_core::tool::Builtin;
use lh_front::keys::{Code, Key};
use lh_tui::keys::{Keymap, PENDING_MS, Pending, Press, parse};
use lh_view::command::{Action, COMMANDS, Focus, Scroll, Way};
use std::collections::BTreeMap;

fn ch(ch: char) -> Key {
    Key::new(Code::Char(ch))
}

/// A key as a binding names it.
fn key(binding: &str) -> Key {
    Key::read(binding).unwrap()
}

/// What a run of keys does: the action of each command it runs, `None`
/// where a key is no binding.
fn run(map: &Keymap, focus: Focus, keys: &[Key]) -> Vec<Option<Action>> {
    let mut pending = Pending::default();
    let mut ran = Vec::new();

    for key in keys {
        match map.press(&mut pending, focus, *key, 0) {
            Press::Run { command } => ran.push(Some(command.action)),
            Press::Miss => ran.push(None),
            Press::More => {}
        }
    }
    ran
}

fn table() -> Keymap {
    Keymap::new().unwrap()
}

/// What a config file bound or unbound, by binding and command name.
fn overrides(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    (pairs.iter())
        .map(|(binding, command)| ((*binding).to_owned(), (*command).to_owned()))
        .collect()
}

#[test]
fn the_table_is_a_keymap() {
    // Every binding reads, none hides another, and the draft stays typable.
    assert!(Keymap::new().is_ok());

    let mut names: Vec<&str> = (COMMANDS.iter())
        .map(|command| command.name)
        .filter(|name| !name.is_empty())
        .collect();
    let all = names.len();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), all, "a name runs one command");
}

#[test]
fn a_letter_is_text_in_the_draft_and_a_the_command_of_its_focus() {
    // Nothing in the draft is a bare character: typing is typing.
    assert!(matches!(
        run(&table(), Focus::Composer, &[ch('j')])[..],
        [None]
    ));

    // A chord is a command in the draft too.
    let palette = Some(Action::Palette);
    assert_eq!(
        run(&table(), Focus::Composer, &[Key::control('p')]),
        [palette]
    );

    // The same key means what its focus says: in a menu it walks the list.
    let up = Some(Action::Move(Way::Back));
    assert_eq!(run(&table(), Focus::Menu, &[Key::control('p')]), [up]);
}

#[test]
fn ctrl_m_reaches_the_model_choice_in_the_draft() {
    let map = table();

    assert_eq!(
        run(&map, Focus::Composer, &[Key::control('m')]),
        [Some(Action::Model)]
    );
}

#[test]
fn ctrl_u_empties_the_editor_from_any_focus_that_types() {
    let clear = Some(Action::Clear);

    assert_eq!(
        run(&table(), Focus::Composer, &[Key::control('u')]),
        [clear]
    );
    assert_eq!(run(&table(), Focus::Menu, &[Key::control('u')]), [clear]);
}

#[test]
fn the_history_moves_in_lines_screens_and_prompts() {
    let map = table();

    let line = Some(Action::Scroll(Scroll::Line(Way::On)));
    assert_eq!(run(&map, Focus::Composer, &[key("ctrl+down")]), [line]);

    let back = Some(Action::Scroll(Scroll::Line(Way::Back)));
    assert_eq!(run(&map, Focus::Composer, &[key("ctrl+up")]), [back]);

    let page = Some(Action::Scroll(Scroll::Page(Way::On)));
    assert_eq!(run(&map, Focus::Composer, &[key("pagedown")]), [page]);

    let screen_back = Some(Action::Scroll(Scroll::Page(Way::Back)));
    assert_eq!(run(&map, Focus::Composer, &[key("pageup")]), [screen_back]);

    let end = Some(Action::Scroll(Scroll::End(Way::On)));
    assert_eq!(run(&map, Focus::Composer, &[key("ctrl+end")]), [end]);

    let first = Some(Action::Scroll(Scroll::End(Way::Back)));
    assert_eq!(run(&map, Focus::Composer, &[key("ctrl+home")]), [first]);

    let prompt = Some(Action::Prompt(Way::On));
    assert_eq!(
        run(&map, Focus::Composer, &[key("ctrl+pagedown")]),
        [prompt]
    );

    let prompt_back = Some(Action::Prompt(Way::Back));
    assert_eq!(
        run(&map, Focus::Composer, &[key("ctrl+pageup")]),
        [prompt_back]
    );

    // In the draft a bare `j` stays text, and the history moves by chord.
    assert!(matches!(run(&map, Focus::Composer, &[ch('j')])[..], [None]));
}

#[test]
fn a_sequence_runs_when_it_is_whole() {
    let overrides: BTreeMap<String, String> = [("alt+x s".to_owned(), "stop".to_owned())]
        .into_iter()
        .collect();
    let map = Keymap::with_overrides(&overrides).unwrap();

    // The first key only begins it.
    assert_eq!(
        run(
            &map,
            Focus::Composer,
            &[Key::parse("alt+x").unwrap(), ch('s')]
        ),
        [Some(Action::Stop)]
    );

    // A sequence that goes nowhere is dropped whole, and the next key
    // starts afresh.
    let palette = Some(Action::Palette);
    assert_eq!(
        run(
            &map,
            Focus::Composer,
            &[Key::parse("alt+x").unwrap(), ch('x'), Key::control('p')]
        ),
        [None, palette]
    );
}

#[test]
fn the_palette_can_say_which_keys_reach_a_command() {
    let map = table();
    let named = |name: &str| {
        (COMMANDS.iter())
            .find(|command| command.name == name)
            .unwrap()
    };
    let acting = |action: Action| {
        (COMMANDS.iter())
            .find(|command| command.action == action)
            .unwrap()
    };

    // A command a person does rarely is two keys: the prefix, and the
    // letter that names it.
    assert_eq!(
        map.keys(named("timeline"), Focus::Composer),
        ["alt+g t".to_owned()]
    );
    assert_eq!(
        map.keys(named("copy"), Focus::Composer),
        ["alt+y".to_owned()]
    );

    let palette = acting(Action::Palette);
    assert_eq!(map.keys(palette, Focus::Composer), ["ctrl+p"]);

    // The model choice has its one-key hotkey beside the two-key row.
    let model = acting(Action::Model);
    let keys = map.keys(model, Focus::Composer);
    assert!(keys.contains(&"ctrl+m".to_owned()), "{keys:?}");
    assert!(keys.contains(&"alt+g j".to_owned()), "{keys:?}");

    // Esc is the first of two: the palette does not offer it as a way.
    let escape = acting(Action::Escape);
    assert_eq!(map.keys(escape, Focus::Composer), ["esc"]);
    assert!(map.keys(escape, Focus::Menu).is_empty());

    assert!(parse("ctrl+").is_none());
    assert!(parse("hyper+x").is_none());
    assert_eq!(parse("+").unwrap(), [ch('+')]);
}

#[test]
fn a_two_key_row_runs_on_the_letter_that_completes_it() {
    let map = table();
    let alt_g = |map: &Keymap, letter: char| run(map, Focus::Composer, &[key("alt+g"), ch(letter)]);

    // Every letter of the prefix reaches the command it names, and the
    // first key alone reaches nothing.
    for (letter, action) in [
        ('t', Action::Timeline),
        ('i', Action::Name),
        ('p', Action::Profile),
        ('e', Action::Effort),
        ('c', Action::Compact),
        ('f', Action::Fork),
        ('s', Action::Stats),
        ('b', Action::Archive { listed: false }),
        ('d', Action::Delete { listed: false }),
        ('o', Action::Shell),
        ('m', Action::Switch(Builtin::Mcp)),
        ('a', Action::Switch(Builtin::Agent)),
        ('k', Action::Warm),
        ('w', Action::Withdraw),
        ('l', Action::Attach),
        ('u', Action::Detach),
        ('x', Action::EditContext),
        ('z', Action::Spell),
        ('h', Action::Help),
    ] {
        assert_eq!(alt_g(&map, letter), [Some(action)], "alt+g {letter}");
    }

    assert!(run(&map, Focus::Composer, &[key("alt+g")]).is_empty());
}

#[test]
fn a_letter_that_completes_no_sequence_is_no_text_and_the_next_key_starts_afresh() {
    let map = table();
    // A key the prefix does not name goes nowhere: it is not typed either.
    assert_eq!(run(&map, Focus::Composer, &[key("alt+g"), ch('q')]), [None]);

    // The sequence is spent: what comes next is a key of its own.
    assert_eq!(
        run(
            &map,
            Focus::Composer,
            &[key("alt+g"), ch('q'), Key::control('p')]
        ),
        [None, Some(Action::Palette)]
    );
}

#[test]
fn a_started_sequence_waits_a_bounded_time_for_its_next_key() {
    let map = table();
    let mut pending = Pending::default();
    let press =
        |pending: &mut Pending, key: Key, now_ms| map.press(pending, Focus::Composer, key, now_ms);

    assert!(matches!(
        press(&mut pending, key("alt+g"), 1_000),
        Press::More
    ));
    assert_eq!(pending.until(), Some(1_000 + PENDING_MS));
    assert_eq!(pending.said(), "alt+g");

    // The last millisecond of the wait still completes the sequence.
    assert!(matches!(
        press(&mut pending, ch('t'), 1_000 + PENDING_MS - 1),
        Press::Run { command, .. } if command.action == Action::Timeline
    ));
    assert!(pending.is_empty());

    // The moment it is over, the letter is a key of its own: in the draft a
    // bare letter is text, and no part of what came before it.
    assert!(matches!(
        press(&mut pending, key("alt+g"), 1_000),
        Press::More
    ));
    assert!(matches!(
        press(&mut pending, ch('t'), 1_000 + PENDING_MS),
        Press::Miss
    ));
    assert!(pending.is_empty());
}

#[test]
fn a_prefix_row_shadows_what_cannot_follow_it() {
    // A sequence that is another's beginning can never run: it is refused,
    // as a single key that would hide a longer one is.
    let error = match Keymap::with_overrides(&overrides(&[("alt+g", "help")])) {
        Ok(_) => panic!("a shadowed prefix was taken"),
        Err(error) => error,
    };

    assert_eq!(error.name(), "ShadowedKey");
    assert!(
        error.report(false).contains("alt+g then alt+g "),
        "{}",
        error.report(false)
    );
}

#[test]
fn a_two_key_row_keeps_the_draft_typable_where_a_bare_character_would_not() {
    // The second key of a sequence is no key of the draft: only the first
    // one is spent on it.
    let map = Keymap::with_overrides(&overrides(&[("alt+g z", "stop")])).unwrap();
    assert_eq!(
        run(&map, Focus::Composer, &[key("alt+g"), ch('z')]),
        [Some(Action::Stop)]
    );

    // A sequence that begins with a bare character is still no binding.
    let error = match Keymap::with_overrides(&overrides(&[("x y", "stop")])) {
        Ok(_) => panic!("a sequence of typed characters was taken"),
        Err(error) => error,
    };
    assert_eq!(error.name(), "UntypableKey");
}

#[test]
fn a_config_file_binds_and_unbinds_a_sequence() {
    // An empty name is no command: the sequence reaches nothing, and the
    // rest of the prefix is as it was.
    let map = Keymap::with_overrides(&overrides(&[("alt+g t", "")])).unwrap();
    assert_eq!(run(&map, Focus::Composer, &[key("alt+g"), ch('t')]), [None]);
    assert_eq!(
        run(&map, Focus::Composer, &[key("alt+g"), ch('h')]),
        [Some(Action::Help)]
    );

    // A single row unbinds the same way.
    let map = Keymap::with_overrides(&overrides(&[("ctrl+s", "")])).unwrap();
    assert_eq!(run(&map, Focus::Composer, &[Key::control('s')]), [None]);
}

#[test]
fn no_command_named_load_is_left() {
    // A file of a mount goes with a prompt by naming it as `@name` in the
    // draft: no command lists them any more.
    assert!(
        !COMMANDS.iter().any(|command| command.name == "load"),
        "a load command is still in the table"
    );
}
