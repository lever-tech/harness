//! Keys, and what a key does. The terminal's keys as the decoder reads them;
//! how config names them; the actions a key can run, each with a name. A key
//! has an ordered list of actions: the first whose condition holds runs, and
//! a key none applies to keeps its text-editing meaning.
use crate::error::{Error, Fact, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A page sends a key as the terminal decodes it, so the two agree on one
/// vocabulary: `{"code":"enter"}`, or `{"code":{"char":"y"}}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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
    PageUp,
    PageDown,
    /// The wheel: not a key of the keyboard, and no binding names it.
    WheelUp,
    WheelDown,
    /// The primary mouse button, pressed on a cell: no binding names it.
    Click,
    /// The primary button, moved with a cell under it.
    Drag,
    /// The primary button, let go of, on a cell.
    Release,
    /// A key the UI has no use for, such as F1.
    Other,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Key {
    pub code: Code,
    #[serde(default)]
    pub shift: bool,
    #[serde(default)]
    pub alt: bool,
    #[serde(default)]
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
    pub const fn control(ch: char) -> Self {
        Self {
            control: true,
            ..Self::new(Code::Char(ch))
        }
    }
    /// The kitty and xterm modifier number: one plus a bit set.
    pub fn with(mut self, modifiers: u32) -> Self {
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
            "pgup" | "pageup" => Code::PageUp,
            "pgdn" | "pagedown" => Code::PageDown,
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
    /// The key as config writes it, for a hint on screen.
    pub fn name(&self) -> String {
        let mut name = String::new();
        for (prefix, set) in [
            ("ctrl+", self.control),
            ("alt+", self.alt),
            ("shift+", self.shift),
        ] {
            if set {
                name.push_str(prefix);
            }
        }
        let code = match self.code {
            Code::Char(ch) => return format!("{name}{ch}"),
            Code::Enter => "enter",
            Code::Tab => "tab",
            Code::Backspace => "backspace",
            Code::Delete => "delete",
            Code::Esc => "esc",
            Code::Left => "left",
            Code::Right => "right",
            Code::Up => "up",
            Code::Down => "down",
            Code::Home => "home",
            Code::End => "end",
            Code::PageUp => "pgup",
            Code::PageDown => "pgdn",
            Code::WheelUp => "wheel up",
            Code::WheelDown => "wheel down",
            Code::Click => "click",
            Code::Drag => "drag",
            Code::Release => "release",
            Code::Other => "other",
        };
        name.push_str(code);
        name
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
    /// Open every command over the prompt, filling it and never sending it.
    PaletteOpen,
    /// Read the transcript further back, or nearer the newest row.
    ScrollUp,
    ScrollDown,
    /// Back to the newest row, from a scroll.
    ScrollLatest,
    /// Read the prompt's rows the window hides, older or newer.
    InputUp,
    InputDown,
    /// The session before or after this one among those that run or finished
    /// unseen.
    SessionPrevious,
    SessionNext,
}

/// Every action, by the name a config writes. `lh config help` lists them.
pub const NAMES: &[(&str, Bound)] = &[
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
    ("palette.open", Bound::PaletteOpen),
    ("scroll.up", Bound::ScrollUp),
    ("scroll.down", Bound::ScrollDown),
    ("scroll.latest", Bound::ScrollLatest),
    ("input.up", Bound::InputUp),
    ("input.down", Bound::InputDown),
    ("session.previous", Bound::SessionPrevious),
    ("session.next", Bound::SessionNext),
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
    ("ctrl+p", &["list.up", "palette.open"]),
    ("ctrl+n", &["list.down"]),
    ("pgup", &["scroll.up"]),
    ("pgdn", &["scroll.down"]),
    ("shift+up", &["scroll.up"]),
    ("shift+down", &["scroll.down"]),
    // Back to the newest row, off Esc, which closes and cancels.
    ("ctrl+down", &["scroll.latest"]),
    // The prompt's hidden rows, off Up and Down, which move the cursor.
    ("alt+up", &["input.up"]),
    ("alt+down", &["input.down"]),
    // The sessions that run, or finished unseen, one press apart.
    ("ctrl+left", &["session.previous"]),
    ("ctrl+right", &["session.next"]),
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
    /// The first key bound to `bound`, for a hint on screen.
    pub fn first(&self, bound: Bound) -> Option<Key> {
        (self.0.iter())
            .find(|(_, entries)| (entries.iter()).any(|entry| entry.bound == bound && !entry.twice))
            .map(|(key, _)| *key)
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
            ],
            "Esc closes, cancels, and clears; the way back is its own key"
        );
        for (key, bound) in [
            ("pgup", Bound::ScrollUp),
            ("pgdn", Bound::ScrollDown),
            ("shift+up", Bound::ScrollUp),
            ("shift+down", Bound::ScrollDown),
        ] {
            assert_eq!(chain(key), [once(bound)], "{key}");
        }
        // The wheel scrolls, and no binding names it.
        assert_eq!(
            bindings.first(Bound::ScrollLatest).map(|key| key.name()),
            Some("ctrl+down".into())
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
