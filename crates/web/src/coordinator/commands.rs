//! The palette: the terminal's named commands a page can run, each by name.
//!
//! A command that needs something first is answered by an [`Ask`]: what
//! the person may type or choose, each choice the value it runs with.

use super::{CHOICES_MOST, Connection, Coordinator};
use crate::state::Ask;
use lh_core::{conversation::PROMPT_LIMIT, model::Effort, record::Switch, text::prefix};
use lh_session::{
    protocol::{Offer, Up},
    record::Seq,
};
use lh_view::{
    command::{Action, COMMANDS, Command},
    roster::label,
};

/// The bytes of a choice's label: a row of the palette.
const LABEL_MOST: usize = 100;

/// Whether a page offers `command`: what only the terminal does, or only a
/// key, is the browser's own or not there.
fn offered(command: &Command) -> bool {
    !command.name.is_empty()
        && !matches!(
            command.action,
            Action::Edit
                | Action::Shell
                | Action::Help
                | Action::Quit
                | Action::Search
                | Action::Review
                | Action::New
                // The page lists its sessions beside the conversation, and
                // `go to session` is its switcher.
                | Action::Sessions
                // The terminal's clipboard and its editor are not the page's.
                | Action::Copy
                | Action::Read
        )
}

/// The palette's commands as `[name, about]` pairs, the same for every page.
pub(crate) fn commands() -> Vec<u8> {
    let offered: Vec<_> = COMMANDS
        .iter()
        .filter(|command| offered(command))
        .map(|command| (command.name, command.about))
        .collect();

    serde_json::to_vec(&offered).unwrap_or_default()
}

impl Coordinator {
    /// Runs the command `name`, or asks for what it needs.
    pub(super) fn run(&mut self, name: &str, arg: Option<String>) {
        let Some(command) = COMMANDS
            .iter()
            .find(|command| offered(command) && command.name == name)
        else {
            self.notice = Some(format!("there is no command {name}"));
            return;
        };
        // With no session shown, a profile and an effort are what the session
        // the next send makes is to be.
        if self.selected.is_none() && matches!(command.action, Action::Profile | Action::Effort) {
            self.choose_fresh(command, arg);
            return;
        }
        let global = matches!(command.action, Action::Before | Action::Zoom);
        let Some(session) = self.selected.clone().or_else(|| global.then(String::new)) else {
            self.notice = Some(format!("{name}: no session is open"));
            return;
        };
        let glance = &self.current_mirror().glance;

        match (command.action, arg) {
            (Action::Stop, _) => match self.stop_token() {
                Some(token) => self.stop(&session, &token),
                None => self.notice = Some("nothing runs to stop".into()),
            },
            (Action::Continue, _) => match self.continue_token() {
                Some(token) => self.continue_turn(&session, &token),
                None => self.notice = Some("there is no turn to go on with".into()),
            },
            (Action::Warm, _) => {
                if self.warming_tag.is_some() {
                    self.notice = Some("already warming".into());
                    return;
                }
                self.warming_tag = self.tagged("warmed", |tag| Up::Warm { tag, session });
            }
            (Action::Withdraw, _) => self.withdraw(session),

            // The profiles are read anew: the reply asks.
            (Action::Profile, None) => {
                self.profiles();
                self.asking = self.profiles_tag.map(|tag| (tag, command));
            }
            (Action::Compact | Action::Name, None) => {
                let text = glance
                    .name
                    .clone()
                    .filter(|_| command.action == Action::Name);
                self.ask(command, Some(text.unwrap_or_default()), Vec::new());
            }
            (Action::Compact, Some(focus)) => self.compact(session, focus),
            (Action::Name, Some(name)) => self.set(session, Some(name), None, None, None),
            (Action::Profile, Some(profile)) => self.set(session, None, None, Some(profile), None),

            (Action::Effort, None) => {
                let mirror = self.current_mirror();
                let now = mirror.glance.effort.unwrap_or(Effort::Default);
                let pending = mirror
                    .runtime
                    .pending
                    .effort
                    .map(|effort| effort.unwrap_or(Effort::Default))
                    .filter(|&next| next != now);
                let offered = mirror.runtime.efforts.as_deref().unwrap_or(&Effort::ALL);
                let efforts: Vec<_> = offered
                    .iter()
                    .copied()
                    .map(|effort| {
                        let label = if effort == now {
                            format!("{} · now", effort.label())
                        } else if pending == Some(effort) {
                            format!("{} · next", effort.label())
                        } else {
                            effort.label().into()
                        };
                        (label, effort.label().into())
                    })
                    .collect();
                self.ask(command, None, efforts);
            }
            (Action::Effort, Some(label)) => match Effort::parse(&label) {
                Some(effort) => self.set(session, None, Some(effort), None, None),
                None => self.notice = Some(format!("there is no effort {label}")),
            },

            (Action::Rewind, None) => {
                let points = lh_view::prompts(self.current_mirror().history().nodes());
                let points = points.into_iter();
                let points = points.map(|(to, text)| (shortened(text), format!("{session}:{to}")));
                self.ask(command, None, points.collect());
            }
            // A point of the session shown is chosen, then confirmed: `!`
            // marks the confirmation.
            (Action::Rewind, Some(point)) => {
                let (to, sure) = match point.strip_suffix('!') {
                    Some(to) => (to, true),
                    None => (point.as_str(), false),
                };
                let to = to.rsplit_once(':').filter(|(of, _)| *of == session);
                let Some(to) = to.and_then(|(_, to)| to.parse::<Seq>().ok()) else {
                    self.notice = Some("not rewound: that is no point of the session shown".into());
                    return;
                };
                if sure {
                    self.tagged("rewound", |tag| Up::Rewind { tag, session, to });
                    return;
                }
                let points = lh_view::prompts(self.current_mirror().history().nodes());
                let text = points
                    .into_iter()
                    .find(|(at, _)| *at == to)
                    .map_or_else(String::new, |(_, text)| text.to_owned());

                self.rewind_confirm(&session, to, &text);
            }

            (Action::Switch(tool), None) => {
                let mirror = self.current_mirror();
                let held = glance
                    .held
                    .get(tool)
                    .into_iter()
                    .flatten()
                    .map(|name| {
                        let (_, now) = lh_view::switch_state(mirror, tool, name);
                        (format!("{name} · {now}"), name.clone())
                    })
                    .collect();
                self.ask(command, None, held);
            }
            (Action::Switch(tool), Some(name)) => {
                let (effective_on, _) = lh_view::switch_state(self.current_mirror(), tool, &name);
                let switch = Switch {
                    tool: tool.into(),
                    name,
                    on: !effective_on,
                };
                self.set(session, None, None, None, Some(switch));
            }

            (Action::Load, None) => self.load(command),
            (Action::Load, Some(name)) => self.insert = Some(format!("@{name} ")),
            (Action::Recall, None) => {
                let tag = self.tagged("read", |tag| Up::Recall { tag });
                self.asking = tag.map(|tag| (tag, command));
            }
            (Action::Recall, Some(at)) => {
                let text = at.parse::<usize>().ok().and_then(|at| self.recall.get(at));
                self.insert = text.cloned();
            }

            (Action::Fork, _) => {
                if self.creating.is_some() {
                    self.notice = Some("a session is already being made".into());
                    return;
                }
                self.creating = self.tagged("forked", |tag| Up::Fork { tag, session });
            }
            (Action::Before, _) => self.before(),
            (Action::Archive { .. }, _) => {
                self.tagged("archived", |tag| Up::Archive { tag, session });
            }
            (Action::Delete { .. }, None) => {
                let sure = format!("delete {}", label(&self.briefs, &session));
                self.ask(command, None, vec![(sure, session)]);
            }
            (Action::Delete { .. }, Some(session)) => {
                self.tagged("deleted", |tag| Up::Delete { tag, session });
            }
            (Action::Zoom, _) => {
                self.zoom = self.zoom.next();
                self.blocks_dirty = true;
                self.notice = Some(format!(
                    "zoom: {} ({})",
                    self.zoom.name(),
                    self.zoom.about()
                ));
            }

            // Never offered, and so never here: a clipboard and an editor
            // are the terminal's own.
            (Action::Copy | Action::Read, _) => {}

            // Not offered: the terminal's own, only a key's, or the page's.
            (
                Action::Send
                | Action::New
                | Action::Sessions
                | Action::Newline
                | Action::Clear
                | Action::Edit
                | Action::Shell
                | Action::Waiting(_)
                | Action::Palette
                | Action::Help
                | Action::Escape
                | Action::Quit
                | Action::Search
                | Action::Scroll(_)
                | Action::Prompt(_)
                | Action::Move(_)
                | Action::Tree(_)
                | Action::Choose
                | Action::Complete
                | Action::Back
                | Action::Allow
                | Action::Deny
                | Action::Explain
                | Action::Later
                | Action::Review,
                _,
            ) => {}
        }
    }

    /// Asks for, or takes, the profile or effort of the session not made yet,
    /// from what the owner offers: an effort the profile does not allow is
    /// neither offered nor taken, and one chosen goes when a profile chosen
    /// after it does not allow it.
    fn choose_fresh(&mut self, command: &'static Command, arg: Option<String>) {
        match (command.action, arg) {
            (Action::Profile, None) => {
                let now = self.fresh_profile().map(|offer| offer.name.clone());
                let choices = self.profiles.iter().map(|offer| {
                    let profile = &offer.name;
                    let label = match now.as_ref() == Some(profile) {
                        true => format!("{profile} · now"),
                        false => profile.clone(),
                    };
                    (label, profile.clone())
                });
                let choices = choices.collect();
                self.ask(command, None, choices);
            }
            (Action::Profile, Some(profile)) => {
                let Some(offer) = self.profiles.iter().find(|offer| offer.name == profile) else {
                    self.notice = Some(format!("there is no profile {profile}"));
                    return;
                };
                let allowed = efforts(offer);
                let kept = self.fresh.effort.filter(|effort| allowed.contains(effort));

                self.fresh.effort = kept.filter(|&effort| Some(effort) != offer.effort);
                self.fresh.profile = Some(profile);
            }
            (Action::Effort, None) => {
                let Some(offer) = self.fresh_profile() else {
                    return;
                };
                let now = self
                    .fresh
                    .effort
                    .or(offer.effort)
                    .unwrap_or(Effort::Default);
                let choices = efforts(offer).iter().map(|&effort| {
                    let label = match effort == now {
                        true => format!("{} · now", effort.label()),
                        false => effort.label().into(),
                    };
                    (label, effort.label().into())
                });
                let choices = choices.collect();
                self.ask(command, None, choices);
            }
            (Action::Effort, Some(label)) => {
                let Some(offer) = self.fresh_profile() else {
                    return;
                };
                let effort = Effort::parse(&label).filter(|effort| efforts(offer).contains(effort));
                let Some(effort) = effort else {
                    self.notice = Some(format!("{} takes no effort {label}", offer.name));
                    return;
                };
                let default = offer.effort.unwrap_or(Effort::Default);

                // The profile's own effort is what no choice gives.
                self.fresh.effort = Some(effort).filter(|&effort| effort != default);
            }
            _ => {}
        }
    }

    /// The profile the session not made yet is to be: the one chosen, else
    /// the owner's default, which it lists first.
    pub(super) fn fresh_profile(&self) -> Option<&Offer> {
        let chosen = self.fresh.profile.as_deref();
        let chosen = chosen.and_then(|name| self.profiles.iter().find(|offer| offer.name == name));

        chosen.or(self.profiles.first())
    }

    /// Asks the person what `command` needs: text, or one of `choices`.
    pub(super) fn ask(
        &mut self,
        command: &'static Command,
        text: Option<String>,
        mut choices: Vec<(String, String)>,
    ) {
        choices.truncate(CHOICES_MOST);
        if text.is_none() && choices.is_empty() {
            self.notice = Some(format!("{}: there is nothing to choose", command.name));
            return;
        }
        self.ask = Some(Ask {
            name: command.name,
            text,
            choices,
        });
    }

    /// Asks the person to confirm going back to before the prompt whose text
    /// is `text`: the one the palette's own `rewind` asks, said once for
    /// both it and a prompt of the transcript.
    pub(super) fn rewind_confirm(&mut self, session: &str, to: Seq, text: &str) {
        let Some(command) = COMMANDS
            .iter()
            .find(|command| command.action == Action::Rewind)
        else {
            self.notice = Some("not rewound: there is no rewind command".into());
            return;
        };
        let sure = (
            format!("back to before: {}", shortened(text)),
            format!("{session}:{to}!"),
        );

        self.ask(command, None, vec![sure]);
    }

    /// Asks which file of the profile to load, once they are read.
    pub(super) fn load(&mut self, command: &'static Command) {
        if let Some(tag) = self.loadable_tag {
            self.asking = Some((tag, command));
            return;
        }
        let files = self.loadable.iter().map(|file| match file.about.as_str() {
            "" => (file.name.clone(), file.name.clone()),
            about => (format!("{} · {about}", file.name), file.name.clone()),
        });
        let files = files.collect();
        self.ask(command, None, files);
    }

    /// Asks which of the prompts written before goes into the draft.
    pub(super) fn recalled(&mut self, command: &'static Command, mut prompts: Vec<String>) {
        prompts.truncate(CHOICES_MOST);
        let choices = prompts.iter().enumerate();
        let choices = choices.map(|(at, text)| (shortened(text), at.to_string()));
        self.ask(command, None, choices.collect());
        self.recall = prompts;
    }

    /// Changes one setting of `session`.
    fn set(
        &mut self,
        session: String,
        name: Option<String>,
        effort: Option<Effort>,
        profile: Option<String>,
        switch: Option<Switch>,
    ) {
        let deferred = effort.is_some() || profile.is_some() || switch.is_some();
        let defers = self.current_mirror().runtime.defers_settings;
        if self
            .tagged("updated", |tag| Up::Set {
                tag,
                session,
                name,
                effort,
                profile,
                shell: None,
                switch,
            })
            .is_some()
            && deferred
            && defers
        {
            self.notice = Some("taken on the next request".into());
        }
    }

    /// Summarizes the context of `session` now.
    fn compact(&mut self, session: String, focus: String) {
        let focus = Some(focus.trim().to_owned()).filter(|text| !text.is_empty());
        if focus.as_ref().is_some_and(|text| text.len() > PROMPT_LIMIT) {
            self.notice = Some("not compacted: the focus is longer than a prompt may be".into());
            return;
        }
        let runtime = &self.current_mirror().runtime;
        let defers = runtime.can_compact && runtime.defers_settings;
        if self
            .tagged("compacted", |tag| Up::Compact {
                tag,
                session,
                focus,
            })
            .is_some()
            && defers
        {
            self.notice = Some("compacts on the next request".into());
        }
    }

    /// Takes the latest queued prompt back into the draft.
    fn withdraw(&mut self, session: String) {
        if self.connection != Connection::Online {
            self.notice = Some("not withdrawn: there is no connection".into());
            return;
        }
        let Some(hot) = self.mirrors.get_mut(&session) else {
            return;
        };
        let Some(last) = hot.mirror.glance.queue.last() else {
            self.notice = Some("there is no queued prompt to withdraw".into());
            return;
        };
        let id = last.id;
        hot.withdrawing.insert(id);
        self.send(Up::Withdraw {
            session,
            inputs: vec![id],
        });
    }
}

/// What a row shows of `text`: its first line, as much as fits.
fn shortened(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default();
    let shown = prefix(line, LABEL_MOST);

    if shown.len() < line.len() {
        format!("{shown}…")
    } else {
        shown.to_owned()
    }
}

/// The efforts a session of `offer` can run at: those the owner read from its
/// profile, else, where it could not read them, every effort, and making the
/// session says what is wrong.
pub(super) fn efforts(offer: &Offer) -> &[Effort] {
    offer.efforts.as_deref().unwrap_or(&Effort::ALL)
}
