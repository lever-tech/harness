//! The one configured key router. Hosts supply capabilities and time, never shortcuts.
use crate::{
    machine::snippet_word,
    pick::Kind,
    prompt::INPUT_LIMIT,
    state::Action,
    view::{Scroll, View},
};
use lh_core::{
    command::parse,
    keys::{Bound, Key},
    time::Moment,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Capabilities {
    pub editor: bool,
    pub snippets: bool,
    pub session_step: bool,
    pub quit: bool,
}
impl Capabilities {
    pub(crate) fn command(self, name: &str) -> bool {
        match name {
            "q" => self.quit,
            "profile" | "remove" => self != Self::PAGE,
            _ => true,
        }
    }
    pub(crate) fn binding(self, bound: Bound) -> bool {
        match bound {
            Bound::EditorOpen => self.editor,
            Bound::AppQuit => self.quit,
            Bound::SessionPrevious | Bound::SessionNext => self.session_step,
            _ => true,
        }
    }
    pub const TERMINAL: Self = Self {
        editor: true,
        snippets: true,
        session_step: true,
        quit: true,
    };
    pub const PAGE: Self = Self {
        editor: false,
        snippets: false,
        session_step: false,
        quit: false,
    };
}
const TWICE: u64 = 1000;
impl View {
    pub fn route_key(&mut self, key: Key, now: Moment) -> Action {
        let key = key.for_binding();
        self.now = now;
        self.scroll_request = None;
        self.control_revision = self
            .control_revision
            .checked_add(1)
            .expect("view revision exhausted");
        self.core.message.clear();
        if self.local.confirm.is_some() {
            return self.local.confirm_key(key);
        }
        let armed = self
            .local
            .armed
            .take()
            .is_some_and(|(pressed, at)| pressed == key && now.since(at) <= TWICE);
        let approval = self.local.armed_approval.take();
        let mut waiting_approval = false;
        for entry in self.core.keys.chain(key).to_vec() {
            let consent_armed = !matches!(entry.bound, Bound::ApprovalAllow | Bound::ApprovalDeny)
                || (approval.is_some() && approval == self.presentation());
            if entry.twice && (!armed || !consent_armed) {
                waiting_approval |= matches!(
                    entry.bound,
                    Bound::ApprovalAllow | Bound::ApprovalDeny | Bound::ApprovalView
                ) && self.available(entry.bound);
                continue;
            }
            if let Some(action) = self.route_bound(entry.bound) {
                self.filter_commands();
                return action;
            }
        }
        if waiting_approval {
            // An applicable twice-only approval owns its first press, including
            // printable text. Do not edit the draft or invalidate its paint.
            // Unpainted input is swallowed but cannot arm later consent.
            if self.consent() {
                self.local.armed = Some((key, now));
                self.local.armed_approval = self.presentation();
            } else if self.core.keys.chain(key).iter().any(|entry| {
                entry.twice && entry.bound == Bound::ApprovalView && self.available(entry.bound)
            }) {
                self.local.armed = Some((key, now));
            }
            self.filter_commands();
            return Action::None;
        }
        // Only a successful no-op arms a second press. Edits and history
        // navigation update lists; an ignored key must not reopen one.
        // A textarea owns its visual caret geometry. Native input instead
        // uses the exact wrapped rows drawn by the terminal projection.
        let moved = self.capabilities != Capabilities::PAGE
            && matches!(
                key.code,
                lh_core::keys::Code::Up | lh_core::keys::Code::Down
            )
            && !key.control
            && !key.alt
            && !key.shift
            && self
                .core
                .prompt
                .move_row(self.local.limit(), key.code == lh_core::keys::Code::Down);
        let edited = if moved {
            Ok(true)
        } else {
            self.core.prompt.key(key)
        };
        match edited {
            Ok(false) => self.local.armed = Some((key, now)),
            Ok(true) => {
                self.invalidate_presentation();
                if self.local.pick.is_some() {
                    self.core.refilter(&mut self.local);
                } else {
                    self.core.commands(&mut self.local);
                }
            }
            Err(error) => self.core.fail(&error),
        }
        self.filter_commands();
        Action::None
    }
    pub(crate) fn filter_commands(&mut self) {
        if let Some(pick) = self.local.pick.as_mut() {
            pick.restrict(self.capabilities);
        }
        self.core.refilter(&mut self.local);
    }
    /// Help and discovery use the same static host capabilities as routing.
    pub fn help(&mut self) {
        self.core.help_for(self.capabilities);
    }
    /// Side-effect-free capture query, using the same applicability table as routing.
    pub fn captures(&self, key: Key) -> bool {
        self.core
            .keys
            .chain(key)
            .iter()
            .any(|entry| self.available(entry.bound))
            || [
                Key::control('w'),
                Key::control('u'),
                Key::control('j'),
                Key::new(lh_core::keys::Code::Up),
                Key::new(lh_core::keys::Code::Down),
            ]
            .contains(&key)
    }
    pub(crate) fn captured_keys(&self) -> Vec<Key> {
        let mut keys: Vec<_> = self.core.keys.entries().map(|(key, _)| key).collect();
        keys.extend([
            Key::control('w'),
            Key::control('u'),
            Key::control('j'),
            Key::new(lh_core::keys::Code::Up),
            Key::new(lh_core::keys::Code::Down),
        ]);
        keys.sort_unstable();
        keys.dedup();
        keys.retain(|key| self.captures(*key));
        keys
    }
    fn available(&self, bound: Bound) -> bool {
        let listed = self.local.pick.is_some();
        let typed = !self.core.prompt.text.is_empty();
        match bound {
            Bound::ApprovalAllow | Bound::ApprovalDeny | Bound::ApprovalView => {
                !listed && !typed && self.local.confirm.is_none() && self.core.asking()
            }
            Bound::ListClose | Bound::ListUp | Bound::ListDown | Bound::ListFill => listed,
            Bound::ListFold | Bound::ListUnfold => (self.local.pick.as_ref())
                .is_some_and(|pick| pick.can_fold(bound == Bound::ListUnfold)),
            Bound::ListPick => self
                .local
                .pick
                .as_ref()
                .is_some_and(|p| p.chosen().is_some()),
            Bound::PromptSend => self.connected && !self.editor_conflict,
            Bound::PromptComplete => {
                !listed
                    && ((self.core.prompt.text.starts_with('/')
                        && !self.core.prompt.text.contains('\n'))
                        || (self.capabilities.snippets
                            && snippet_word(&self.core.prompt.text, self.core.prompt.cursor)
                                .is_some()))
            }
            Bound::PromptClear => typed,
            Bound::AppQuit => !typed && self.capabilities.quit,
            Bound::TurnCancel => self.core.activity.is_some(),
            Bound::EditorOpen => self.capabilities.editor,
            Bound::SessionPrevious | Bound::SessionNext => self.capabilities.session_step,
            Bound::ScrollLatest => true,
            Bound::PaletteOpen
            | Bound::ScrollUp
            | Bound::ScrollDown
            | Bound::InputUp
            | Bound::InputDown => true,
        }
    }
    /// A chained hint offers a direct pointer only when its first applicable
    /// entry is an unconditional send. Do not execute routes to discover this;
    /// a preceding applicable twice-entry is not a single-click send promise.
    pub(crate) fn queued_hint_action(&self) -> Option<crate::Act> {
        if self.local.confirm.is_some() {
            return None;
        }
        let (key, _) = self.core.queued_hint(self.local.pick.is_some())?;
        let entry = self
            .core
            .keys
            .chain(key)
            .iter()
            .find(|entry| self.available(entry.bound))?;
        if entry.bound != Bound::PromptSend || entry.twice {
            return None;
        }
        self.run.map(|run| crate::Act::SendNow {
            incarnation: self.incarnation.clone(),
            run,
        })
    }
    /// Semantic controls use the presented target, never synthesize a shortcut.
    pub fn route_answer(
        &mut self,
        run: u64,
        id: u64,
        choice: lh_core::policy::Approval,
        now: Moment,
    ) -> Action {
        if !self.connected
            || self.local.pick.is_some()
            || self.local.confirm.is_some()
            || !self.core.prompt.text.is_empty()
        {
            return Action::None;
        }
        let Some(ask) = self.core.asking.front() else {
            return Action::None;
        };
        if ask.question.run != run || ask.question.id != id {
            return Action::None;
        }
        let bound = match choice {
            lh_core::policy::Approval::AllowOnce => Bound::ApprovalAllow,
            lh_core::policy::Approval::Deny => Bound::ApprovalDeny,
            _ => return Action::None,
        };
        self.now = now;
        self.answer_presented(bound)
    }
    pub(crate) fn route_send(&mut self) -> Action {
        self.local.armed = None;
        self.control_revision += 1;
        self.route_bound(Bound::PromptSend).unwrap_or(Action::None)
    }
    fn route_bound(&mut self, bound: Bound) -> Option<Action> {
        if !self.available(bound) {
            return None;
        }
        let listed = self.local.pick.is_some();
        let typed = !self.core.prompt.text.is_empty();
        let command =
            self.core.prompt.text.starts_with('/') && !self.core.prompt.text.contains('\n');
        let action = match bound {
            Bound::ApprovalAllow | Bound::ApprovalDeny | Bound::ApprovalView
                if !listed && !typed && self.local.confirm.is_none() && self.core.asking() =>
            {
                self.answer_presented(bound)
            }
            Bound::ListClose if listed => {
                self.invalidate_presentation();
                self.core.close_pick(&mut self.local);
                Action::None
            }
            Bound::ListUp | Bound::ListDown if listed => {
                let down = bound == Bound::ListDown;
                if let Some(pick) = self.local.pick.as_mut() {
                    pick.step(down);
                }
                Action::None
            }
            Bound::ListPick
                if self
                    .local
                    .pick
                    .as_ref()
                    .is_some_and(|pick| pick.chosen().is_some()) =>
            {
                self.route_take(true)
            }
            Bound::ListFill if listed => self.route_take(false),
            Bound::ListFold | Bound::ListUnfold => {
                if let Some(pick) = self.local.pick.as_mut() {
                    pick.fold(bound == Bound::ListUnfold);
                }
                Action::None
            }
            Bound::PromptSend => {
                let send_now = !listed
                    && self.core.prompt.text.trim().is_empty()
                    && self.core.queued_len() > 0;
                self.local.pick = None;
                if send_now {
                    Action::SendNow
                } else {
                    self.route_submit()
                }
            }
            Bound::PromptComplete if !listed && command => self.route_complete(),
            Bound::PromptComplete
                if !listed
                    && snippet_word(&self.core.prompt.text, self.core.prompt.cursor).is_some() =>
            {
                self.route_snippet()
            }
            Bound::PromptClear if typed => {
                self.invalidate_presentation();
                self.local.pick = None;
                self.core.prompt.replace(String::new());
                Action::None
            }
            Bound::AppQuit if !typed && self.capabilities.quit => Action::Quit,
            Bound::TurnCancel if self.core.activity.is_some() => {
                self.core.close_pick(&mut self.local);
                Action::Cancel
            }
            Bound::EditorOpen if self.capabilities.editor => {
                self.invalidate_presentation();
                self.core.close_pick(&mut self.local);
                Action::Edit
            }
            // Every command over what is typed: the palette fills the prompt
            // and never sends it.
            Bound::PaletteOpen => {
                self.invalidate_presentation();
                self.core.palette(&mut self.local);
                Action::None
            }
            Bound::ScrollUp => {
                self.scroll_request = Some(Scroll::Page { back: true });
                self.local.back(self.local.page());
                Action::None
            }
            Bound::ScrollDown => {
                self.scroll_request = Some(Scroll::Page { back: false });
                self.local.forward(self.local.page());
                Action::None
            }
            Bound::ScrollLatest => {
                self.local.scroll = 0;
                if self.core.detached {
                    Action::Latest
                } else {
                    self.scroll_request = Some(Scroll::Latest);
                    Action::None
                }
            }
            // The prompt's hidden rows: the window moves, the cursor stays.
            Bound::InputUp | Bound::InputDown => {
                let back = bound == Bound::InputUp;
                let (_, _, total) = self.core.prompt.measure(self.local.limit());
                self.core.prompt.window(back, total);
                Action::None
            }
            // The sessions that run, or finished unseen: the host names them.
            Bound::SessionPrevious | Bound::SessionNext if self.capabilities.session_step => {
                Action::Step(bound == Bound::SessionPrevious)
            }
            _ => return None,
        };
        Some(action)
    }
    pub fn route_take(&mut self, run: bool) -> Action {
        // A list whose word the prompt no longer holds closes, taking nothing.
        if self.core.word(&self.local).is_none() {
            self.local.pick = None;
            return Action::None;
        }
        let Some(item) = (self.local.pick.as_ref()).and_then(|pick| pick.chosen().cloned()) else {
            self.local.pick = None;
            return Action::None;
        };
        // Enter on the palette runs the command it names, leaving the draft
        // as it was before the palette opened: a draft in hand is not lost to
        // a command, and the letters that found it leave with the list.
        if (self.local.pick.as_ref()).is_some_and(|pick| pick.kind == Kind::Palette) && run {
            self.core.close_pick(&mut self.local);
            return self.route_run_choice(&item.value);
        }
        let Some(pick) = self.local.pick.take() else {
            return Action::None;
        };
        let cursor = self.core.prompt.cursor;
        if let Err(error) = self.core.prompt.splice(pick.start, cursor, &item.value) {
            self.core.fail(&error);
            return Action::None;
        }
        match (pick.kind, run) {
            (Kind::Snippet, true) => self.route_snippet(),
            (Kind::Snippet, false) => Action::None,
            // Tab on the palette fills the prompt and sends nothing: the
            // words are the user's to change before they run.
            (Kind::Palette, false) => {
                self.core.space(&item.value);
                Action::None
            }
            (_, true) => self.route_submit(),
            (Kind::Command, false) => {
                self.core.space(&item.value);
                Action::None
            }
            (Kind::Argument, false) => Action::None,
        }
    }
    fn route_run_choice(&mut self, value: &str) -> Action {
        let name = value.trim_start_matches('/');
        match parse(name, &self.core.aliases) {
            Ok(command)
                if command.arg.is_none()
                    && matches!(command.name, "profile" | "effort" | "session" | "rewind") =>
            {
                self.core.prompt.replace(format!("/{} ", command.name));
                Action::Pick(command.name, String::new())
            }
            Ok(command) => Action::Run(command),
            Err(error) => {
                self.core.fail(&error);
                Action::None
            }
        }
    }
    fn route_submit(&mut self) -> Action {
        let text = self.core.prompt.text.clone();
        if text.trim().is_empty() {
            return Action::None;
        }
        let parsed = match text.strip_prefix('/') {
            Some(line) => parse(line, &self.core.aliases).map(Action::Run),
            None => Ok(Action::Send(text.clone())),
        };
        let action = match parsed {
            Ok(action) => action,
            Err(error) => {
                self.core.fail(&error);
                return Action::None;
            }
        };
        if let Action::Run(command) = &action {
            if !self.capabilities.command(command.name) {
                self.core
                    .fail(&lh_core::error::Error::new("UnsupportedCommand"));
                return Action::None;
            }
            if command.arg.is_none()
                && matches!(command.name, "profile" | "effort" | "session" | "rewind")
            {
                let name = command.name;
                self.core.prompt.set(format!("/{name} "));
                return Action::Pick(name, String::new());
            }
        }
        self.core.prompt.sent();
        self.core.prompt.remember(&text);
        self.local.scroll = 0;
        action
    }
    fn route_complete(&mut self) -> Action {
        match self.core.complete(&mut self.local) {
            Some((name @ ("profile" | "effort" | "session" | "rewind"), argument)) => {
                Action::Pick(name, argument)
            }
            _ => Action::None,
        }
    }
    fn route_snippet(&self) -> Action {
        if !self.capabilities.snippets {
            return Action::None;
        }
        let prompt = &self.core.prompt;
        let Some((start, word)) = snippet_word(&prompt.text, prompt.cursor) else {
            return Action::None;
        };
        Action::Snippet(
            start,
            word.into(),
            INPUT_LIMIT.saturating_sub(prompt.text.len()) + prompt.cursor - start,
            false,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Act, Cmd, Msg, Size,
        pick::{Item, Pick},
    };
    use lh_core::{event::AuthorityEvent, keys::Code, policy::Approval};
    fn ask(incarnation: &str, id: u64, call_id: &str, call: &str) -> AuthorityEvent {
        AuthorityEvent::Approval {
            incarnation: incarnation.into(),
            run: 7,
            id,
            tool_call_id: call_id.into(),
            call: call.into(),
            why: "ask".into(),
            child: None,
        }
    }
    /// The one approval the routing tests answer.
    fn approval() -> AuthorityEvent {
        ask("literal", 3, "call", "printf literal")
    }
    fn answer(choice: Approval) -> Action {
        Action::Answer {
            run: 7,
            id: 3,
            choice,
        }
    }
    fn letter(ch: char) -> Key {
        Key::new(Code::Char(ch))
    }
    fn bindings(pairs: &[(&str, &[&str])]) -> lh_core::keys::Bindings {
        let map = pairs.iter().map(|(key, actions)| {
            (
                (*key).into(),
                actions.iter().map(|action| (*action).into()).collect(),
            )
        });
        lh_core::keys::Bindings::parse(&map.collect()).unwrap()
    }
    fn view(capabilities: Capabilities) -> View {
        let mut v = View::sample();
        v.capabilities = capabilities;
        v
    }
    fn present(v: &mut View) {
        v.frame();
        v.presented(v.presentation());
    }
    /// A view of `caps` whose keys are `pairs`, asking the painted approval.
    fn asking(caps: Capabilities, pairs: &[(&str, &[&str])]) -> View {
        let mut v = view(caps);
        v.core.keys = bindings(pairs);
        v.apply(approval());
        present(&mut v);
        v
    }
    fn approval_binding(caps: Capabilities, binding: &str, actions: &[&str]) -> View {
        asking(caps, &[(binding, actions)])
    }
    fn press_configured(v: &mut View, key: Key, at_ms: u64) -> Vec<Cmd> {
        let message = if v.capabilities == Capabilities::PAGE {
            let cursor = v.core.prompt.cursor;
            Msg::Key { at_ms, key, cursor }
        } else {
            let input = crate::input::Input::Key(key);
            Msg::Input { at_ms, input }
        };
        v.dispatch(message)
    }
    fn answered(commands: &[Cmd], incarnation: &str, question: u64, choice: Approval) -> bool {
        matches!(commands, [Cmd::Answer {
            incarnation: actual, run: 7, question: asked, choice: chosen, ..
        }] if actual == incarnation && *asked == question && *chosen == choice)
    }
    #[test]
    fn every_default_binding_has_an_independent_literal_effect() {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Context {
            Idle,
            Draft,
            List,
            Approval,
            Busy,
        }
        use Context::*;
        for caps in [Capabilities::TERMINAL, Capabilities::PAGE] {
            for context in [Idle, Draft, List, Approval, Busy] {
                for (name, _) in lh_core::keys::DEFAULTS {
                    let mut v = view(caps);
                    if context == Draft {
                        v.core.prompt.set("draft".into());
                    }
                    if context == List {
                        let items = ["alpha", "beta", "gamma"].map(|value| Item {
                            value: value.into(),
                            label: value.into(),
                            ..Item::default()
                        });
                        let mut pick = Pick::new(Kind::Argument, "", items.into(), "");
                        pick.choose(1);
                        v.local.pick = Some(pick);
                    }
                    if matches!(context, Busy | Approval) {
                        v.core.activity = Some("working");
                    }
                    if context == Approval {
                        v.apply(approval());
                    }
                    present(&mut v);
                    // A frame clamps scroll to the rows it holds; this view
                    // holds none, so scroll back after drawing.
                    v.local.scroll_max = 100;
                    v.local.scroll = 20;
                    let key = if name.len() == 1 {
                        letter(name.chars().next().unwrap())
                    } else {
                        Key::parse(name).unwrap()
                    };
                    let action = v.route_key(key, Moment::default());
                    let expected = match *name {
                        "y" if context == Approval => answer(lh_core::policy::Approval::AllowOnce),
                        "n" if context == Approval => answer(lh_core::policy::Approval::Deny),
                        "v" if context == Approval => Action::Page("? printf literal\nask".into()),
                        "enter" if context == Draft => Action::Send("draft".into()),
                        "enter" if context == List => Action::Send("beta".into()),
                        "ctrl+c" if matches!(context, Busy | Approval) => Action::Cancel,
                        "ctrl+c" if context == Idle && caps.quit => Action::Quit,
                        "ctrl+d" if context != Draft && caps.quit => Action::Quit,
                        "ctrl+g" if caps.editor => Action::Edit,
                        "ctrl+left" | "ctrl+right" if caps.session_step => {
                            Action::Step(*name == "ctrl+left")
                        }
                        "y" | "n" | "v" | "esc" | "enter" | "tab" | "ctrl+c" | "ctrl+d"
                        | "ctrl+g" | "up" | "down" | "ctrl+p" | "ctrl+n" | "pgup" | "pgdn"
                        | "shift+up" | "shift+down" | "ctrl+down" | "alt+up" | "alt+down"
                        | "ctrl+left" | "ctrl+right" | "left" | "right" => Action::None,
                        other => panic!("missing literal oracle for {other}"),
                    };
                    assert_eq!(action, expected, "{context:?} {caps:?} {name}");
                    let original = if context == Draft { "draft" } else { "" };
                    let text = match *name {
                        "y" | "n" | "v" if context != Approval => format!("{original}{name}"),
                        "enter" | "ctrl+c" if context == Draft => String::new(),
                        "tab" if context == List => "beta".into(),
                        "tab" => format!("{original}\t"),
                        "ctrl+p" if context != List && context != Draft => "/".into(),
                        _ => original.into(),
                    };
                    assert_eq!(v.core.prompt.text, text, "{context:?} {name}");
                    let scroll = match *name {
                        "pgup" | "shift+up" => 32,
                        "pgdn" | "shift+down" => 8,
                        "ctrl+down" => 0,
                        "enter" if matches!(context, Draft | List) => 0,
                        _ => 20,
                    };
                    assert_eq!(v.local.scroll, scroll, "{context:?} {name}");
                    if context == List {
                        let pick = v.local.pick.as_ref();
                        let chosen = pick.and_then(|p| p.chosen()).map(|i| i.value.as_str());
                        let expected = match *name {
                            "y" | "n" | "v" | "esc" | "ctrl+c" | "enter" | "tab" => None,
                            "ctrl+g" if caps.editor => None,
                            "up" | "ctrl+p" => Some("alpha"),
                            "down" | "ctrl+n" => Some("gamma"),
                            _ => Some("beta"),
                        };
                        assert_eq!(chosen, expected, "{caps:?} {name}");
                    } else if *name == "ctrl+p" {
                        let kind = if context == Draft {
                            Kind::Palette
                        } else {
                            Kind::Command
                        };
                        assert_eq!(v.local.pick.as_ref().map(|p| p.kind), Some(kind));
                    }
                }
            }
        }
    }
    #[test]
    fn left_and_right_fold_a_session_list_else_move_the_cursor() {
        let mut v = view(Capabilities::TERMINAL);
        let items = [("a", 0), ("a/x", 1)].map(|(value, depth)| Item {
            value: value.into(),
            label: value.into(),
            depth,
            ..Item::default()
        });
        v.core.prompt.set("/session ".into());
        v.local.pick = Some(Pick::new(Kind::Argument, "/session ", items.into(), ""));
        let shown = |v: &View| v.local.pick.as_ref().unwrap().matches().len();
        assert_eq!(shown(&v), 1, "a child starts folded");
        let (left, right) = (Key::new(Code::Left), Key::new(Code::Right));
        assert!(v.captures(right) && !v.captures(left));
        v.route_key(right, Moment::default());
        assert_eq!(shown(&v), 2);
        assert_eq!(v.core.prompt.cursor, "/session ".len(), "the cursor stays");
        v.route_key(left, Moment::default());
        assert_eq!(shown(&v), 1);
        v.route_key(left, Moment::default());
        assert_eq!(
            v.core.prompt.cursor,
            "/session".len(),
            "nothing to fold: it moves"
        );
    }
    #[test]
    fn ordered_list_override_empty_chain_and_twice_noop() {
        let mut v = view(Capabilities::TERMINAL);
        v.core.keys = bindings(&[
            ("ctrl+g", &[]),
            ("right", &["twice:editor.open"]),
            ("ctrl+x", &["list.close", "prompt.clear"]),
        ]);
        assert_eq!(
            v.route_key(Key::control('g'), Moment::default()),
            Action::None
        );
        v.core.prompt.set("ab".into());
        v.core.prompt.cursor = 0;
        let right = Key::new(Code::Right);
        for at in 0..3 {
            assert_eq!(v.route_key(right, Moment::from_millis(at)), Action::None);
        }
        assert_eq!(v.route_key(right, Moment::from_millis(3)), Action::Edit);
        v.core.prompt.set("draft".into());
        v.local.pick = Some(Pick::new(Kind::Command, "", vec![Item::default()], ""));
        v.route_key(Key::control('x'), Moment::default());
        assert!(v.local.pick.is_none());
        assert_eq!(v.core.prompt.text, "draft");
        v.route_key(Key::control('x'), Moment::default());
        assert_eq!(v.core.prompt.text, "");
    }
    #[test]
    fn twice_expires_and_approval_letters_do_not_spend_a_draft_or_picker() {
        for caps in [Capabilities::TERMINAL, Capabilities::PAGE] {
            let mut v = view(caps);
            v.core.activity = Some("working");
            let esc = Key::new(Code::Esc);
            assert_eq!(v.route_key(esc, Moment::from_millis(0)), Action::None);
            assert_eq!(v.route_key(esc, Moment::from_millis(1001)), Action::None);
            assert_eq!(v.route_key(esc, Moment::from_millis(1002)), Action::Cancel);
            for listed in [false, true] {
                for ch in ['y', 'n', 'v'] {
                    let mut v = view(caps);
                    v.apply(approval());
                    if listed {
                        let items = vec![Item::default()];
                        v.local.pick = Some(Pick::new(Kind::Argument, "", items, ""));
                    } else {
                        v.core.prompt.set("draft".into());
                    }
                    let action = v.route_key(letter(ch), Moment::from_millis(500));
                    assert_eq!(action, Action::None);
                    let expected = if listed {
                        ch.to_string()
                    } else {
                        format!("draft{ch}")
                    };
                    assert_eq!(v.core.prompt.text, expected);
                    assert!(v.core.asking());
                    assert!(!v.core.asking.front().unwrap().answering);
                }
            }
            let mut v = view(caps);
            v.core.prompt.set("first\nsecond\nthird".into());
            let cursor = v.core.prompt.cursor;
            for (key, scroll) in [("alt+up", 1), ("alt+down", 0)] {
                let action = v.route_key(Key::parse(key).unwrap(), Moment::default());
                assert_eq!(action, Action::None);
                assert_eq!(
                    (v.core.prompt.scroll, v.core.prompt.cursor),
                    (scroll, cursor)
                );
            }
        }
    }
    #[test]
    fn rebound_hints_route_the_literal_choice_only_after_the_new_settings_are_presented() {
        for caps in [Capabilities::TERMINAL, Capabilities::PAGE] {
            for authority_settings in [false, true] {
                let mut v = view(caps);
                v.apply(approval());
                v.frame();
                let old = v.presentation();
                v.presented(old.clone());
                let keys = std::collections::BTreeMap::from([
                    ("n".into(), vec!["approval.allow".into()]),
                    ("y".into(), vec!["approval.deny".into()]),
                ]);
                v.local.armed = Some((Key::new(Code::Esc), Moment::default()));
                let commands = Default::default();
                if authority_settings {
                    v.apply(AuthorityEvent::UiSettings { keys, commands });
                } else {
                    let keys = Some(keys);
                    let settings = crate::env::UiSettings { keys, commands };
                    v.dispatch(Msg::Settings { settings });
                }
                assert!(
                    v.local.armed.is_none(),
                    "a new map requires its own first press"
                );
                let rows = v.core.question_rows(160, None);
                assert_eq!(
                    rows.last().unwrap().text(),
                    "n runs it once · y declines · cancel running turn (unbound)"
                );
                v.presented(old);
                assert_eq!(v.route_key(letter('n'), Moment::default()), Action::None);
                assert!(!v.core.asking[0].answering);
                present(&mut v);
                assert_eq!(
                    v.route_key(letter('y'), Moment::default()),
                    answer(Approval::Deny)
                );
                assert_eq!(v.route_key(letter('n'), Moment::default()), Action::None);
            }
            let mut v = asking(caps, &[("alt+x", &["twice:approval.allow"])]);
            let key = Key::parse("alt+x").unwrap();
            assert_eq!(v.route_key(key, Moment::default()), Action::None);
            assert_eq!(
                v.route_key(key, Moment::from_millis(1)),
                answer(Approval::AllowOnce)
            );
        }
    }

    #[test]
    fn capital_approval_bindings_share_identity_without_bypassing_presentation() {
        for caps in [Capabilities::TERMINAL, Capabilities::PAGE] {
            for shift in [false, true] {
                let key = Key {
                    shift,
                    ..letter('A')
                };
                let mut typed = view(caps);
                typed.core.keys = bindings(&[("A", &["approval.allow"])]);
                assert_eq!(typed.route_key(key, Moment::default()), Action::None);
                assert_eq!(
                    typed.core.prompt.text, "A",
                    "outside approval this remains typing"
                );

                let mut v = view(caps);
                v.core.keys = bindings(&[("A", &["approval.allow"])]);
                v.apply(approval());
                let early = v.route_key(key, Moment::default());
                let message = "normalization is not proof that the question was painted";
                assert!(!matches!(early, Action::Answer { .. }), "{message}");
                v.core.prompt.sent();
                present(&mut v);
                assert!(v.captures(key));
                assert_eq!(
                    v.route_key(key, Moment::default()),
                    answer(Approval::AllowOnce)
                );
                let again = v.route_key(key, Moment::default());
                let message = "the exact painted presentation is spent once";
                assert!(!matches!(again, Action::Answer { .. }), "{message}");
            }
        }
    }

    #[test]
    fn printable_twice_approvals_own_both_key_paths_without_editing_the_draft() {
        for caps in [Capabilities::TERMINAL, Capabilities::PAGE] {
            for shift in [false, true] {
                for (name, action, choice) in [
                    ("y", "twice:approval.allow", Approval::AllowOnce),
                    ("A", "twice:approval.deny", Approval::Deny),
                    ("!", "twice:approval.allow", Approval::AllowOnce),
                ] {
                    let mut v = approval_binding(caps, name, &[action]);
                    let key = Key {
                        shift,
                        ..letter(name.chars().next().unwrap())
                    };
                    let shown = v.presentation();
                    assert!(v.captures(key));
                    assert!(press_configured(&mut v, key, 0).is_empty());
                    assert_eq!(v.core.prompt.text, "");
                    assert_eq!((v.core.prompt.cursor, v.core.prompt.scroll), (0, 0));
                    assert_eq!(v.presentation(), shown);
                    assert_eq!(v.local.armed_approval, shown);
                    assert!(!v.core.asking[0].answering);
                    let commands = press_configured(&mut v, key, 1);
                    assert!(answered(&commands, "literal", 3, choice));
                    assert!(v.local.armed.is_none());
                    assert!(v.local.armed_approval.is_none());
                    assert!(press_configured(&mut v, key, 2).is_empty());
                    assert!(v.core.asking[0].answering);
                    assert_eq!(v.core.prompt.text, "");
                }
            }
        }
    }

    #[test]
    fn a_twice_first_press_cannot_cross_repaint_successor_or_expiry() {
        for caps in [Capabilities::TERMINAL, Capabilities::PAGE] {
            for binding in ["y", "alt+x"] {
                let key = if binding == "y" {
                    letter('y')
                } else {
                    Key::parse(binding).unwrap()
                };
                for change in [
                    "resize",
                    "unpresented",
                    "draft",
                    "successor",
                    "incarnation",
                    "settings",
                    "expiry",
                ] {
                    let mut v = approval_binding(caps, binding, &["twice:approval.allow"]);
                    assert!(press_configured(&mut v, key, 0).is_empty());
                    let mut question = 3;
                    let mut incarnation = "literal";
                    let edit = |start, end, text: &str| {
                        let text = text.into();
                        Msg::Edit(crate::TextEdit { start, end, text })
                    };
                    match change {
                        "resize" => v.resize(Size {
                            width: 81,
                            height: 24,
                        }),
                        "unpresented" => drop(v.dispatch(Msg::Unpresented)),
                        "draft" => {
                            v.dispatch(edit(0, 0, "x"));
                            v.dispatch(edit(0, 1, ""));
                        }
                        "successor" => {
                            v.apply(AuthorityEvent::Resolved {
                                incarnation: "literal".into(),
                                run: 7,
                                id: 3,
                            });
                            v.apply(ask("literal", 4, "successor", "printf successor"));
                            question = 4;
                        }
                        "incarnation" => {
                            v.apply(ask("replacement", 3, "replacement", "printf replacement"));
                            incarnation = "replacement";
                        }
                        "settings" => {
                            let keys = Some(v.core.keys.configured());
                            let commands = Default::default();
                            let settings = crate::env::UiSettings { keys, commands };
                            v.dispatch(Msg::Settings { settings });
                        }
                        _ => {}
                    }
                    present(&mut v);
                    let at = if change == "expiry" { 1001 } else { 1 };
                    assert!(press_configured(&mut v, key, at).is_empty(), "{change}");
                    assert!(!v.core.asking[0].answering, "{change}");
                    assert_eq!(v.core.prompt.text, "");
                    let commands = press_configured(&mut v, key, at + 1);
                    let choice = Approval::AllowOnce;
                    assert!(
                        answered(&commands, incarnation, question, choice),
                        "{change}"
                    );
                }
            }
        }
    }

    #[test]
    fn unpainted_printable_twice_input_cannot_arm_later_consent_or_override_chains() {
        for caps in [Capabilities::TERMINAL, Capabilities::PAGE] {
            let key = letter('y');
            let twice = &["twice:approval.allow"][..];
            let mut v = approval_binding(caps, "y", twice);
            v.dispatch(Msg::Unpresented);
            assert!(press_configured(&mut v, key, 0).is_empty());
            assert_eq!(v.core.prompt.text, "");
            assert!(v.local.armed.is_none());
            assert!(v.local.armed_approval.is_none());
            present(&mut v);
            assert!(press_configured(&mut v, key, 1).is_empty());
            let commands = press_configured(&mut v, key, 2);
            assert!(answered(&commands, "literal", 3, Approval::AllowOnce));
            for modified in [Key::control('y'), Key { alt: true, ..key }, letter('Y')] {
                let mut v = approval_binding(caps, "y", twice);
                assert!(press_configured(&mut v, modified, 0).is_empty());
                assert!(v.local.armed_approval.is_none());
                assert!(press_configured(&mut v, key, 1).is_empty());
                assert!(!v.core.asking[0].answering);
            }
            let mut v = approval_binding(caps, "y", &[]);
            assert!(press_configured(&mut v, key, 0).is_empty());
            assert_eq!(
                (v.core.prompt.text.as_str(), v.core.prompt.cursor),
                ("y", 1)
            );
            assert!(v.local.armed.is_none());
            let mut v = approval_binding(caps, "y", &["twice:approval.allow", "approval.deny"]);
            let commands = press_configured(&mut v, key, 0);
            assert!(answered(&commands, "literal", 3, Approval::Deny));
            assert!(v.local.armed.is_none());
            let mut v = approval_binding(caps, "v", &["twice:approval.view"]);
            let key = letter('v');
            assert!(press_configured(&mut v, key, 0).is_empty());
            assert_eq!(v.core.prompt.text, "");
            assert!(
                matches!(press_configured(&mut v, key, 1).as_slice(), [Cmd::Pager { text, .. }]
                if text == "? printf literal\nask")
            );
            assert!(!v.core.asking[0].answering);
        }
    }

    #[test]
    fn queued_chain_hints_use_real_applicability_without_routing_or_false_pointer_promises() {
        let queued = |caps, actions: &[&str]| {
            let mut v = view(caps);
            v.core.keys = bindings(&[("enter", actions)]);
            v.apply(AuthorityEvent::Control {
                incarnation: "literal".into(),
                run: Some(7),
                seen: 19,
            });
            v.core.queued("literal queued body é");
            v
        };
        for caps in [Capabilities::TERMINAL, Capabilities::PAGE] {
            let page = caps == Capabilities::PAGE;
            let editor = if page { Action::SendNow } else { Action::Edit };
            let sends = |first: &str| format!("enter {first} → interrupts and sends queued");
            let cases: [(&[&str], bool, String, bool, Action); 7] = [
                (
                    &["list.pick", "prompt.send"],
                    true,
                    sends("take and run choice"),
                    true,
                    Action::SendNow,
                ),
                (
                    &["turn.cancel", "prompt.send"],
                    true,
                    sends("cancels the turn"),
                    false,
                    Action::Cancel,
                ),
                (
                    &["turn.cancel", "prompt.send"],
                    false,
                    sends("cancels the turn"),
                    true,
                    Action::SendNow,
                ),
                (
                    &["editor.open", "prompt.send"],
                    true,
                    sends("open conversation editor"),
                    page,
                    editor,
                ),
                (
                    &["twice:turn.cancel", "prompt.send"],
                    true,
                    sends("twice:cancels the turn"),
                    false,
                    Action::SendNow,
                ),
                (
                    &["scroll.latest", "prompt.send"],
                    true,
                    sends("follow latest message"),
                    false,
                    Action::None,
                ),
                (
                    &["prompt.send", "turn.cancel"],
                    true,
                    "enter interrupts and sends queued → cancels the turn".into(),
                    true,
                    Action::SendNow,
                ),
            ];
            for (actions, active, label, clickable, expected) in cases {
                for draft in ["", " \t"] {
                    let mut v = queued(caps, actions);
                    v.core.activity = active.then_some("working");
                    v.core.prompt.set(draft.into());
                    v.core.prompt.cursor = draft.len().min(1);
                    v.local.scroll = 3;
                    let caret = (v.core.prompt.cursor, v.core.prompt.scroll);
                    let revision = v.control_revision;
                    let ui = v.state();
                    let hint = ui.status.iter().find(|token| token.text == label);
                    let hint = hint.expect("literal full chain");
                    assert_eq!(v.next_id, 0, "projection emits no command");
                    assert_eq!(v.control_revision, revision, "projection never routes");
                    assert_eq!(v.local.scroll, 3, "even an applicable no-op must not run");
                    assert_eq!((v.core.prompt.cursor, v.core.prompt.scroll), caret);
                    assert_eq!(v.core.prompt.text, draft);
                    assert_eq!(v.core.pending, ["literal queued body é"]);
                    let native = v.core.status(200, false).text();
                    assert!(native.contains(&label), "native uses the same chain");
                    let target = Act::SendNow {
                        incarnation: "literal".into(),
                        run: 7,
                    };
                    assert_eq!(hint.action, clickable.then_some(target.clone()));
                    if clickable {
                        let action = hint.action.clone().unwrap();
                        let commands = v.dispatch(Msg::Act { action });
                        assert!(
                            matches!(commands.as_slice(), [Cmd::SendNow { incarnation, run: 7, .. }]
                            if incarnation == "literal")
                        );
                    }
                    assert_eq!(
                        v.route_key(Key::new(Code::Enter), Moment::default()),
                        expected
                    );
                    assert_eq!(v.core.prompt.text, draft);
                    assert_eq!((v.core.prompt.cursor, v.core.prompt.scroll), caret);
                }
            }
            // Enter's editing fallback is a newline, not an arming no-op.
            // Keep that existing meaning for unbound/twice-only configurations;
            // neither can advertise a first-press queued-send control.
            for actions in [&[][..], &["twice:prompt.send"]] {
                let mut v = queued(caps, actions);
                assert!(v.core.queued_hint(false).is_none());
                let ui = v.state();
                assert!(ui.status.iter().all(|token| token.action.is_none()));
                assert!(press_configured(&mut v, Key::new(Code::Enter), 0).is_empty());
                assert_eq!(
                    (v.core.prompt.text.as_str(), v.core.prompt.cursor),
                    ("\n", 1)
                );
                assert!(v.local.armed.is_none());
                assert_eq!(v.core.pending, ["literal queued body é"]);
            }
            let mut v = view(caps);
            v.core.queued("literal queued body é");
            let command = lh_core::command::Command {
                name: "compact",
                arg: None,
            };
            v.local.confirm("literal cost".into(), command);
            let ui = v.state();
            let sends = |text: &str| text.contains("interrupts and sends queued");
            assert!(ui.status.iter().all(|token| !sends(&token.text)));
            let pinned = v.core.pinned(&v.local, Moment::default(), None, 24);
            assert!(!sends(&pinned.rows.last().unwrap().text()));
            assert_eq!(v.next_id, 0);
            assert_eq!(v.core.pending, ["literal queued body é"]);
        }
    }

    #[test]
    fn native_arrows_cross_wrapped_rows_before_history_and_after_bindings() {
        let mut v = view(Capabilities::TERMINAL);
        v.local.width = 3;
        v.core.prompt.remember("older");
        v.core.prompt.set("abcdef".into());
        v.core.prompt.cursor = 5;
        for (code, cursor) in [(Code::Up, 2), (Code::Down, 5), (Code::Up, 2)] {
            assert_eq!(v.route_key(Key::new(code), Moment::default()), Action::None);
            assert_eq!(v.core.prompt.text, "abcdef");
            assert_eq!(v.core.prompt.cursor, cursor);
        }
        v.route_key(Key::new(Code::Up), Moment::default());
        assert_eq!(
            v.core.prompt.text, "older",
            "only the first visual row reaches history"
        );
        v.route_key(Key::new(Code::Down), Moment::default());
        assert_eq!(
            v.core.prompt.text, "abcdef",
            "history retains the whole wrapped draft"
        );
        v.core.keys = bindings(&[("up", &["palette.open"])]);
        v.route_key(Key::new(Code::Up), Moment::default());
        assert!(
            v.local.pick.is_some(),
            "configured actions still precede visual editing"
        );
    }
    #[test]
    fn help_uses_effective_keys_and_is_not_rewritten_on_resize() {
        let mut v = view(Capabilities::PAGE);
        v.core.keys = bindings(&[("alt+x", &["palette.open"])]);
        v.help();
        let before = v.core.window().to_vec();
        let text = before
            .iter()
            .map(|r| r.text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("alt+x  palette.open"));
        assert!(!text.contains("ctrl+p"));
        v.resize(Size {
            width: 140,
            height: 30,
        });
        assert_eq!(v.core.window(), before.as_slice());
    }

    #[test]
    fn page_discovery_and_help_omit_host_only_commands_and_group_aliases() {
        let mut v = View::sample();
        v.core.aliases = lh_core::command::Aliases::new(&std::collections::BTreeMap::from([
            ("leave".into(), "q".into()),
            ("use".into(), "session".into()),
        ]))
        .unwrap();
        v.route_key(Key::control('p'), Moment::default());
        let pick = v.local.pick.as_ref().unwrap().state(0);
        let hidden = ["profile", "remove", "q", "leave"];
        assert!(
            pick.items
                .iter()
                .all(|item| !hidden.contains(&item.value.as_str()))
        );
        v.help();
        let text = v.core.transcript();
        let host = ["/q ", "/profile ", "/remove "];
        assert!(
            !text
                .lines()
                .any(|line| host.iter().any(|p| line.starts_with(p)))
        );
        assert!(text.contains("aliases: use"));
        assert!(!text.contains("aliases: leave"));
    }
    #[test]
    fn bare_arguments_request_one_correlated_picker_and_scroll_uses_configured_binding() {
        let mut v = View::sample();
        v.core.prompt.set("/effort".into());
        let key = Key::new(Code::Enter);
        let commands = v.dispatch(Msg::Key {
            at_ms: 0,
            key,
            cursor: 7,
        });
        assert!(
            matches!(commands.as_slice(), [Cmd::Pick {name, argument, ..}] if name=="effort" && argument.is_empty())
        );
        v.core.keys = bindings(&[("alt+b", &["scroll.up"])]);
        let key = Key::parse("alt+b").unwrap();
        let commands = v.dispatch(Msg::Key {
            at_ms: 0,
            key,
            cursor: 8,
        });
        assert_eq!(commands, [Cmd::Scroll { back: true }]);
    }
}
