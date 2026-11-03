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
    /// A printable character already names the resulting text, whether Shift
    /// or Caps Lock produced it. Bare-character shortcuts use that identity;
    /// Ctrl/Alt and nontext keys retain their distinct modifier bits.
    pub fn for_binding(mut self) -> Self {
        if matches!(self.code, Code::Char(_)) && !self.control && !self.alt {
            self.shift = false;
        }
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Bound {
    ApprovalAllow,
    ApprovalDeny,
    ApprovalView,
    /// Close the open list.
    ListClose,
    /// Move the list's choice up or down.
    ListUp,
    ListDown,
    /// Put the list's choice in the prompt and send it, or run it.
    ListPick,
    /// Put the list's choice in the prompt without sending it.
    ListFill,
    /// Hide the children of the list's choice, or of its parent; show them.
    ListFold,
    ListUnfold,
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
    ("approval.allow", Bound::ApprovalAllow),
    ("approval.deny", Bound::ApprovalDeny),
    ("approval.view", Bound::ApprovalView),
    ("list.close", Bound::ListClose),
    ("list.up", Bound::ListUp),
    ("list.down", Bound::ListDown),
    ("list.pick", Bound::ListPick),
    ("list.fill", Bound::ListFill),
    ("list.fold", Bound::ListFold),
    ("list.unfold", Bound::ListUnfold),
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
    /// Human wording shared by help on every surface; config names remain stable.
    pub fn description(self) -> &'static str {
        match self {
            Self::ApprovalAllow => "allow this call once",
            Self::ApprovalDeny => "deny this call",
            Self::ApprovalView => "view the complete call",
            Self::ListClose => "close choices",
            Self::ListUp => "previous choice",
            Self::ListDown => "next choice",
            Self::ListPick => "take and run choice",
            Self::ListFill => "fill choice without running",
            Self::ListFold => "fold choice's children",
            Self::ListUnfold => "unfold choice's children",
            Self::PromptSend => "send message or send queued messages now",
            Self::PromptComplete => "complete command or snippet",
            Self::PromptClear => "clear draft (Up restores it)",
            Self::AppQuit => "quit with an empty draft",
            Self::TurnCancel => "cancel running turn",
            Self::EditorOpen => "open conversation editor",
            Self::PaletteOpen => "open command palette",
            Self::ScrollUp => "read older messages",
            Self::ScrollDown => "read newer messages",
            Self::ScrollLatest => "follow latest message",
            Self::InputUp => "show earlier draft rows",
            Self::InputDown => "show later draft rows",
            Self::SessionPrevious => "previous active or unseen session",
            Self::SessionNext => "next active or unseen session",
        }
    }
    /// Compact surface wording shares this action authority with full help.
    pub fn hint(self) -> &'static str {
        match self {
            Self::ApprovalAllow => "runs it once",
            Self::ApprovalDeny => "declines",
            Self::ApprovalView => "shows the whole call",
            Self::TurnCancel => "cancels the turn",
            _ => self.description(),
        }
    }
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
    ("y", &["approval.allow"]),
    ("n", &["approval.deny"]),
    ("v", &["approval.view"]),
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
    // A child session folds under its parent; else they move the cursor.
    ("left", &["list.fold"]),
    ("right", &["list.unfold"]),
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub bound: Bound,
    pub twice: bool,
}

/// Each key's actions, in the order they are tried.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bindings(BTreeMap<Key, Vec<Entry>>);

impl Bindings {
    /// The bindings from a config's `keys`: each key as written, with its
    /// actions. Bare characters accept only approval actions or an empty
    /// chain, so an approval shortcut can also be unbound.
    pub fn parse(keys: &BTreeMap<String, Vec<String>>) -> Result<Self> {
        let mut bindings = BTreeMap::new();
        for (text, actions) in keys {
            let plain = text.chars().next().filter(|_| text.chars().count() == 1);
            let scoped = actions.iter().all(|name| {
                matches!(
                    Bound::parse(name.strip_prefix("twice:").unwrap_or(name)),
                    Ok(Bound::ApprovalAllow | Bound::ApprovalDeny | Bound::ApprovalView)
                )
            });
            let key = if scoped && plain.is_some_and(|ch| !ch.is_control() && !ch.is_whitespace()) {
                Key::new(Code::Char(plain.expect("one character")))
            } else {
                Key::parse(text).map_err(|error| error.field("keys"))?
            };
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
        self.0.get(&key.for_binding()).map_or(&[], Vec::as_slice)
    }
    /// Effective ordered bindings, for UI-safe settings and generated help.
    pub fn entries(&self) -> impl Iterator<Item = (Key, &[Entry])> {
        self.0
            .iter()
            .map(|(key, entries)| (*key, entries.as_slice()))
    }
    /// Unwrapped help from these effective bindings and the action vocabulary.
    /// A surface filters unsupported actions; empty chains produce no help row.
    pub fn help(&self, include: impl Fn(Bound) -> bool) -> impl Iterator<Item = (Key, String)> {
        self.entries().filter_map(move |(key, entries)| {
            let actions = entries
                .iter()
                .filter(|entry| include(entry.bound))
                .map(|entry| {
                    let name = NAMES
                        .iter()
                        .find(|(_, bound)| *bound == entry.bound)
                        .expect("known binding")
                        .0;
                    format!(
                        "{}{name}: {}",
                        if entry.twice { "twice:" } else { "" },
                        entry.bound.description()
                    )
                })
                .collect::<Vec<_>>()
                .join(" → ");
            (!actions.is_empty()).then_some((key, actions))
        })
    }
    pub fn configured(&self) -> BTreeMap<String, Vec<String>> {
        self.entries()
            .map(|(key, entries)| {
                (
                    key.name(),
                    entries
                        .iter()
                        .map(|entry| {
                            let name = NAMES
                                .iter()
                                .find(|(_, bound)| *bound == entry.bound)
                                .expect("known bound")
                                .0;
                            format!("{}{name}", if entry.twice { "twice:" } else { "" })
                        })
                        .collect(),
                )
            })
            .collect()
    }
    /// One configured hint, preferring the shortest chain. Never turn a
    /// conditional/ordered chain into a promise that its later action runs:
    /// show every action and second-press qualifier in that chain. Unbound
    /// actions name no invented fallback key.
    pub fn hint(&self, bound: Bound) -> String {
        self.hint_with(bound, bound.hint(), |_| true).map_or_else(
            || format!("{} (unbound)", bound.description()),
            |(_, text)| text,
        )
    }
    /// Context-specific wording for one action, retaining its complete chain.
    /// Return the selected key too: a surface checks that exact chain against
    /// routing applicability before offering its semantic pointer action.
    /// `include` selects eligible occurrences, never removes surrounding entries.
    pub fn hint_with(
        &self,
        bound: Bound,
        wording: &str,
        include: impl Fn(&Entry) -> bool,
    ) -> Option<(Key, String)> {
        self.entries()
            .filter(|(_, entries)| {
                entries
                    .iter()
                    .any(|entry| entry.bound == bound && include(entry))
            })
            .map(|(key, entries)| {
                let actions = entries
                    .iter()
                    .map(|entry| {
                        format!(
                            "{}{}",
                            if entry.twice { "twice:" } else { "" },
                            if entry.bound == bound {
                                wording
                            } else {
                                entry.bound.hint()
                            }
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(" → ");
                (key, entries.len(), format!("{} {actions}", key.name()))
            })
            .min_by_key(|(_, count, text)| (*count, text.len()))
            .map(|(key, _, text)| (key, text))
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
    use serde_json::{Value, json};

    fn parsed(text: &str) -> Option<Key> {
        Key::parse(text).ok()
    }
    fn key(text: &str) -> Key {
        Key::parse(text).unwrap()
    }
    /// Bindings from a `{key: [action...]}` table.
    fn bind(table: Value) -> Result<Bindings> {
        Bindings::parse(&serde_json::from_value(table).unwrap())
    }
    fn bound(table: Value) -> Bindings {
        bind(table).unwrap()
    }
    fn once(bound: Bound) -> Entry {
        let twice = false;
        Entry { bound, twice }
    }
    const SENDS: &str = "interrupts and sends queued";

    #[test]
    fn keys_parse_to_what_the_decoder_sends() {
        assert_eq!(parsed("esc"), Some(Key::new(Code::Esc)));
        assert_eq!(parsed("enter"), Some(Key::new(Code::Enter)));
        assert_eq!(parsed("ctrl+g"), Some(Key::control('g')));
        assert_eq!(parsed("ctrl+j"), Some(Key::control('j')));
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
        let refused = "ctrl+i ctrl+m ctrl+h ctrl+[ ctrl+1 ctrl+enter ctrl+tab ctrl+esc alt+esc \
            shift+esc shift+a shift+backspace a A alt+X ctrl+ ctrl++ hyper+a ctrl+ctrl+a nope ctrl+ab";
        for text in refused.split_whitespace().chain([""]) {
            assert_eq!(parsed(text), None, "{text:?}");
        }
    }

    #[test]
    fn unknown_action_and_key_names_are_refused_by_name() {
        let error = Bound::parse("list.nope").unwrap_err();
        assert_eq!(error.name(), "UnknownAction");
        assert_eq!(Bound::parse("list.close"), Ok(Bound::ListClose));
        // Bindings name the key and action that fail.
        let error = bind(json!({"hyper+a": ["app.quit"]})).unwrap_err();
        assert_eq!(error.name(), "InvalidKey");
        let error = bind(json!({"esc": ["app.nope"]})).unwrap_err();
        assert_eq!(error.name(), "UnknownAction");
        let empty = bound(json!({"ctrl+g": []}));
        assert!(empty.chain(Key::control('g')).is_empty());
    }

    #[test]
    fn bare_character_bindings_keep_case_not_the_way_the_character_was_typed() {
        let bindings = bound(json!({"A": ["approval.allow"], "!": ["approval.deny"]}));
        for (ch, bound) in [('A', Bound::ApprovalAllow), ('!', Bound::ApprovalDeny)] {
            for shift in [false, true] {
                let mut key = Key::new(Code::Char(ch));
                key.shift = shift;
                assert_eq!(bindings.chain(key), [once(bound)]);
                assert_eq!(key.for_binding(), Key::new(Code::Char(ch)));
                let (mut control, mut alt) = (key, key);
                (control.control, alt.alt) = (true, true);
                for modified in [control, alt] {
                    assert!(bindings.chain(modified).is_empty());
                    assert_eq!(modified.for_binding(), modified);
                }
            }
        }
        assert!(bindings.chain(Key::new(Code::Char('a'))).is_empty());
        let shifted = key("shift+up");
        assert_eq!(shifted.for_binding(), shifted);
    }

    #[test]
    fn approval_hints_follow_literal_rebindings_unbinding_and_twice_chains() {
        let bindings = bound(
            json!({"n": ["approval.allow"], "y": ["approval.deny"], "v": [],
            "alt+x": ["twice:approval.view"]}),
        );
        let chain = bound(json!({"a": ["approval.deny", "twice:approval.allow"]}));
        let declines = "a declines → twice:runs it once";
        for (bindings, bound, hint) in [
            (&bindings, Bound::ApprovalAllow, "n runs it once"),
            (&bindings, Bound::ApprovalDeny, "y declines"),
            (
                &bindings,
                Bound::ApprovalView,
                "alt+x twice:shows the whole call",
            ),
            (
                &bindings,
                Bound::TurnCancel,
                "cancel running turn (unbound)",
            ),
            (&chain, Bound::ApprovalAllow, declines),
            (&chain, Bound::ApprovalDeny, declines),
            (
                &chain,
                Bound::ApprovalView,
                "view the complete call (unbound)",
            ),
            (
                &Bindings::default(),
                Bound::TurnCancel,
                "esc close choices → twice:cancels the turn → twice:clear draft (Up restores it)",
            ),
        ] {
            assert_eq!(bindings.hint(bound), hint, "{bound:?}");
        }
    }

    #[test]
    fn contextual_queue_hints_retain_the_selected_key_and_every_chain_qualifier() {
        let all = |bindings: &Bindings| bindings.hint_with(Bound::PromptSend, SENDS, |_| true);
        let shown = |key: &str, label: &str| Some((self::key(key), format!("{key} {label}")));
        let picks = "take and run choice → interrupts and sends queued";
        assert_eq!(all(&Bindings::default()), shown("enter", picks));
        for (actions, label) in [
            (
                json!(["turn.cancel", "prompt.send"]),
                "cancels the turn → interrupts and sends queued",
            ),
            (
                json!(["twice:prompt.send"]),
                "twice:interrupts and sends queued",
            ),
            (
                json!(["prompt.send", "twice:turn.cancel"]),
                "interrupts and sends queued → twice:cancels the turn",
            ),
        ] {
            assert_eq!(
                all(&bound(json!({ "enter": actions }))),
                shown("enter", label)
            );
        }
        let qualified = bound(json!({"enter": ["twice:prompt.send"],
            "alt+s": ["editor.open", "prompt.send"]}));
        let hint = qualified.hint_with(Bound::PromptSend, SENDS, |entry| !entry.twice);
        let label = "open conversation editor → interrupts and sends queued";
        assert_eq!(hint, shown("alt+s", label));
        assert_eq!(all(&bound(json!({"enter": []}))), None);
        let keys =
            bound(json!({"enter": ["turn.cancel", "prompt.send"], "alt+s": ["prompt.send"]}));
        assert_eq!(all(&keys), shown("alt+s", SENDS));
    }

    #[test]
    fn default_help_includes_approval_keys_and_ordered_actions() {
        let rows: BTreeMap<_, _> = Bindings::default()
            .help(|_| true)
            .map(|(key, actions)| (key.name(), actions))
            .collect();
        for (key, actions) in [
            ("y", "approval.allow: allow this call once"),
            ("n", "approval.deny: deny this call"),
            ("v", "approval.view: view the complete call"),
            (
                "esc",
                "list.close: close choices → twice:turn.cancel: cancel running turn → twice:prompt.clear: clear draft (Up restores it)",
            ),
        ] {
            assert_eq!(rows.get(key).map(String::as_str), Some(actions), "{key}");
        }
    }

    #[test]
    fn help_follows_rebinding_unbinding_and_surface_capabilities() {
        let bindings = bound(
            json!({"a": ["approval.allow"], "y": [], "ctrl+g": ["editor.open"],
            "ctrl+x": ["editor.open", "twice:prompt.clear"]}),
        );
        let rows: BTreeMap<_, _> = bindings
            .help(|bound| bound != Bound::EditorOpen)
            .map(|(key, actions)| (key.name(), actions))
            .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows["a"], "approval.allow: allow this call once");
        let clears = "twice:prompt.clear: clear draft (Up restores it)";
        assert_eq!(rows["ctrl+x"], clears);
        assert!(bindings.chain(Key::new(Code::Char('y'))).is_empty());
        assert!(!rows.contains_key("ctrl+g"));
        assert!(!rows.contains_key("y"));
        for actions in [
            json!(["prompt.send"]),
            json!(["approval.allow", "prompt.send"]),
        ] {
            assert!(bind(json!({ "a": actions })).is_err());
        }
    }

    #[test]
    fn the_defaults_bind_what_the_ui_always_did() {
        let bindings = Bindings::default();
        let chain = |text| bindings.chain(key(text)).to_vec();
        let twice = |bound| Entry { bound, twice: true };
        let esc = [
            once(Bound::ListClose),
            twice(Bound::TurnCancel),
            twice(Bound::PromptClear),
        ];
        let why = "Esc closes, cancels, and clears; the way back is its own key";
        assert_eq!(chain("esc"), esc, "{why}");
        for (key, bound) in [
            ("pgup", Bound::ScrollUp),
            ("pgdn", Bound::ScrollDown),
            ("shift+up", Bound::ScrollUp),
            ("shift+down", Bound::ScrollDown),
        ] {
            assert_eq!(chain(key), [once(bound)], "{key}");
        }
        // The wheel scrolls, and no binding names it.
        let latest = bindings.first(Bound::ScrollLatest).map(|key| key.name());
        assert_eq!(latest, Some("ctrl+down".into()));
        assert_eq!(chain("ctrl+g"), [once(Bound::EditorOpen)]);
        let enter = [once(Bound::ListPick), once(Bound::PromptSend)];
        assert_eq!(chain("enter"), enter);
        let none = chain("shift+enter").is_empty();
        assert!(none, "shift+enter has no default binding");
    }
}
