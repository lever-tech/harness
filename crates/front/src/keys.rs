//! Keys as the terminal decodes them and the view displays them.
use lh_core::error::{Error, Fact, Result};
use serde::{Deserialize, Serialize};

/// A pointer report that the shared view can use without knowing its surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mouse {
    pub kind: MouseKind,
    /// The cell's column, counted from zero.
    pub column: u16,
    /// The cell's row, counted from zero.
    pub row: u16,
}

/// What a mouse report says happened, once the terminal's button number,
/// modifiers and motion bits are read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseKind {
    /// The primary button went down.
    Press,
    /// The primary button is held and the pointer moved.
    Drag,
    /// The primary button came up.
    Release,
    WheelUp,
    WheelDown,
}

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
    /// The terminal reported a key still held down rather than a fresh press;
    /// one that reports no event types sends presses only, and never sets it.
    #[serde(default)]
    pub repeat: bool,
}
impl Key {
    pub const fn new(code: Code) -> Self {
        Self {
            code,
            shift: false,
            alt: false,
            control: false,
            repeat: false,
        }
    }
    pub const fn control(ch: char) -> Self {
        Self {
            control: true,
            ..Self::new(Code::Char(ch))
        }
    }
    /// A printable character already names the resulting text, whether Shift
    /// or Caps Lock produced it. Bare-character shortcuts use that identity;
    /// Ctrl/Alt and nontext keys retain their distinct modifier bits. A held key
    /// is the key it is: what a binding reads is the press.
    pub fn for_binding(mut self) -> Self {
        if matches!(self.code, Code::Char(_)) && !self.control && !self.alt {
            self.shift = false;
        }
        self.repeat = false;
        self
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
    /// One binding token, including names, a lone `+`, and bare characters.
    pub fn read(text: &str) -> Option<Self> {
        let (modifiers, name) = if text == "+" {
            ("", text)
        } else {
            text.rsplit_once('+').unwrap_or(("", text))
        };
        let mut key = Self::new(Code::Other);
        if !modifiers.is_empty() {
            for modifier in modifiers.split('+') {
                let flag = match modifier {
                    "ctrl" => &mut key.control,
                    "alt" => &mut key.alt,
                    "shift" => &mut key.shift,
                    _ => return None,
                };
                if std::mem::replace(flag, true) {
                    return None;
                }
            }
        }
        key.code = match name {
            "esc" | "escape" => Code::Esc,
            "enter" | "return" => Code::Enter,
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
            "pgup" | "pageup" => Code::PageUp,
            "pgdn" | "pagedown" => Code::PageDown,
            _ => {
                let mut chars = name.chars();
                let ch = chars.next()?;
                if chars.next().is_some() || ch.is_control() || ch.is_whitespace() {
                    return None;
                }
                Code::Char(ch)
            }
        };
        Some(key)
    }

    /// One standalone shortcut that does not take a character from typing.
    /// Ctrl-I and Ctrl-H are Tab and Backspace; Ctrl-M is let through for a
    /// terminal that reports it apart from Enter (the kitty keyboard
    /// protocol), since the client binds it to the model choice.
    pub fn parse(text: &str) -> Result<Self> {
        let invalid = || Error::new("InvalidKey").with(Fact::Detail("key", text.into()));
        let key = Self::read(text).ok_or_else(invalid)?;
        let ok = match key.code {
            Code::Esc => !(key.control || key.alt || key.shift),
            Code::Backspace => !(key.control || key.shift),
            Code::Enter | Code::Tab => !key.control,
            Code::Char(ch) => {
                let typed = key.control || key.alt;
                let distinct =
                    ch == '_' || (ch.is_ascii_lowercase() && !matches!(ch, 'i' | 'h'));
                typed
                    && !key.shift
                    && !ch.is_uppercase()
                    && !ch.is_whitespace()
                    && (!key.control || distinct)
            }
            _ => true,
        };
        if ok { Ok(key) } else { Err(invalid()) }
    }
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
            Code::Other => "other",
        };
        name.push_str(code);
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parsed(text: &str) -> Option<Key> {
        Key::parse(text).ok()
    }

    /// A page sends a pointer event as the name of its kind, so the two ends
    /// agree on `drag` and `release` as they do on `press`.
    #[test]
    fn a_mouse_kind_names_itself_in_a_page_message() {
        use serde::de::value::{Error, StrDeserializer};

        for (kind, name) in [
            (MouseKind::Press, "press"),
            (MouseKind::Drag, "drag"),
            (MouseKind::Release, "release"),
            (MouseKind::WheelUp, "wheel_up"),
            (MouseKind::WheelDown, "wheel_down"),
        ] {
            let read = MouseKind::deserialize(StrDeserializer::<Error>::new(name));

            assert_eq!(read.ok(), Some(kind), "{name}");
        }
    }

    /// A terminal that says a key is held says nothing a binding reads: the
    /// press is the key, and a binding names one.
    #[test]
    fn a_held_key_binds_as_the_press_it_repeats() {
        let held = Key {
            repeat: true,
            ..Key::new(Code::Up)
        };
        assert_eq!(held.for_binding(), Key::new(Code::Up));
        assert!(!Key::read("up").unwrap().repeat);
    }

    #[test]
    fn keys_parse_to_what_the_decoder_sends() {
        assert_eq!(parsed("esc"), Some(Key::new(Code::Esc)));
        assert_eq!(parsed("enter"), Some(Key::new(Code::Enter)));
        assert_eq!(parsed("ctrl+g"), Some(Key::control('g')));
        assert_eq!(parsed("ctrl+j"), Some(Key::control('j')));
        assert_eq!(parsed("ctrl+m"), Some(Key::control('m')));
        assert_eq!(parsed("ctrl+_"), Some(Key::control('_')));
        let mut tab = Key::new(Code::Tab);
        tab.shift = true;
        assert_eq!(parsed("shift+tab"), Some(tab));
        let mut x = Key::new(Code::Char('x'));
        x.alt = true;
        assert_eq!(parsed("alt+x"), Some(x));
        let both = parsed("ctrl+alt+x").map(|key| (key.control, key.alt));
        assert_eq!(both, Some((true, true)));
    }

    #[test]
    fn keys_the_terminal_cannot_send_apart_are_refused() {
        // Ctrl-M is let through: a terminal that speaks the kitty keyboard
        // protocol reports it apart from Enter.
        let refused = "ctrl+i ctrl+h ctrl+[ ctrl+1 ctrl+enter ctrl+tab ctrl+esc alt+esc \
            shift+esc shift+a shift+backspace a A alt+X ctrl+ ctrl++ hyper+a ctrl+ctrl+a nope ctrl+ab";
        for text in refused.split_whitespace().chain([""]) {
            assert_eq!(parsed(text), None, "{text:?}");
        }
    }
}
