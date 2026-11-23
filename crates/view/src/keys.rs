//! From keys to commands.
//!
//! A binding is a sequence of keys in one focus: `ctrl+p`, `g g`, `z M`.
//! The keymap is built from the command table and what a file bound
//! differently. A surface sends every key here and acts on the answer.
//!
//! In the history a count may come first (`5 j`). In the draft a key that
//! is no binding is text, so only chords and named keys are bound there.
use crate::command::{COMMANDS, Command, Focus};
use lh_core::error::{Error, Fact};
use lh_front::keys::{Code, Key};
use std::collections::BTreeMap;

/// Legacy terminals send Ctrl-I, Ctrl-M, Ctrl-H and Ctrl-[ as Tab, Enter,
/// Backspace and Esc, and cannot distinguish Ctrl on Esc, Enter, Tab or
/// Backspace.
fn legacy_control_alias(key: &Key) -> bool {
    key.control
        && matches!(
            key.code,
            Code::Char('i' | 'I' | 'm' | 'M' | 'h' | 'H' | '[')
                | Code::Esc
                | Code::Enter
                | Code::Tab
                | Code::Backspace
        )
}

/// The keys of a binding written as `ctrl+p`, `g g` or `shift+enter`: keys
/// apart by spaces, modifiers joined by `+`, a character as itself.
pub fn parse(binding: &str) -> Option<Vec<Key>> {
    binding
        .split(' ')
        .map(|text| {
            Key::read(text)
                .filter(|key| !legacy_control_alias(key))
                .map(Key::for_binding)
        })
        .collect()
}

/// How a binding reads in the palette and in help.
pub fn name(keys: &[Key]) -> String {
    let names: Vec<String> = (keys.iter())
        .map(|key| match key.code {
            Code::Char(' ') => "space".into(),
            Code::Char(ch) if !key.control && !key.alt => ch.to_string(),
            _ => key.name(),
        })
        .collect();

    names.join(" ")
}

/// What a key came to.
#[derive(Clone, Copy)]
pub enum Press {
    /// A command, `count` times when the person said how many.
    Run {
        command: &'static Command,
        count: Option<u32>,
    },
    /// A sequence or a count has begun: nothing yet.
    More,
    /// No binding. In the draft this key is text; elsewhere it is nothing.
    Miss,
}

/// What was pressed of a sequence that is not complete yet.
#[derive(Default)]
pub struct Pending {
    keys: Vec<Key>,
    count: Option<u32>,
}

impl Pending {
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.count.is_none()
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

pub struct Keymap {
    bound: BTreeMap<(Focus, Vec<Key>), &'static Command>,
}

/// Why a keymap cannot be built.
#[derive(Debug, PartialEq, Eq)]
pub enum Fault {
    /// The binding does not read as keys.
    Unreadable(String),
    /// The command named is not in the table.
    Unknown(String),
    /// One sequence would begin or be another in the same focus, so the
    /// second could never run.
    Shadows(String, String),
    /// A bare character bound in the draft could not be typed any more.
    Untypable(String),
}

impl From<Fault> for Error {
    fn from(fault: Fault) -> Self {
        match fault {
            Fault::Unreadable(binding) => {
                Error::new("InvalidKey").with(Fact::Detail("binding", binding))
            }
            Fault::Unknown(command) => {
                Error::new("UnknownCommand").with(Fact::Detail("command", command))
            }
            Fault::Shadows(before, after) => Error::new("ShadowedKey")
                .with(Fact::Detail("binding", format!("{before} then {after}"))),
            Fault::Untypable(binding) => {
                Error::new("UntypableKey").with(Fact::Detail("binding", binding))
            }
        }
    }
}

/// Whether a key is a bare character, which the draft must keep for typing.
fn typed(key: &Key) -> bool {
    matches!(key.code, Code::Char(_)) && !key.control && !key.alt
}

impl Keymap {
    /// The keys of the command table.
    pub fn new() -> Result<Self, Fault> {
        let mut bound = BTreeMap::new();

        for command in COMMANDS {
            for (focus, binding) in command.keys {
                let keys = parse(binding).ok_or_else(|| Fault::Unreadable((*binding).into()))?;

                if *focus == Focus::Composer && keys.first().is_some_and(typed) {
                    return Err(Fault::Untypable((*binding).into()));
                }

                if bound.insert((*focus, keys), command).is_some() {
                    return Err(Fault::Shadows((*binding).into(), (*binding).into()));
                }
            }
        }

        let map = Self { bound };
        map.check()?;
        Ok(map)
    }

    /// The command table's keys, with `overrides` naming a key sequence for
    /// a command. A sequence is bound in every focus, replacing what it
    /// reached there: a bare character would leave the draft untypable, and
    /// is refused. The whole map is checked as the table's is.
    pub fn with_overrides(overrides: &BTreeMap<String, String>) -> lh_core::error::Result<Self> {
        let mut map = Self::new()?;

        for (binding, name) in overrides {
            let command = (COMMANDS.iter())
                .find(|command| !command.name.is_empty() && command.name == name.as_str())
                .ok_or_else(|| Fault::Unknown(name.clone()))?;
            let keys = parse(binding).ok_or_else(|| Fault::Unreadable(binding.clone()))?;

            if keys.first().is_some_and(typed) {
                return Err(Fault::Untypable(binding.clone()).into());
            }

            for focus in [
                Focus::Composer,
                Focus::History,
                Focus::Menu,
                Focus::Question,
            ] {
                map.bound.insert((focus, keys.clone()), command);
            }
        }

        map.check()?;
        Ok(map)
    }

    /// No sequence begins another in its focus.
    fn check(&self) -> Result<(), Fault> {
        let mut before: Option<&(Focus, Vec<Key>)> = None;

        // In order, a sequence stands right before the ones it begins.
        for at in self.bound.keys() {
            if let Some(before) = before
                && before.0 == at.0
                && at.1.starts_with(&before.1)
            {
                return Err(Fault::Shadows(name(&before.1), name(&at.1)));
            }
            before = Some(at);
        }
        Ok(())
    }

    /// Takes a key pressed in `focus`.
    pub fn press(&self, pending: &mut Pending, focus: Focus, key: Key) -> Press {
        let key = key.for_binding();

        // A count comes before a sequence, and only where letters are
        // commands. A zero continues one and never begins it.
        let digit = match key.code {
            Code::Char(ch) if !key.control && !key.alt => ch.to_digit(10),
            _ => None,
        };
        if let Some(digit) = digit
            && focus == Focus::History
            && pending.keys.is_empty()
            && (digit != 0 || pending.count.is_some())
        {
            let count = pending.count.unwrap_or(0);
            pending.count = Some(count.saturating_mul(10).saturating_add(digit));
            return Press::More;
        }

        pending.keys.push(key);
        let at = (focus, std::mem::take(&mut pending.keys));

        if let Some(command) = self.bound.get(&at) {
            let count = pending.count.take();
            return Press::Run { command, count };
        }

        let begins = |bound: &(Focus, Vec<Key>)| bound.0 == focus && bound.1.starts_with(&at.1);
        if self
            .bound
            .range(&at..)
            .next()
            .is_some_and(|(bound, _)| begins(bound))
        {
            pending.keys = at.1;
            return Press::More;
        }

        pending.clear();
        Press::Miss
    }

    /// The keys that reach `command` from `focus`, as the palette shows
    /// them.
    pub fn keys(&self, command: &Command, focus: Focus) -> Vec<String> {
        (self.bound.iter())
            .filter(|((at, _), bound)| *at == focus && std::ptr::eq(**bound, command))
            .map(|((_, keys), _)| name(keys))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::Action;

    fn overrides(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        (pairs.iter())
            .map(|(binding, command)| ((*binding).into(), (*command).into()))
            .collect()
    }

    fn alt(ch: char) -> Key {
        Key {
            alt: true,
            ..Key::new(Code::Char(ch))
        }
    }

    fn ran(map: &Keymap, focus: Focus, key: Key) -> Option<Action> {
        let mut pending = Pending::default();

        match map.press(&mut pending, focus, key) {
            Press::Run { command, .. } => Some(command.action),
            Press::More | Press::Miss => None,
        }
    }

    #[test]
    fn an_override_reaches_the_command_and_keeps_its_other_keys() {
        let map = Keymap::with_overrides(&overrides(&[("alt+x", "stop")])).unwrap();

        assert_eq!(ran(&map, Focus::Composer, alt('x')), Some(Action::Stop));
        assert_eq!(
            ran(&map, Focus::Composer, Key::control('c')),
            Some(Action::Stop)
        );

        let stop = (COMMANDS.iter())
            .find(|command| command.name == "stop")
            .unwrap();
        assert!(
            map.keys(stop, Focus::Composer)
                .contains(&"alt+x".to_owned())
        );
    }

    #[test]
    fn an_unknown_command_is_refused() {
        let error = match Keymap::with_overrides(&overrides(&[("alt+x", "no such command")])) {
            Ok(_) => panic!("an unknown command was taken"),
            Err(error) => error,
        };

        assert_eq!(error.name(), "UnknownCommand");
    }

    #[test]
    fn an_unreadable_sequence_is_refused() {
        let error = match Keymap::with_overrides(&overrides(&[("hyper+x", "stop")])) {
            Ok(_) => panic!("an unreadable sequence was taken"),
            Err(error) => error,
        };

        assert_eq!(error.name(), "InvalidKey");
    }

    #[test]
    fn a_sequence_that_shadows_another_is_refused() {
        let error = match Keymap::with_overrides(&overrides(&[
            ("alt+g", "rewind"),
            ("alt+g alt+g", "stop"),
        ])) {
            Ok(_) => panic!("a shadowed sequence was taken"),
            Err(error) => error,
        };

        assert_eq!(error.name(), "ShadowedKey");
        assert!(
            error.report(false).contains("alt+g then alt+g alt+g"),
            "{}",
            error.report(false)
        );
    }

    #[test]
    fn a_bare_character_in_the_draft_is_refused() {
        let error = match Keymap::with_overrides(&overrides(&[("x", "stop")])) {
            Ok(_) => panic!("a bare character was taken"),
            Err(error) => error,
        };

        assert_eq!(error.name(), "UntypableKey");
    }

    #[test]
    fn valid_chord_and_modifier_overrides_are_accepted() {
        assert_eq!(
            parse("ctrl+x s"),
            Some(vec![Key::control('x'), Key::new(Code::Char('s'))])
        );

        let map = Keymap::with_overrides(&overrides(&[
            ("ctrl+b s", "stop"),
            ("alt+g g", "rewind"),
            ("alt+space", "help"),
            ("alt+S", "sessions"),
        ]))
        .unwrap();

        let mut pending = Pending::default();
        assert!(matches!(
            map.press(&mut pending, Focus::Composer, Key::control('b')),
            Press::More
        ));
        assert!(matches!(
            map.press(&mut pending, Focus::Composer, Key::new(Code::Char('s'))),
            Press::Run { command, .. } if command.action == Action::Stop
        ));
        assert!(matches!(
            map.press(&mut pending, Focus::Composer, alt('g')),
            Press::More
        ));
        assert!(matches!(
            map.press(&mut pending, Focus::Composer, Key::new(Code::Char('g'))),
            Press::Run { command, .. } if command.action == Action::Rewind
        ));
        assert_eq!(ran(&map, Focus::Composer, alt(' ')), Some(Action::Help));
        assert_eq!(ran(&map, Focus::Composer, alt('S')), Some(Action::Sessions));
    }

    #[test]
    fn untypable_legacy_control_aliases_are_refused() {
        let refused = [
            "ctrl+i",
            "ctrl+m",
            "ctrl+h",
            "ctrl+[",
            "ctrl+esc",
            "ctrl+enter",
            "ctrl+tab",
            "ctrl+backspace",
            "ctrl+x ctrl+i",
            "ctrl+I",
            "ctrl+M",
            "ctrl+H",
            "ctrl+alt+i",
            "ctrl+shift+i",
        ];

        for binding in refused {
            assert_eq!(parse(binding), None, "{binding:?}");
            let error = match Keymap::with_overrides(&overrides(&[(binding, "stop")])) {
                Ok(_) => panic!("{binding:?} was accepted"),
                Err(error) => error,
            };

            assert_eq!(error.name(), "InvalidKey", "{binding:?}");
        }

        // Ctrl-J is distinct from Enter in the decoder and remains bindable.
        let map = Keymap::with_overrides(&overrides(&[("ctrl+j", "stop")])).unwrap();
        assert_eq!(
            ran(&map, Focus::Composer, Key::control('j')),
            Some(Action::Stop)
        );
    }
}
