//! From keys to commands.
//!
//! A binding is a sequence of keys in one focus: `ctrl+p`, `g g`, `z M`.
//! The keymap is built from the command table and whatever the person bound
//! differently, and is the only place a key gets its meaning: a surface
//! sends every key here and acts on the answer.
//!
//! In the history a count may come first (`5 j`). In the draft a key that
//! is no binding is text, so only chords and named keys are bound there.
use crate::command::{COMMANDS, Command, Focus};
use lh_front::keys::{Code, Key};
use std::collections::BTreeMap;

/// The keys of a binding written as `ctrl+p`, `g g` or `shift+enter`: keys
/// apart by spaces, modifiers joined by `+`, a character as itself.
pub fn parse(binding: &str) -> Option<Vec<Key>> {
    let keys: Option<Vec<Key>> = binding.split(' ').map(key).collect();

    keys.filter(|keys| !keys.is_empty())
}

fn key(text: &str) -> Option<Key> {
    // A lone `+` is the character.
    let (modifiers, name) = match text.rsplit_once('+') {
        Some((modifiers, name)) if !name.is_empty() => (modifiers, name),
        _ => ("", text),
    };

    let code = match name {
        "esc" => Code::Esc,
        "enter" => Code::Enter,
        "tab" => Code::Tab,
        "space" => Code::Char(' '),
        "backspace" => Code::Backspace,
        "delete" => Code::Delete,
        "left" => Code::Left,
        "right" => Code::Right,
        "up" => Code::Up,
        "down" => Code::Down,
        "home" => Code::Home,
        "end" => Code::End,
        "pageup" => Code::PageUp,
        "pagedown" => Code::PageDown,
        _ => {
            let mut chars = name.chars();
            let first = chars.next()?;

            match chars.next() {
                None => Code::Char(first),
                Some(_) => return None,
            }
        }
    };

    let mut key = Key::new(code);
    if !modifiers.is_empty() {
        for modifier in modifiers.split('+') {
            match modifier {
                "ctrl" => key.control = true,
                "alt" => key.alt = true,
                "shift" => key.shift = true,
                _ => return None,
            }
        }
    }

    Some(key.for_binding())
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
    /// One sequence would begin or be another in the same focus, so the
    /// second could never run.
    Shadows(String, String),
    /// A bare character bound in the draft could not be typed any more.
    Untypable(String),
}

impl Keymap {
    /// The keys of the command table.
    pub fn new() -> Result<Self, Fault> {
        let mut bound = BTreeMap::new();

        for command in COMMANDS {
            for (focus, binding) in command.keys {
                let keys = parse(binding).ok_or_else(|| Fault::Unreadable((*binding).into()))?;

                let typed =
                    |key: &Key| matches!(key.code, Code::Char(_)) && !key.control && !key.alt;
                if *focus == Focus::Composer && keys.first().is_some_and(typed) {
                    return Err(Fault::Untypable((*binding).into()));
                }

                bound.insert((*focus, keys), command);
            }
        }

        let map = Self { bound };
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
