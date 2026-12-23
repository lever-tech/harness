//! From keys to commands.
//!
//! A binding is a sequence of keys in one focus: `ctrl+p`, or `ctrl+b s`
//! for one a config file chose. The keymap is built from the command table
//! and what a file bound differently. A surface sends every key here and
//! acts on the answer.
//!
//! In the draft a key that is no binding is text, so only chords and named
//! keys are bound there.
use crate::composer;
use lh_core::error::{Error, Fact};
use lh_front::keys::{Code, Key};
use lh_view::command::{COMMANDS, Command, Focus};
use std::collections::BTreeMap;

/// Legacy terminals send Ctrl-I, Ctrl-H and Ctrl-[ as Tab, Backspace and Esc,
/// and cannot distinguish Ctrl on Esc, Enter, Tab or Backspace. Ctrl-M is not
/// here: a terminal that speaks the kitty keyboard protocol reports it apart
/// from Enter, and one that does not sends Enter.
pub(crate) fn legacy_control_alias(key: &Key) -> bool {
    key.control
        && matches!(
            key.code,
            Code::Char('i' | 'I' | 'M' | 'h' | 'H' | '[')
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
    /// The command it is bound to.
    Run { command: &'static Command },
    /// A sequence has begun: nothing yet.
    More,
    /// No binding. In the draft this key is text; elsewhere it is nothing.
    Miss,
}

/// How long the keys of a sequence that is not complete wait for the key
/// that completes it.
pub const PENDING_MS: u64 = 1_500;

/// What was pressed of a sequence that is not complete yet, and until when
/// the next key is part of it.
#[derive(Default)]
pub struct Pending {
    keys: Vec<Key>,
    /// When the keys so far stop waiting for the next one.
    until: u64,
}

impl Pending {
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Whether the keys so far have waited too long for the next one.
    pub fn due(&self, now_ms: u64) -> bool {
        !self.is_empty() && now_ms >= self.until
    }

    /// When the keys so far stop waiting for the next one, where any wait.
    pub fn until(&self) -> Option<u64> {
        (!self.is_empty()).then_some(self.until)
    }

    /// The keys so far as a binding reads them: nothing where none was
    /// pressed.
    pub fn said(&self) -> String {
        name(&self.keys)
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
    /// A key the draft answers itself bound to a command: the editor would
    /// stop answering it.
    Handled(String),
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
            Fault::Handled(binding) => {
                Error::new("HandledKey").with(Fact::Detail("binding", binding))
            }
        }
    }
}

/// Whether a key is a bare character, which the draft must keep for typing.
fn typed(key: &Key) -> bool {
    matches!(key.code, Code::Char(_)) && !key.control && !key.alt
}

/// Why the draft keeps the first key of `keys` to itself: it is the draft's
/// own text, or a key its editor answers, which a binding would take from it.
/// The composer's own list says which, so that a key it starts answering is
/// no binding without a second place to remember it.
fn kept(keys: &[Key], binding: &str) -> Result<(), Fault> {
    match keys.first() {
        Some(key) if typed(key) => Err(Fault::Untypable(binding.into())),
        Some(key) if composer::chord(key).is_some() => Err(Fault::Handled(binding.into())),
        _ => Ok(()),
    }
}

impl Keymap {
    /// The keys of the command table.
    pub fn new() -> Result<Self, Fault> {
        let mut bound = BTreeMap::new();

        for command in COMMANDS {
            for (focus, binding) in command.keys {
                let keys = parse(binding).ok_or_else(|| Fault::Unreadable((*binding).into()))?;

                if *focus == Focus::Composer {
                    kept(&keys, binding)?;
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
    /// a command, or no command at all: an empty name unbinds the sequence.
    /// A sequence is bound or unbound in every focus, replacing what it
    /// reached there; a bare character or a chord of the draft would leave it
    /// untypable or unmoved, and is refused. The whole map is checked as the
    /// table's is.
    pub fn with_overrides(overrides: &BTreeMap<String, String>) -> lh_core::error::Result<Self> {
        let mut map = Self::new()?;

        for (binding, name) in overrides {
            let keys = parse(binding).ok_or_else(|| Fault::Unreadable(binding.clone()))?;

            // A sequence is taken in every focus, the draft's among them.
            kept(&keys, binding)?;

            let command = match name.is_empty() {
                true => None,
                false => Some(
                    (COMMANDS.iter())
                        .find(|command| !command.name.is_empty() && command.name == name.as_str())
                        .ok_or_else(|| Fault::Unknown(name.clone()))?,
                ),
            };

            for focus in [Focus::Composer, Focus::Menu, Focus::Question] {
                match command {
                    Some(command) => {
                        map.bound.insert((focus, keys.clone()), command);
                    }
                    None => {
                        map.bound.remove(&(focus, keys.clone()));
                    }
                }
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

    /// Takes a key pressed in `focus` at `now_ms`. A sequence its next key
    /// completes, and one that goes nowhere, are spent; one that goes on
    /// waits `PENDING_MS` for the key that completes it.
    pub fn press(&self, pending: &mut Pending, focus: Focus, key: Key, now_ms: u64) -> Press {
        // Keys that waited too long are no part of what this key begins.
        if pending.due(now_ms) {
            pending.clear();
        }

        let key = key.for_binding();

        pending.keys.push(key);
        let at = (focus, std::mem::take(&mut pending.keys));

        if let Some(command) = self.bound.get(&at) {
            return Press::Run { command };
        }

        let begins = |bound: &(Focus, Vec<Key>)| bound.0 == focus && bound.1.starts_with(&at.1);
        if self
            .bound
            .range(&at..)
            .next()
            .is_some_and(|(bound, _)| begins(bound))
        {
            pending.keys = at.1;
            pending.until = now_ms.saturating_add(PENDING_MS);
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
    use lh_view::command::Action;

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

        match map.press(&mut pending, focus, key, 0) {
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
            ("ctrl+x", "timeline"),
            ("ctrl+x ctrl+x", "stop"),
        ])) {
            Ok(_) => panic!("a shadowed sequence was taken"),
            Err(error) => error,
        };

        assert_eq!(error.name(), "ShadowedKey");
        assert!(
            error.report(false).contains("ctrl+x then ctrl+x ctrl+x"),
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
            ("alt+x s", "stop"),
            ("alt+g g", "timeline"),
            ("alt+space", "help"),
            ("alt+S", "sessions"),
        ]))
        .unwrap();

        let mut pending = Pending::default();
        assert!(matches!(
            map.press(&mut pending, Focus::Composer, alt('x'), 0),
            Press::More
        ));
        assert!(matches!(
            map.press(&mut pending, Focus::Composer, Key::new(Code::Char('s')), 0),
            Press::Run { command, .. } if command.action == Action::Stop
        ));
        assert!(matches!(
            map.press(&mut pending, Focus::Composer, alt('g'), 0),
            Press::More
        ));
        assert!(matches!(
            map.press(&mut pending, Focus::Composer, Key::new(Code::Char('g')), 0),
            Press::Run { command, .. } if command.action == Action::Timeline
        ));
        assert_eq!(ran(&map, Focus::Composer, alt(' ')), Some(Action::Help));
        assert_eq!(ran(&map, Focus::Composer, alt('S')), Some(Action::Sessions));
    }

    #[test]
    fn untypable_legacy_control_aliases_are_refused() {
        let refused = [
            "ctrl+i",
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

        // Ctrl-J is distinct from Enter in the decoder, and is the draft's
        // own: it breaks the line there, and a binding may not take it.
        assert!(parse("ctrl+j").is_some());
        let error = match Keymap::with_overrides(&overrides(&[("ctrl+j", "stop")])) {
            Ok(_) => panic!("a chord of the draft was taken"),
            Err(error) => error,
        };

        assert_eq!(error.name(), "HandledKey");
    }

    #[test]
    fn a_chord_of_the_draft_is_refused_where_the_draft_answers_it() {
        for binding in [
            "alt+b",
            "alt+f",
            "alt+d",
            "alt+backspace",
            "alt+enter",
            "alt+left",
            "alt+right",
            "ctrl+a",
            "ctrl+e",
            "ctrl+k",
            "ctrl+w",
            "ctrl+y",
            "ctrl+z",
            "ctrl+_",
            "ctrl+n",
            "ctrl+j",
            "ctrl+left",
            "ctrl+right",
        ] {
            let error = match Keymap::with_overrides(&overrides(&[(binding, "stop")])) {
                Ok(_) => panic!("{binding:?} was taken"),
                Err(error) => error,
            };

            assert_eq!(error.name(), "HandledKey", "{binding:?}");
        }

        // A chord the draft does not answer is a binding as any other, and
        // so is the second key of a sequence.
        for binding in ["alt+x", "ctrl+x", "alt+g ctrl+k"] {
            assert!(
                Keymap::with_overrides(&overrides(&[(binding, "stop")])).is_ok(),
                "{binding:?}"
            );
        }
    }

    #[test]
    fn a_named_key_of_the_draft_is_refused_where_the_draft_answers_it() {
        // The composer's own list answers these without a modifier, and a
        // binding would leave a person unable to move or erase.
        for binding in [
            "backspace",
            "delete",
            "left",
            "right",
            "up",
            "down",
            "home",
            "end",
        ] {
            let error = match Keymap::with_overrides(&overrides(&[(binding, "stop")])) {
                Ok(_) => panic!("{binding:?} was taken"),
                Err(error) => error,
            };

            assert_eq!(error.name(), "HandledKey", "{binding:?}");
        }

        // Enter and Tab are not on that list: the table rules them, and a
        // file may give them to another command.
        for binding in ["enter", "tab", "shift+enter", "pageup", "pagedown", "esc"] {
            assert!(
                Keymap::with_overrides(&overrides(&[(binding, "stop")])).is_ok(),
                "{binding:?}"
            );
        }
    }
}
