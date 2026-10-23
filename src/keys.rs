//! Keys, and what a key does. The terminal's keys as the decoder reads them;
//! how config names them; the actions a key can run, each with a name. A key
//! has an ordered list of actions: the first whose condition holds runs, and
//! a key none applies to keeps its text-editing meaning.
use crate::error::{Error, Fact, Result};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Code {
    Char(char),
    Enter,
    Tab,
    Backspace,
    Delete,
    Esc,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    /// A key the UI has no use for, such as F1 or Page Up.
    Other,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key {
    pub code: Code,
    pub shift: bool,
    pub alt: bool,
    pub control: bool,
}
impl Key {
    pub const fn new(code: Code) -> Self {
        Self {
            code,
            shift: false,
            alt: false,
            control: false,
        }
    }
    pub(crate) const fn control(ch: char) -> Self {
        Self {
            control: true,
            ..Self::new(Code::Char(ch))
        }
    }
    /// The kitty and xterm modifier number: one plus a bit set.
    pub(crate) fn with(mut self, modifiers: u32) -> Self {
        let bits = modifiers.saturating_sub(1);
        self.shift |= bits & 1 != 0;
        self.alt |= bits & 2 != 0;
        self.control |= bits & 4 != 0;
        self
    }
}

impl Key {
    /// A key as config writes it: `esc`, `enter`, `tab`, `up`, `ctrl+g`,
    /// `alt+x`, `shift+tab`. Only what a terminal sends apart is accepted:
    /// Ctrl-I, Ctrl-M, and Ctrl-H are Tab, Enter, and Backspace; a bare letter
    /// would replace typing; a capital arrives as itself.
    pub fn parse(text: &str) -> Result<Self> {
        let invalid = || Error::new("InvalidKey").with(Fact::Detail("key", text.into()));
        let (modifiers, name) = text.rsplit_once('+').unwrap_or(("", text));
        let mut key = Self::new(Code::Other);
        if !modifiers.is_empty() {
            for modifier in modifiers.split('+') {
                let flag = match modifier {
                    "ctrl" => &mut key.control,
                    "alt" => &mut key.alt,
                    "shift" => &mut key.shift,
                    _ => return Err(invalid()),
                };
                if std::mem::replace(flag, true) {
                    return Err(invalid());
                }
            }
        }
        key.code = match name {
            "esc" | "escape" => Code::Esc,
            "enter" | "return" => Code::Enter,
            "tab" => Code::Tab,
            "backspace" => Code::Backspace,
            "delete" => Code::Delete,
            "left" => Code::Left,
            "right" => Code::Right,
            "up" => Code::Up,
            "down" => Code::Down,
            "home" => Code::Home,
            "end" => Code::End,
            _ => {
                let mut chars = name.chars();
                match (chars.next(), chars.next()) {
                    (Some(ch), None) if !ch.is_control() && !ch.is_whitespace() => Code::Char(ch),
                    _ => return Err(invalid()),
                }
            }
        };
        let ok = match key.code {
            Code::Esc => !(key.control || key.alt || key.shift),
            Code::Backspace => !(key.control || key.shift),
            Code::Enter | Code::Tab => !key.control,
            Code::Char(ch) => {
                let typed = key.control || key.alt;
                let letter =
                    key.control && ch.is_ascii_lowercase() && !matches!(ch, 'i' | 'm' | 'h');
                let plain = !key.control && !key.alt;
                typed && !key.shift && !ch.is_uppercase() && (!key.control || letter) && !plain
            }
            _ => true,
        };
        if ok { Ok(key) } else { Err(invalid()) }
    }
}

/// What a key can run. The names are config's, and each is a condition in
/// the state: a list action needs a list open, a turn action needs a turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Bound {
    /// Close the open list.
    ListClose,
    /// Move the list's choice up or down.
    ListUp,
    ListDown,
    /// Put the list's choice in the prompt and send it, or run it.
    ListPick,
    /// Put the list's choice in the prompt without sending it.
    ListFill,
    /// Send or queue the prompt; empty input interrupts and sends queued
    /// prompts immediately. Closes a list.
    PromptSend,
    /// Complete a `/` command or `$` snippet, or list them.
    PromptComplete,
    /// Clear a prompt that has text, so Up brings it back.
    PromptClear,
    /// Exit, on an empty prompt.
    AppQuit,
    /// Cancel the running turn.
    TurnCancel,
    /// Edit the whole conversation in `$VISUAL` or `$EDITOR`.
    EditorOpen,
}

const NAMES: &[(&str, Bound)] = &[
    ("list.close", Bound::ListClose),
    ("list.up", Bound::ListUp),
    ("list.down", Bound::ListDown),
    ("list.pick", Bound::ListPick),
    ("list.fill", Bound::ListFill),
    ("prompt.send", Bound::PromptSend),
    ("prompt.complete", Bound::PromptComplete),
    ("prompt.clear", Bound::PromptClear),
    ("app.quit", Bound::AppQuit),
    ("turn.cancel", Bound::TurnCancel),
    ("editor.open", Bound::EditorOpen),
];

impl Bound {
    pub fn parse(name: &str) -> Result<Self> {
        NAMES
            .iter()
            .find(|(known, _)| *known == name)
            .map(|&(_, bound)| bound)
            .ok_or_else(|| Error::new("UnknownAction").with(Fact::Detail("action", name.into())))
    }
}

/// The built-in bindings: this is the `keys` of the default config, which
/// `config.rs` checks it still matches. Each key's actions, in order.
pub const DEFAULTS: &[(&str, &[&str])] = &[
    (
        "esc",
        &["list.close", "twice:turn.cancel", "twice:prompt.clear"],
    ),
    (
        "ctrl+c",
        &["list.close", "turn.cancel", "prompt.clear", "app.quit"],
    ),
    ("ctrl+d", &["app.quit"]),
    ("ctrl+g", &["editor.open"]),
    ("enter", &["list.pick", "prompt.send"]),
    ("tab", &["list.fill", "prompt.complete"]),
    ("up", &["list.up"]),
    ("down", &["list.down"]),
    ("ctrl+p", &["list.up"]),
    ("ctrl+n", &["list.down"]),
];

/// One action in a key's list. `twice` acts only on a second press of the
/// same key, soon after the first, which did nothing: config writes it as
/// `twice:NAME`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub bound: Bound,
    pub twice: bool,
}

/// Each key's actions, in the order they are tried.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bindings(BTreeMap<Key, Vec<Entry>>);

impl Bindings {
    /// The bindings from a config's `keys`: each key as written, with its
    /// actions. An empty list leaves the key unbound.
    pub fn parse(keys: &BTreeMap<String, Vec<String>>) -> Result<Self> {
        let mut bindings = BTreeMap::new();
        for (text, actions) in keys {
            let key = Key::parse(text).map_err(|error| error.field("keys"))?;
            let actions = (actions.iter())
                .map(|name| {
                    let (twice, name) = match name.strip_prefix("twice:") {
                        Some(name) => (true, name),
                        None => (false, name.as_str()),
                    };
                    let bound = Bound::parse(name).map_err(|error| error.field("keys"))?;
                    Ok(Entry { bound, twice })
                })
                .collect::<Result<Vec<_>>>()?;
            bindings.insert(key, actions);
        }
        Ok(Self(bindings))
    }
    /// The actions for `key`, in the order they are tried.
    pub fn chain(&self, key: Key) -> &[Entry] {
        self.0.get(&key).map_or(&[], Vec::as_slice)
    }
}

impl Default for Bindings {
    fn default() -> Self {
        let keys = DEFAULTS
            .iter()
            .map(|(key, actions)| {
                let actions = actions.iter().map(|name| (*name).to_owned()).collect();
                ((*key).to_owned(), actions)
            })
            .collect();
        Self::parse(&keys).expect("the built-in keys parse")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(text: &str) -> Option<Key> {
        Key::parse(text).ok()
    }

    #[test]
    fn keys_parse_to_what_the_decoder_sends() {
        assert_eq!(parsed("esc"), Some(Key::new(Code::Esc)));
        assert_eq!(parsed("enter"), Some(Key::new(Code::Enter)));
        assert_eq!(parsed("ctrl+g"), Some(Key::control('g')));
        assert_eq!(parsed("ctrl+j"), Some(Key::control('j')));
        assert_eq!(
            parsed("shift+tab"),
            Some(Key {
                shift: true,
                ..Key::new(Code::Tab)
            })
        );
        assert_eq!(
            parsed("alt+x"),
            Some(Key {
                alt: true,
                ..Key::new(Code::Char('x'))
            })
        );
        assert_eq!(
            parsed("ctrl+alt+x").map(|key| (key.control, key.alt)),
            Some((true, true))
        );
    }

    #[test]
    fn keys_the_terminal_cannot_send_apart_are_refused() {
        for text in [
            "ctrl+i",
            "ctrl+m",
            "ctrl+h",
            "ctrl+[",
            "ctrl+1",
            "ctrl+enter",
            "ctrl+tab",
            "ctrl+esc",
            "alt+esc",
            "shift+esc",
            "shift+a",
            "shift+backspace",
            "a",
            "A",
            "alt+X",
            "ctrl+",
            "ctrl++",
            "hyper+a",
            "ctrl+ctrl+a",
            "nope",
            "",
            "ctrl+ab",
        ] {
            assert_eq!(parsed(text), None, "{text:?}");
        }
    }

    #[test]
    fn unknown_action_names_are_refused_by_name() {
        let error = Bound::parse("list.nope").unwrap_err();
        assert_eq!(error.name(), "UnknownAction");
        assert_eq!(Bound::parse("list.close"), Ok(Bound::ListClose));
    }

    #[test]
    fn the_defaults_bind_what_the_ui_always_did() {
        let bindings = Bindings::default();
        let chain = |text| bindings.chain(Key::parse(text).unwrap()).to_vec();
        let once = |bound| Entry {
            bound,
            twice: false,
        };
        let twice = |bound| Entry { bound, twice: true };
        assert_eq!(
            chain("esc"),
            [
                once(Bound::ListClose),
                twice(Bound::TurnCancel),
                twice(Bound::PromptClear)
            ]
        );
        assert_eq!(chain("ctrl+g"), [once(Bound::EditorOpen)]);
        assert_eq!(
            chain("enter"),
            [once(Bound::ListPick), once(Bound::PromptSend)]
        );
        assert!(
            chain("shift+enter").is_empty(),
            "shift+enter has no default binding"
        );
    }

    #[test]
    fn bindings_name_the_key_and_action_that_fail() {
        let keys =
            |key: &str, action: &str| BTreeMap::from([(key.to_owned(), vec![action.to_owned()])]);
        let error = Bindings::parse(&keys("hyper+a", "app.quit")).unwrap_err();
        assert_eq!(error.name(), "InvalidKey");
        let error = Bindings::parse(&keys("esc", "app.nope")).unwrap_err();
        assert_eq!(error.name(), "UnknownAction");
        let empty = BTreeMap::from([("ctrl+g".to_owned(), Vec::new())]);
        let bindings = Bindings::parse(&empty).unwrap();
        assert!(bindings.chain(Key::control('g')).is_empty());
    }
}
