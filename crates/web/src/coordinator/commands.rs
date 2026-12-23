//! The palette: the terminal's named commands a page can run, each by name.
//!
//! A command that needs something first is answered by an [`Ask`]: what
//! the person may type or choose, each choice the value it runs with.

use std::collections::BTreeMap;

use super::{CHOICES_MOST, Connection, Coordinator, notice::Severity};
use crate::state::Ask;
use lh_client::{
    history::Timeline,
    protocol::{Offer, Recalled, Up},
    record::Seq,
};
use lh_core::tool::Builtin;
use lh_core::{
    model::Effort,
    record::{AGENT_MAX_LIMIT, Switch},
    text::prefix,
};
use lh_view::{
    command::{Action, COMMANDS, Command},
    roster::label,
    settings::Change,
};

/// The bytes of a choice's label: a row of the palette.
const LABEL_MOST: usize = 100;
/// The bytes of the prompt a call row of the timeline is set under: enough to
/// know the prompt by, and no more of a row than its call's own words spare.
const PROMPT_MOST: usize = 16;
/// How far beneath its root a point stands is drawn as many of these: two
/// spaces of the tree's own, which a row keeps as they are written where a
/// plain space would be collapsed by the page that draws it.
const NEST: &str = "\u{a0}\u{a0}";
/// The deepest nest a row of the timeline shows: a palette's name column is
/// some twenty characters, and a row set in past this says nothing more by it.
const NEST_MOST: usize = 4;
/// The value of the row that stands for the history before the window: a
/// point of the timeline is named by its number, which no row is.
const EARLIER: &str = "earlier";
/// What the page says between a jump and the record of it: the owner's answer
/// takes a moment, and the person is owed the sight of it going.
pub(super) const GOING_BACK: &str = "going back…";
/// What the `shell` command's field takes. Its value is whatever the shell's
/// record reads it as, which is usually a directory.
const SHELL_WHERE: &str = "where its commands run, such as a directory";

/// Whether a page offers `command`: what only the terminal does, or only a
/// key, is the browser's own or not there.
fn offered(command: &Command) -> bool {
    !command.name.is_empty()
        && !matches!(
            command.action,
            Action::Edit
                | Action::EditContext
                | Action::Paste
                | Action::Attach
                | Action::Detach
                | Action::Help
                | Action::Quit
                | Action::Search
                | Action::Review
                | Action::Stats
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
    /// The palette commands that cannot act now, exactly as [`commands`]
    /// names them: for the session shown, or for the one the next send makes
    /// where none is shown. What is not known yet is not named: the page
    /// offers it as it always did.
    pub(super) fn inert(&self) -> Vec<String> {
        let facts = self.facts();
        let unable = COMMANDS
            .iter()
            .filter(|command| offered(command) && !facts.acts(command));

        (unable.map(|command| command.name.to_owned())).collect()
    }

    /// What the page knows of the session a command would act on: the one
    /// shown, or the one the next send makes, and the two facts only this
    /// client keeps.
    fn facts(&self) -> lh_view::acts::Facts {
        let profiles = self.listed_profiles();
        let mut facts = match self.selected.is_some() {
            true => lh_view::acts::Facts::of(self.current_mirror(), profiles),
            false => match self.fresh_profile() {
                Some(offer) => lh_view::acts::Facts::offer(&offer, profiles),
                None => lh_view::acts::Facts::none(),
            },
        };

        facts.previous = Some(self.previous_listed());

        facts
    }

    /// How many profiles the owner lists a person may choose from, where it
    /// has said.
    fn listed_profiles(&self) -> Option<usize> {
        let read = self.profiles_tag.is_none() && !self.profiles.is_empty();

        read.then_some(self.profiles.len())
    }

    /// Whether the session shown before this one is still listed.
    fn previous_listed(&self) -> bool {
        let previous = self.previous_selected.as_ref();

        previous.is_some_and(|id| self.briefs.contains_key(id))
    }

    /// Runs the command `name`, or asks for what it needs.
    pub(super) fn run(&mut self, name: &str, arg: Option<String>) {
        let Some(command) = COMMANDS
            .iter()
            .find(|command| offered(command) && command.name == name)
        else {
            self.tell_problem(format!("there is no command {name}"));
            return;
        };
        // With no session shown, a profile, a model, an effort and where its
        // shells run are what the session the next send makes is to be.
        if self.selected.is_none()
            && matches!(
                command.action,
                Action::Profile | Action::Model | Action::Effort | Action::Shell
            )
        {
            self.choose_fresh(command, arg);
            return;
        }
        let global = matches!(command.action, Action::Before | Action::Zoom);
        let Some(session) = self.selected.clone().or_else(|| global.then(String::new)) else {
            self.tell_problem(format!("{name}: no session is open"));
            return;
        };
        let glance = &self.current_mirror().glance;

        match (command.action, arg) {
            (Action::Stop, _) => match self.stop_token() {
                Some(token) => self.stop(&session, &token),
                None => self.tell_problem("nothing runs to stop"),
            },
            (Action::Warm, _) => {
                if self.warming_tag.is_some() {
                    self.tell("already warming");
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
            (Action::Compact, _) => self.compact(session),
            (Action::Name, None) => {
                let text = glance.name.clone();
                self.ask(command, Some(text.unwrap_or_default()), Vec::new());
            }
            (Action::Name, Some(name)) => {
                let change = Change {
                    name: Some(name),
                    ..Change::default()
                };
                self.set(session, change);
            }
            (Action::Profile, Some(profile)) => {
                let change = Change {
                    profile: Some(profile),
                    ..Change::default()
                };
                self.set(session, change);
            }

            // A child runs on the model its session began with, as the
            // terminal says; the owner refuses it too, so nothing is sent.
            (Action::Model, _) if session.contains('/') => {
                self.tell_problem(format!(
                    "{session}: an agent goes with the session that began it"
                ));
            }
            (Action::Model, None) => {
                self.asking = self.models().map(|tag| (tag, command));
            }
            (Action::Model, Some(model)) => {
                let change = Change {
                    model: Some(model),
                    ..Change::default()
                };
                self.set(session, change);
            }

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
                // The effort the session will run at is no change: the one
                // staged for its next request where one waits, else the one
                // in force. Nothing goes to the owner, as in the terminal.
                Some(effort) if effort == lh_view::settings::effort_next(self.current_mirror()) => {
                }
                Some(effort) => {
                    let change = Change {
                        effort: Some(effort),
                        ..Change::default()
                    };
                    self.set(session, change);
                }
                None => self.tell_problem(format!("there is no effort {label}")),
            },

            // Every point of the session's timeline is a point to go back
            // to: before a prompt, or where a branch ended, as the tree they
            // make. The conversation stands before what the window holds:
            // the page before is read now, so that the next look has it, and
            // a row says so.
            (Action::Timeline, None) => {
                let timeline = self.current_mirror().history().timeline();
                let earlier = timeline.earlier();
                // The row that says the window begins mid-log keeps its place
                // at the head of a full list.
                let room = CHOICES_MOST.saturating_sub(usize::from(earlier));
                let mut rows = timeline_rows(&session, timeline, room);

                if earlier {
                    if self.older()
                        && self.earlier_fits()
                        && let Some(hot) = self.mirrors.get_mut(&session)
                        && !hot.mirror.reading()
                        && !hot.projection_cut
                    {
                        hot.further = true;
                    }

                    let before = "before the history this window holds";
                    rows.insert(0, (format!("earlier… · {before}"), EARLIER.to_owned()));
                }
                if rows.is_empty() {
                    self.tell("there is no prompt to go back to yet");
                    return;
                }

                self.ask(command, None, rows);
            }
            // The row that says the conversation stands before the window:
            // the page before it is read, as the transcript's own control
            // reads it. `!` marks a jump the transcript confirmed.
            (Action::Timeline, Some(point)) => {
                if point == EARLIER {
                    self.earlier(&session);
                    return;
                }
                let to = point.strip_suffix('!').unwrap_or(&point);
                let to = to.rsplit_once(':').filter(|(of, _)| *of == session);
                let Some(to) = to.and_then(|(_, to)| to.parse::<Seq>().ok()) else {
                    self.tell_problem("not rewound: that is no point of the session shown");
                    return;
                };

                // The point must be one to go to: one the window places, that
                // changes something, and that no turn is between. What going
                // there puts in the draft is the person's own words, where a
                // prompt stands there: a call's row is no prompt to send
                // again, and the draft is left as it is.
                let draft = {
                    let timeline = self.current_mirror().history().timeline();
                    match point_at(timeline, to) {
                        Ok(at) => timeline.points()[at].prompt().map(str::to_owned),
                        Err(why) => {
                            let (severity, words) = why.said();

                            self.tell_as(severity, words.into());
                            return;
                        }
                    }
                };
                if self.current_mirror().status.is_some() {
                    self.tell("a turn runs: go back when it ends");
                    return;
                }

                // Nothing is lost by going back, so nothing is asked of a row
                // of the palette's own, as in the terminal: it goes at once.
                let draft = draft.unwrap_or_default();
                let Some(tag) = self.tagged("rewound", |tag| Up::Rewind {
                    tag,
                    session: session.clone(),
                    to,
                }) else {
                    return;
                };

                // The prompt leaves the transcript with the rewind, and is the
                // person's again once the session went back, and no earlier:
                // nothing of it goes into the draft before the record says so.
                self.rewinding = Some((tag, session, to, draft));
                self.tell(GOING_BACK);
            }

            (Action::Switch(Builtin::Agent), None) => {
                let (model, effort, max) = {
                    let runtime = &self.current_mirror().runtime;
                    (
                        runtime
                            .agent_model
                            .clone()
                            .unwrap_or_else(|| "profile's own".into()),
                        runtime
                            .agent_effort
                            .map(|effort| effort.label().to_owned())
                            .unwrap_or_else(|| "profile's own".into()),
                        runtime
                            .agent_max
                            .unwrap_or_else(|| runtime.agent_max_default.unwrap_or(32)),
                    )
                };
                let mut choices = vec![
                    (format!("model · {model}"), "model".to_owned()),
                    (format!("effort · {effort}"), "effort".to_owned()),
                    (format!("max · {max}"), "max".to_owned()),
                ];
                let mirror = self.current_mirror();
                if let Some(held) = glance.held.get(&Builtin::Agent) {
                    for name in held {
                        let (_, now) = lh_view::switch_state(mirror, Builtin::Agent, name);
                        choices.push((format!("{name} · {now}"), format!("toggle {name}")));
                    }
                }
                self.ask(command, None, choices);
            }
            (Action::Switch(Builtin::Agent), Some(arg)) => {
                if arg == "model" {
                    self.asking = self.models().map(|tag| (tag, command));
                } else if arg == "effort" {
                    let (now, pending) = {
                        let runtime = &self.current_mirror().runtime;
                        (
                            runtime.agent_effort,
                            runtime
                                .pending
                                .agent_effort
                                .filter(|pending| *pending != runtime.agent_effort),
                        )
                    };
                    let aside = |choice: Option<Effort>| {
                        if choice == now {
                            "now"
                        } else if pending == Some(choice) {
                            "next"
                        } else {
                            ""
                        }
                    };
                    let mut choices = vec![(
                        format!("profile's own{}", aside(None))
                            .trim_end()
                            .to_owned(),
                        "effort ".to_owned(),
                    )];
                    for effort in Effort::ALL {
                        let label = match aside(Some(effort)) {
                            "" => effort.label().to_owned(),
                            now => format!("{} · {now}", effort.label()),
                        };
                        choices.push((label, format!("effort {}", effort.label())));
                    }
                    self.ask(command, None, choices);
                } else if arg == "max" {
                    self.ask(
                        command,
                        Some("max ".to_owned()),
                        vec![("profile's own".to_owned(), "max ".to_owned())],
                    );
                    if let Some(ask) = self.ask.as_mut() {
                        ask.hint = Some("1 to 1024; empty for the profile's own");
                    }
                } else if let Some(rest) = arg.strip_prefix("model ") {
                    let change = Change {
                        agent_model: Some(rest.trim().to_owned()),
                        ..Change::default()
                    };
                    self.set(session, change);
                } else if let Some(rest) = arg.strip_prefix("effort ") {
                    let rest = rest.trim();
                    let effort = if rest.is_empty() || rest == "profile" {
                        Some(None)
                    } else if let Some(effort) = Effort::parse(rest) {
                        Some(Some(effort))
                    } else {
                        self.tell_problem(format!("there is no effort {rest}"));
                        None
                    };
                    if let Some(effort) = effort {
                        let change = Change {
                            agent_effort: Some(effort),
                            ..Change::default()
                        };
                        self.set(session, change);
                    }
                } else if let Some(rest) = arg.strip_prefix("max ") {
                    let rest = rest.trim();
                    let max = if rest.is_empty() {
                        Some(None)
                    } else {
                        match rest.parse::<u32>() {
                            Ok(max) if (1..=AGENT_MAX_LIMIT).contains(&max) => Some(Some(max)),
                            _ => {
                                self.tell_problem(format!(
                                    "not set: max must be 1 to {AGENT_MAX_LIMIT}, or empty for the profile's own"
                                ));
                                None
                            }
                        }
                    };
                    if let Some(max) = max {
                        let change = Change {
                            agent_max: Some(max),
                            ..Change::default()
                        };
                        self.set(session, change);
                    }
                } else if let Some(name) = arg.strip_prefix("toggle ") {
                    self.toggle_switch(session, Builtin::Agent, name.to_owned());
                } else if let Ok(max) = arg.trim().parse::<u32>()
                    && (1..=AGENT_MAX_LIMIT).contains(&max)
                {
                    let change = Change {
                        agent_max: Some(Some(max)),
                        ..Change::default()
                    };
                    self.set(session, change);
                } else if arg.trim().is_empty() {
                    self.tell_problem(format!(
                        "not set: max must be 1 to {AGENT_MAX_LIMIT}, or empty for the profile's own"
                    ));
                } else {
                    let change = Change {
                        agent_model: Some(arg.trim().to_owned()),
                        ..Change::default()
                    };
                    self.set(session, change);
                }
            }
            (Action::Switch(tool), None) => {
                let mirror = self.current_mirror();
                let held = glance
                    .held
                    .get(&tool)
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
                self.toggle_switch(session, tool, name);
            }

            (Action::Shell, None) => self.ask_shell(command),
            (Action::Shell, Some(text)) => self.move_shell(command, &session, &text),

            (Action::Recall, None) => {
                let tag = self.tagged("read", |tag| Up::Recall { tag });
                self.asking = tag.map(|tag| (tag, command));
            }
            (Action::Recall, Some(at)) => {
                let text = at.parse::<usize>().ok().and_then(|at| self.recall.get(at));
                self.insert = text.map(|prompt| prompt.text.clone());
            }

            (Action::Fork, _) => {
                if self.creating.is_some() {
                    self.tell_problem("a session is already being made");
                    return;
                }
                self.creating = self.tagged("forked", |tag| Up::Fork {
                    tag,
                    session,
                    archived: false,
                });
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
                self.tell(format!(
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
                | Action::EditContext
                | Action::Paste
                | Action::Attach
                | Action::Detach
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
                | Action::Review
                | Action::Stats,
                _,
            ) => {}
        }
    }

    /// Asks for, or takes, the profile, the effort and the shells of the
    /// session not made yet, from what the owner offers: an effort the profile
    /// does not allow is neither offered nor taken, and one chosen goes when a
    /// profile chosen after it does not allow it — as does a where held for a
    /// shell the new profile has not got.
    fn choose_fresh(&mut self, command: &'static Command, arg: Option<String>) {
        match (command.action, arg) {
            (Action::Profile, None) => {
                let now = self.fresh_profile().map(|offer| offer.name);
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
                    self.tell_problem(format!("there is no profile {profile}"));
                    return;
                };
                let shells = offer.shells.clone();
                let kept = self.fresh.picks.effort;

                self.fresh.picks.profile = Some(profile);

                let allowed = self.fresh_profile().map(|offer| {
                    kept.filter(|effort| efforts(&offer).contains(effort))
                        .filter(|&effort| Some(effort) != offer.effort)
                });
                self.fresh.picks.effort = allowed.flatten();

                // A shell the new profile has not got runs no command, so a
                // where held for it is nothing to start a session with.
                self.fresh.shells.retain(|name, _| shells.contains(name));
            }
            (Action::Model, None) => {
                self.asking = self.models().map(|tag| (tag, command));
            }
            (Action::Model, Some(model)) => {
                self.tell(match model.is_empty() {
                    true => "the next session runs on its profile's own model".into(),
                    false => format!("the next session runs on {model}"),
                });
                self.fresh.picks.model = Some(model).filter(|name| !name.is_empty());
                self.fresh.picks.effort = None;
            }
            (Action::Effort, None) => {
                let Some(offer) = self.fresh_profile() else {
                    return;
                };
                let now = self
                    .fresh
                    .picks
                    .effort
                    .or(offer.effort)
                    .unwrap_or(Effort::Default);
                let choices = efforts(&offer).iter().map(|&effort| {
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
                let effort =
                    Effort::parse(&label).filter(|effort| efforts(&offer).contains(effort));
                let Some(effort) = effort else {
                    self.tell_problem(format!("{} takes no effort {label}", offer.name));
                    return;
                };
                let default = offer.effort.unwrap_or(Effort::Default);

                // The profile's own effort is what no choice gives.
                self.fresh.picks.effort = Some(effort).filter(|&effort| effort != default);
            }
            (Action::Shell, None) => {
                if !self.fresh_shells().is_empty() {
                    self.ask_where(command, String::new());
                }
            }
            (Action::Shell, Some(text)) => {
                let shells = self.fresh_shells();
                let names = (shells.iter()).map(String::as_str);
                // With nothing to name, the notice above already said why.
                let Some(launch) = lh_view::settings::launch(names, &text) else {
                    return;
                };
                // Nothing after its name is no where asked for: asked again,
                // with the name kept in the field.
                let [target] = launch.words.as_slice() else {
                    let held = format!("{} ", launch.name);

                    return self.ask_where(command, held);
                };

                self.fresh.shells.insert(launch.name, target.clone());
                self.tell("the next session starts there");
            }
            _ => {}
        }
    }

    /// The shells a session not made yet could move: those of the profile it
    /// would be of. Why there are none to name is said in the notice, since
    /// nothing held is a change nobody was told of.
    fn fresh_shells(&mut self) -> Vec<String> {
        let read = self.fresh_profile().map(|offer| (offer.name, offer.shells));
        let Some((profile, shells)) = read else {
            self.tell_problem("not held: the profiles are not read yet");

            return Vec::new();
        };
        if shells.is_empty() {
            self.tell_problem(format!("{profile} has no shell"));
        }

        shells
    }

    /// What the session not made yet is to be of: the profile chosen, else the
    /// owner's default, which it lists first. A model chosen takes the place of
    /// the profile's, and what it offers is said once a session runs on it.
    pub(super) fn fresh_profile(&self) -> Option<Offer> {
        let picks = &self.fresh.picks;
        let chosen = picks.profile.as_deref();
        let chosen = chosen.and_then(|name| self.profiles.iter().find(|offer| offer.name == name));
        let mut offer = chosen.or(self.profiles.first())?.clone();

        if picks.model.is_some() {
            offer.efforts = None;
            offer.effort = None;
            offer.context_tokens = None;
        }

        Some(offer)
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
            self.tell_problem(format!("{}: there is nothing to choose", command.name));
            return;
        }
        self.ask = Some(Ask {
            name: command.name,
            text,
            choices,
            hint: None,
        });
    }

    /// Asks the person to confirm going back to the point `to` of the
    /// session shown: the one the palette's own `timeline` asks, said once
    /// for both it and a prompt of the transcript. `text` is what was
    /// written at the point, where a prompt stood there.
    pub(super) fn rewind_confirm(&mut self, session: &str, to: Seq, text: Option<&str>) {
        let Some(command) = COMMANDS
            .iter()
            .find(|command| command.action == Action::Timeline)
        else {
            self.tell_problem("not rewound: there is no timeline command");
            return;
        };
        let what = match text {
            Some(text) => format!("back to before: {}", shortened(text)),
            None => "back to where that branch ended".into(),
        };
        let sure = (what, format!("{session}:{to}!"));

        self.ask(command, None, vec![sure]);
    }

    /// Asks which of the prompts written before goes into the draft.
    pub(super) fn recalled(&mut self, command: &'static Command, mut prompts: Vec<Recalled>) {
        prompts.truncate(CHOICES_MOST);
        let choices = prompts.iter().enumerate();
        let choices = choices.map(|(at, prompt)| (recalled_row(prompt), at.to_string()));
        self.ask(command, None, choices.collect());
        self.recall = prompts;
    }

    /// Turns `name` of `tool` the other way for `session`.
    fn toggle_switch(&mut self, session: String, tool: Builtin, name: String) {
        let (effective_on, _) = lh_view::switch_state(self.current_mirror(), tool, &name);
        let switch = Switch {
            tool,
            name,
            on: !effective_on,
        };
        let change = Change {
            switch: Some(switch),
            ..Change::default()
        };
        self.set(session, change);
    }

    /// Changes what `session` is set to, and says where a change has to wait
    /// for its next request.
    fn set(&mut self, session: String, change: Change) {
        let deferred = change.deferred();
        let defers = self.current_mirror().runtime.defers_settings;
        let sent = self.tagged("updated", |tag| {
            Change::into_up(change.clone(), session.clone(), tag)
        });

        if let Some(tag) = sent {
            self.fresh.picks.ask(tag, &session, &change);
        }
        if sent.is_some() && deferred && defers {
            self.tell("taken on the next request");
        }
    }

    /// Asks where one of the session's shells is to run its commands from.
    ///
    /// It offers no rows to choose: the palette runs the row its filter has
    /// left chosen when return is pressed, which would take the directory the
    /// person typed away before it reached the command. What to write is the
    /// command's own words, which the page reads beside the name.
    fn ask_shell(&mut self, command: &'static Command) {
        if !self.shown() {
            return self.not_answered(command);
        }
        if lh_view::effective_shells(self.current_mirror()).is_empty() {
            self.tell(lh_view::settings::NO_SHELL);
            return;
        }

        self.ask_where(command, String::new());
    }

    /// The session shown has sent no glance yet, so nothing is known of what
    /// it runs or where: waiting is the person's, and the ask would open on
    /// a shell that only looks absent.
    fn not_answered(&mut self, command: &Command) {
        self.tell_problem(format!(
            "{}: the session has not answered yet",
            command.name
        ));
    }

    /// Asks where a shell is to run, with `held` in the field to begin with:
    /// its own words say what it takes, because it lists nothing to choose.
    fn ask_where(&mut self, command: &'static Command, held: String) {
        self.ask(command, Some(held), Vec::new());
        if let Some(ask) = self.ask.as_mut() {
            ask.hint = Some(SHELL_WHERE);
        }
    }

    /// Moves one of the session's shells to run where `text` says, in the
    /// words the terminal's own command takes, which it reads the same way.
    ///
    /// A shell named with nothing after it is asked again for, with its name
    /// kept in the field: a row of the settings chose it, and the field it
    /// opens should still say which shell it was. The terminal answers the
    /// same words by running the shell's record again where it runs.
    fn move_shell(&mut self, command: &'static Command, session: &str, text: &str) {
        if !self.shown() {
            return self.not_answered(command);
        }
        let shells = lh_view::effective_shells(self.current_mirror());
        let names = (shells.iter()).map(|shell| shell.name.as_str());
        let Some(launch) = lh_view::settings::launch(names, text) else {
            self.tell(lh_view::settings::NO_SHELL);
            return;
        };
        if launch.words.is_empty() {
            let held = format!("{} ", launch.name);
            return self.ask_where(command, held);
        }

        let change = Change {
            shell: Some(launch),
            ..Change::default()
        };
        self.set(session.to_owned(), change);
    }

    /// Refreshes the context of `session` now.
    fn compact(&mut self, session: String) {
        let runtime = &self.current_mirror().runtime;
        let defers = runtime.can_compact && runtime.defers_settings;
        if self
            .tagged("compacted", |tag| Up::Compact { tag, session })
            .is_some()
            && defers
        {
            self.tell("compacts on the next request");
        }
    }

    /// Takes the latest queued prompt back into the draft.
    fn withdraw(&mut self, session: String) {
        if self.connection != Connection::Online {
            self.tell_problem("not withdrawn: there is no connection");
            return;
        }
        let Some(hot) = self.mirrors.get_mut(&session) else {
            return;
        };
        let Some(last) = hot.mirror.glance.queue.last() else {
            self.tell("there is no queued prompt to withdraw");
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
    cut(text, LABEL_MOST)
}

/// The first line of `text`, within `most` bytes, and that it was cut.
fn cut(text: &str, most: usize) -> String {
    let line = text.lines().next().unwrap_or_default();
    let shown = prefix(line, most);

    if shown.len() < line.len() {
        format!("{shown}…")
    } else {
        shown.to_owned()
    }
}

/// Why going to the point `to` of `timeline` is no way back, or which point
/// that is. The palette's rows and the transcript's control keep one rule, so
/// that neither offers a jump the other refuses.
///
/// Every point that names the state is asked, not the first of them alone.
/// That is defensive: no log written today gives two points one `to` — a
/// prompt sent where a branch ended takes that end's row rather than standing
/// beside it — and the walk is what keeps a jump open where one was written
/// that did.
/// Why a point of the timeline is not one to go back to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Unplaced {
    /// The conversation stands there already: going back changes nothing.
    Here,
    /// The session holds no such point, or the window cannot place it.
    Unknown,
}

impl Unplaced {
    /// How this refusal reads, and what it says of itself.
    pub(super) fn said(&self) -> (Severity, &'static str) {
        match self {
            Self::Here => (Severity::Info, "already here"),
            Self::Unknown => (
                Severity::Problem,
                "not rewound: that is no point of the session shown",
            ),
        }
    }
}

pub(super) fn point_at(timeline: &Timeline, to: Seq) -> Result<usize, Unplaced> {
    let mut why = Unplaced::Unknown;

    for (at, point) in timeline.points().iter().enumerate() {
        if point.to != to {
            continue;
        }
        // A point the window cannot place is no state to go back to: what
        // going there leaves is not for it to say.
        if !timeline.placed(at) {
            continue;
        }
        // The point the conversation is on changes nothing, and neither does
        // the one on the way to it.
        if timeline.here(at) || timeline.tip() == Some(at) {
            why = Unplaced::Here;
            continue;
        }

        return Ok(at);
    }

    Err(why)
}

/// The rows of the timeline, as the tree the points make: a prompt under the
/// state it was sent from, the calls of a reply under the prompt that made
/// them, and where a branch ended under the last of them, oldest first and
/// set in by how deep they stand. A point `point_at` refuses is no row: going
/// there changes nothing, or the window cannot say what it would leave. The
/// list is given room for `room` rows, and says which ones it keeps.
fn timeline_rows(session: &str, timeline: &Timeline, room: usize) -> Vec<(String, String)> {
    let points = timeline.points();
    let rows: Vec<(usize, String)> = (points.iter().enumerate())
        .filter(|(index, point)| point_at(timeline, point.to) == Ok(*index))
        .map(|(index, point)| {
            let (name, about, went) = lh_view::point_words(point, false);
            let said: Vec<String> = [name, about, went]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect();
            let said = said.join(" · ");
            // A call row names the prompt it answers: a list set in by depth
            // has no branch to read it from where that prompt is off the
            // rows the page has room for.
            let said = match point.call().is_some() {
                true => match point
                    .parent
                    .and_then(|parent| points.get(parent))
                    .and_then(|parent| parent.prompt())
                {
                    Some(prompt) => format!("{} › {said}", cut(prompt, PROMPT_MOST)),
                    None => said,
                },
                false => said,
            };

            // What the row shows is what it is told apart by: two prompts that
            // differ past the cut read as one row here, and are told apart by
            // the order they were written in.
            (index, shortened(&said))
        })
        .collect();

    let totals: Vec<usize> = (rows.iter())
        .map(|(_, said)| (rows.iter()).filter(|(_, row)| row == said).count())
        .collect();
    let mut told: BTreeMap<String, usize> = BTreeMap::new();
    let rows: Vec<(usize, String)> = (rows.iter().zip(totals))
        .map(|((index, said), total)| {
            let said = match total {
                1 => said.clone(),
                _ => {
                    let nth = told.entry(said.clone()).or_insert(0);
                    *nth += 1;

                    format!("{said} ({} of {total})", *nth)
                }
            };

            (*index, said)
        })
        .collect();
    let near = timeline.current().or_else(|| timeline.tip());
    let rows = spent(rows, room, near);

    (rows.into_iter())
        .map(|(index, said)| {
            let point = &points[index];
            let nest = NEST.repeat(point.depth.min(NEST_MOST));

            (format!("{nest}{said}"), format!("{session}:{}", point.to))
        })
        .collect()
}

/// What a list with room for `room` rows keeps of `rows`, which are in the
/// order they were written, and which `near` is the point the conversation
/// stands nearest of: the newest rows, and the ones nearest that point where
/// it is further back. A branch a person went back to keeps the rows it can
/// go back along, even where a longer one was written after it; where both
/// sets are one, the newest fills the room there is.
fn spent(rows: Vec<(usize, String)>, room: usize, near: Option<usize>) -> Vec<(usize, String)> {
    let len = rows.len();
    if len <= room {
        return rows;
    }
    let half = room / 2;
    let near = near.and_then(|point| (rows.iter()).rposition(|(at, _)| *at <= point));
    // The point the conversation stands on is with the newest rows: they are
    // what is kept, as many as there is room for.
    let Some(near) = near.filter(|near| *near < len - room) else {
        return (rows.into_iter()).skip(len - room).collect();
    };
    let head = len - (room - half);
    let around = near.saturating_sub(half.saturating_sub(1))..(near + 1).min(head);

    (rows.into_iter().enumerate())
        .filter(|(at, _)| around.contains(at) || *at >= head)
        .map(|(_, row)| row)
        .collect()
}

/// A prompt written before, in one row: its first line, and that nothing
/// ever sent it where nothing did.
fn recalled_row(prompt: &Recalled) -> String {
    let row = shortened(&prompt.text);

    match prompt.unsent {
        true => format!("{row} · unsent"),
        false => row,
    }
}

/// The efforts a session of `offer` can run at: those the owner read from its
/// profile, else, where it could not read them, every effort, and making the
/// session says what is wrong.
pub(super) fn efforts(offer: &Offer) -> &[Effort] {
    offer.efforts.as_deref().unwrap_or(&Effort::ALL)
}
