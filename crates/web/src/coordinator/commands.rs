//! The palette: the terminal's named commands a page can run, each by name.
//!
//! A command that needs something first is answered by an [`Ask`]: what
//! the person may type or choose, each choice the value it runs with.

use super::{Connection, Coordinator, RECALL_MOST};
use crate::state::Ask;
use lh_core::{conversation::Message, model::Effort, record::Switch};
use lh_session::{
    history::{Kind, Node},
    protocol::Up,
    record::Seq,
};
use lh_view::{
    command::{Action, COMMANDS, Command},
    roster::label,
};

/// The characters of a choice's label: a row of the palette.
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
        let global = matches!(
            command.action,
            Action::Sessions | Action::New | Action::Before | Action::Zoom(_)
        );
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
            (Action::Profile | Action::New, None) => {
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
            (Action::New, Some(profile)) => self.create(profile, String::new()),

            (Action::Effort, None) => {
                let efforts =
                    Effort::ALL.map(|effort| (effort.label().into(), effort.label().into()));
                self.ask(command, None, efforts.into());
            }
            (Action::Effort, Some(label)) => match Effort::parse(&label) {
                Some(effort) => self.set(session, None, Some(effort), None, None),
                None => self.notice = Some(format!("there is no effort {label}")),
            },

            (Action::Rewind, None) => {
                let mut points = Vec::new();
                prompts(self.current_mirror().history().nodes(), &mut points);
                points.reverse();
                points.truncate(RECALL_MOST);
                self.ask(command, None, points);
            }
            // A point is chosen, then confirmed: `!` marks the confirmation.
            (Action::Rewind, Some(to)) => match (to.strip_suffix('!'), to.parse::<Seq>()) {
                (Some(sure), _) if let Ok(to) = sure.parse::<Seq>() => {
                    self.tagged("rewound", |tag| Up::Rewind { tag, session, to });
                }
                (None, Ok(_)) => {
                    let sure = ("back to before this prompt".into(), format!("{to}!"));
                    self.ask(command, None, vec![sure]);
                }
                _ => self.notice = Some("not rewound: that is not a record number".into()),
            },

            (Action::Switch(tool), None) => {
                let off = glance.off.get(tool);
                let held = glance.held.get(tool).into_iter().flatten().map(|name| {
                    let now = if off.is_some_and(|off| off.contains(name)) {
                        "off"
                    } else {
                        "on"
                    };
                    (format!("{name} · {now}"), name.clone())
                });
                let held = held.collect();
                self.ask(command, None, held);
            }
            (Action::Switch(tool), Some(name)) => {
                let on = glance.off.get(tool).is_some_and(|off| off.contains(&name));
                let switch = Switch {
                    tool: tool.into(),
                    name,
                    on,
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

            (Action::Sessions, _) => self.show(None),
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
            (Action::Zoom(_), _) => {
                self.zoom = self.zoom.next();
                self.blocks_dirty = true;
                self.notice = Some(format!(
                    "zoom: {} ({})",
                    self.zoom.name(),
                    self.zoom.about()
                ));
            }

            // Not offered: the terminal's own, or only a key's.
            (
                Action::Send
                | Action::Newline
                | Action::Clear
                | Action::Edit
                | Action::Shell
                | Action::Waiting(_)
                | Action::Palette
                | Action::Help
                | Action::Focus(_)
                | Action::Quit
                | Action::Copy
                | Action::Read
                | Action::Search
                | Action::Again(_)
                | Action::Step(_)
                | Action::Scroll(_)
                | Action::Prompt(_)
                | Action::Open
                | Action::Close
                | Action::Toggle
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

    /// Asks the person what `command` needs: text, or one of `choices`.
    pub(super) fn ask(
        &mut self,
        command: &'static Command,
        text: Option<String>,
        choices: Vec<(String, String)>,
    ) {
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
        prompts.truncate(RECALL_MOST);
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
        self.tagged("updated", |tag| Up::Set {
            tag,
            session,
            name,
            effort,
            profile,
            shell: None,
            switch,
        });
    }

    /// Summarizes the context of `session` now.
    fn compact(&mut self, session: String, focus: String) {
        let focus = Some(focus.trim().to_owned()).filter(|text| !text.is_empty());
        if focus
            .as_ref()
            .is_some_and(|text| text.len() > lh_core::conversation::PROMPT_LIMIT)
        {
            self.notice = Some("not compacted: the focus is longer than a prompt may be".into());
            return;
        }
        self.tagged("compacted", |tag| Up::Compact {
            tag,
            session,
            focus,
        });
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
        let Some(last) = hot.tracked.mirror().glance.queue.last() else {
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

/// The points before each prompt, labelled with what the person wrote.
fn prompts(nodes: &[Node], points: &mut Vec<(String, String)>) {
    for node in nodes {
        if let Kind::User(said) = &node.kind
            && let Some(text) = said.content.as_deref()
            && let Some(to) = node.id.seq.checked_sub(1)
        {
            let written = Message::written(text, said.own);
            points.push((shortened(written), to.to_string()));
        }
        prompts(&node.children, points);
    }
}

/// What a row shows of `text`: its first line, as much as fits.
fn shortened(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default();

    match line.char_indices().nth(LABEL_MOST) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line.to_owned(),
    }
}
