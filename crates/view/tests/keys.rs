//! Keys reach commands through the one table.
use lh_front::keys::{Code, Key};
use lh_view::{
    command::{Action, COMMANDS, Focus, Scroll, Way, named_command},
    keys::{Keymap, Pending, Press, parse},
    outline::Step,
};

fn ch(ch: char) -> Key {
    Key::new(Code::Char(ch))
}

/// What a run of keys does: the action and count of each command it runs,
/// `None` where a key is no binding.
fn run(focus: Focus, keys: &[Key]) -> Vec<Option<(Action, Option<u32>)>> {
    let map = Keymap::new().unwrap();
    let mut pending = Pending::default();
    let mut ran = Vec::new();

    for key in keys {
        match map.press(&mut pending, focus, *key) {
            Press::Run { command, count } => ran.push(Some((command.action, count))),
            Press::Miss => ran.push(None),
            Press::More => {}
        }
    }
    ran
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

    assert_eq!(named_command("compact").unwrap().action, Action::Compact);
    assert!(named_command("").is_none());
}

#[test]
fn letters_are_commands_in_the_history_and_text_in_the_draft() {
    let down = Some((Action::Step(Step::Down), None));

    assert_eq!(run(Focus::History, &[ch('j')]), [down]);
    assert!(matches!(run(Focus::Composer, &[ch('j')])[..], [None]));

    // A chord is a command in the draft too.
    let palette = Some((Action::Palette, None));
    assert_eq!(run(Focus::Composer, &[Key::control('p')]), [palette]);
    assert_eq!(run(Focus::History, &[ch(' ')]), [palette]);

    // The same key means what its focus says.
    let up = Some((Action::Move(Way::Back), None));
    assert_eq!(run(Focus::Menu, &[Key::control('p')]), [up]);
}

#[test]
fn a_sequence_runs_when_it_is_whole() {
    let first = Some((Action::Step(Step::First), None));
    assert_eq!(run(Focus::History, &[ch('g'), ch('g')]), [first]);

    // A capital is itself, however the terminal reports the shift.
    let shifted = Key {
        shift: true,
        ..ch('M')
    };
    let fold_all = Some((Action::FoldAll, None));
    assert_eq!(run(Focus::History, &[ch('z'), shifted]), [fold_all]);

    // A sequence that goes nowhere is dropped whole, and the next key
    // starts afresh.
    let down = Some((Action::Step(Step::Down), None));
    assert_eq!(
        run(Focus::History, &[ch('g'), ch('x'), ch('j')]),
        [None, down]
    );
}

#[test]
fn a_count_comes_first() {
    let keys = [ch('1'), ch('0'), ch('j')];
    assert_eq!(
        run(Focus::History, &keys),
        [Some((Action::Step(Step::Down), Some(10)))]
    );

    let half = Scroll::Half(Way::On);
    assert_eq!(
        run(Focus::History, &[ch('3'), Key::control('d')]),
        [Some((Action::Scroll(half), Some(3)))]
    );

    // In a menu a digit is text.
    assert!(matches!(run(Focus::Menu, &[ch('3')])[..], [None]));
}

#[test]
fn the_palette_can_say_which_keys_reach_a_command() {
    let map = Keymap::new().unwrap();
    let sessions = named_command("sessions").unwrap();

    assert_eq!(map.keys(sessions, Focus::History), ["g s"]);
    assert!(map.keys(sessions, Focus::Composer).is_empty());

    let palette = (COMMANDS.iter())
        .find(|command| command.action == Action::Palette)
        .unwrap();
    assert_eq!(map.keys(palette, Focus::History), ["space", ":", "ctrl+p"]);

    assert!(parse("ctrl+").is_none());
    assert!(parse("hyper+x").is_none());
    assert_eq!(parse("+").unwrap(), [ch('+')]);
}
