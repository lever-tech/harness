//! Keys reach commands through the one table.
use lh_front::keys::{Code, Key};
use lh_view::{
    command::{Action, COMMANDS, Focus, Scroll, Way},
    keys::{Keymap, Pending, Press, parse},
};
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
        match map.press(&mut pending, focus, *key) {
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
    let overrides: BTreeMap<String, String> = [("ctrl+b s".to_owned(), "stop".to_owned())]
        .into_iter()
        .collect();
    let map = Keymap::with_overrides(&overrides).unwrap();

    // The first key only begins it.
    assert_eq!(
        run(&map, Focus::Composer, &[Key::control('b'), ch('s')]),
        [Some(Action::Stop)]
    );

    // A sequence that goes nowhere is dropped whole, and the next key
    // starts afresh.
    let palette = Some(Action::Palette);
    assert_eq!(
        run(
            &map,
            Focus::Composer,
            &[Key::control('b'), ch('x'), Key::control('p')]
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

    // What has no chord is a name in the palette: `timeline` and `copy` wait
    // there, so no chord of the draft is spent on them.
    assert!(map.keys(named("timeline"), Focus::Composer).is_empty());
    assert!(map.keys(named("copy"), Focus::Composer).is_empty());

    let palette = acting(Action::Palette);
    assert_eq!(map.keys(palette, Focus::Composer), ["ctrl+p"]);

    // Esc is the first of two: the palette does not offer it as a way.
    let escape = acting(Action::Escape);
    assert_eq!(map.keys(escape, Focus::Composer), ["esc"]);
    assert!(map.keys(escape, Focus::Menu).is_empty());

    assert!(parse("ctrl+").is_none());
    assert!(parse("hyper+x").is_none());
    assert_eq!(parse("+").unwrap(), [ch('+')]);
}
