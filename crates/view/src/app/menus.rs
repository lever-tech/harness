//! What the app lists in the menu, and what it does with the choice.
//!
//! A chosen command that needs something opens the next stage on top of the
//! one it was chosen in, so going back is one stage at a time. One that
//! needs nothing more runs, and the menu is gone.
use super::{App, Intent, along};
use crate::{
    command::{Action, Argument, COMMANDS, Command, Focus},
    menu::{Item, Menu},
    page,
};
use lh_core::{
    argv::Shell, conversation::Message, model::Effort, policy::Approval, record::Switch,
};
use lh_front::keys::{Code, Key};
use lh_session::{
    history::{Id, Kind, Node},
    protocol::{Launch, Up},
    record::Seq,
};

pub(super) struct Stage {
    pub(super) menu: Menu<Choice>,
    pub(super) kind: StageKind,
}

pub(super) enum StageKind {
    List,
    /// The command palette opened by typing `/` on an empty draft.
    SlashPalette,
    /// The command that what is typed is for, when the text is the choice.
    Text(Action),
    /// A denial note bound to the specific waiting approval that opened it.
    Explain {
        session: String,
        call: String,
    },
    /// It lists files of a mount to send along with the prompt.
    Load {
        inline: bool,
    },
    /// It lists the sessions, and is kept up to what is known of them.
    Sessions,
    /// It lists the session's lines, from `listed` on: see `search`.
    Search {
        listed: Seq,
    },
    /// It lists what the session holds of this tool, each as it is now,
    /// and stays open for the next one to turn.
    Held(&'static str),
}

#[derive(Clone)]
pub(super) enum Choice {
    /// A row that only informs, such as in help: pressing Enter does nothing.
    None,
    Run(&'static Command),
    Effort(Effort),
    Session(String),
    /// Line `line` of what the block `key` holds.
    Line {
        key: page::Key,
        line: usize,
    },
    /// This profile, for what the stage asks one for: a new session, or
    /// the session shown.
    Profile(String),
    /// This shell of the session, to run where what is typed says.
    Shell(String),
    /// This server or profile, turned the other way.
    Switch(Switch),
    /// This file of a mount, to send along.
    File(String),
    /// This text, into the draft.
    Text(std::sync::Arc<str>),
    /// Put this session away, from the list or the screen.
    Archive {
        session: String,
        listed: bool,
    },
    /// Delete this session, and its agents, from the list or the screen.
    Delete {
        session: String,
        listed: bool,
    },
    /// Go back to the context after record `to`. `draft` is the prompt that
    /// stood right after it, which comes back to be sent again. Nothing
    /// that loses work is one key away: only a point the person is `sure`
    /// of is gone back to.
    Point {
        to: Seq,
        draft: Option<String>,
        sure: bool,
    },
}

pub(super) fn item(name: &str, about: &str, aside: String, value: Choice) -> Item<Choice> {
    Item {
        name: name.into(),
        about: about.into(),
        aside,
        depth: 0,
        value,
    }
}

pub(super) fn listed(title: &str, items: Vec<Item<Choice>>) -> Stage {
    Stage {
        menu: Menu::new(title, items),
        kind: StageKind::List,
    }
}

impl App {
    /// Every command with a name, and the keys that reach it from where the
    /// person is.
    pub(super) fn palette(&self) -> Stage {
        let named = COMMANDS.iter().filter(|command| !command.name.is_empty());

        let items = named.map(|command| {
            let keys = self.keymap.keys(command, self.view.base).join(" · ");

            item(command.name, command.about, keys, Choice::Run(command))
        });

        listed("commands", items.collect())
    }

    /// The command palette opened by typing `/` on an empty draft.
    pub(super) fn slash_palette(&self) -> Stage {
        Stage {
            menu: self.palette().menu,
            kind: StageKind::SlashPalette,
        }
    }

    /// Every key, by where it is one. The keys come first: they are what
    /// is looked for, and what a narrow screen must not cut.
    pub(super) fn help(&self) -> Stage {
        let places = [
            (Focus::Composer, "in the draft"),
            (Focus::History, "in the history"),
            (Focus::Menu, "in a menu"),
            (Focus::Question, "at a question"),
        ];
        let mut items = Vec::new();

        for (focus, place) in places {
            for command in COMMANDS {
                let keys = self.keymap.keys(command, focus);

                if !keys.is_empty() {
                    let keys = keys.join(" · ");
                    items.push(item(&keys, command.about, place.into(), Choice::None));
                }
            }
        }

        listed("keys", items)
    }

    /// The stage that asks for what `command` needs, if it needs anything.
    pub(super) fn argument(&self, command: &Command) -> Option<Stage> {
        let stage = |menu| Stage {
            menu,
            kind: StageKind::Text(command.action),
        };
        let typed = |title: &str, text: &str| stage(Menu::new(title, Vec::new()).typed(text));
        let default_title = || format!("{} · {}", command.name, command.about);
        let glance = &self.view.mirror.glance;

        Some(match (command.argument, command.action) {
            (Argument::None, _) => return None,

            (Argument::Text, Action::Name) => typed("name", glance.name.as_deref().unwrap_or("")),
            (Argument::Text, Action::Explain) => {
                let (session, call) = self.waiting_target()?;
                let title = match lh_session::approvals::relative_child(&self.view.session, session)
                {
                    Some(child) => format!("deny {child} · what to do instead"),
                    None => "deny · what to do instead".into(),
                };

                Stage {
                    menu: Menu::new(&title, Vec::new()).multiline(),
                    kind: StageKind::Explain {
                        session: session.to_owned(),
                        call: call.to_owned(),
                    },
                }
            }
            (Argument::Text, Action::Compact) => {
                stage(Menu::new(&default_title(), Vec::new()).multiline())
            }

            // The words typed say where the shell runs: the session's
            // shells are listed, each with what it runs commands through now
            // and any staged target waiting for the next request.
            (Argument::Text, Action::Shell) => {
                let effective = self
                    .view
                    .mirror
                    .runtime
                    .pending
                    .shells
                    .as_deref()
                    .unwrap_or(&glance.shells);
                let shell = |shell: &Shell| {
                    let choice = Choice::Shell(shell.name.clone());
                    let next = shell.display();
                    let committed = glance.shells.iter().find(|s| s.name == shell.name);

                    match committed {
                        Some(committed) => {
                            let current = committed.display();
                            if next != current {
                                item(
                                    &shell.name,
                                    &format!("{current} → {next}"),
                                    "next".into(),
                                    choice,
                                )
                            } else {
                                item(&shell.name, &current, String::new(), choice)
                            }
                        }
                        None => item(&shell.name, &next, "next".into(), choice),
                    }
                };
                let items = effective.iter().map(shell).collect();
                let asks = "shell · a shell, then where it runs, such as a directory";

                stage(Menu::new(asks, items))
            }
            (Argument::Text, _) => typed(&default_title(), ""),

            (Argument::Effort, _) => {
                let now = glance.effort.unwrap_or(Effort::Default);
                let pending = self
                    .view
                    .mirror
                    .runtime
                    .pending
                    .effort
                    .map(|effort| effort.unwrap_or(Effort::Default));
                let offered = self
                    .view
                    .mirror
                    .runtime
                    .efforts
                    .as_deref()
                    .unwrap_or(&Effort::ALL);
                let pending = pending.filter(|&next| next != now);
                let items: Vec<_> = offered
                    .iter()
                    .copied()
                    .map(|effort| {
                        let aside = if effort == now {
                            "now"
                        } else if pending == Some(effort) {
                            "next"
                        } else {
                            ""
                        };

                        item(effort.label(), "", aside.into(), Choice::Effort(effort))
                    })
                    .collect();

                listed("effort", items)
            }

            // What the grant holds of the tool, each as it is now. With
            // nothing held there is nothing to ask.
            (Argument::Held, Action::Switch(tool)) => {
                let asks = format!("{tool} · off for this conversation, or on again");

                Stage {
                    menu: Menu::new(&asks, self.held(tool)?),
                    kind: StageKind::Held(tool),
                }
            }
            (Argument::Held, _) => return None,

            // From the history, the block the cursor is on is the point.
            (Argument::Point, _) => match self.point().filter(|_| self.menus.is_empty()) {
                Some((to, draft)) => rewind_confirm(to, draft),
                None => {
                    let points = crate::prompts(self.view.mirror.history().nodes());
                    let items: Vec<_> = points
                        .into_iter()
                        .map(|(to, text)| {
                            let draft = Some(text.to_owned());
                            let point = Choice::Point {
                                to,
                                draft,
                                sure: false,
                            };
                            item(text, "", String::new(), point)
                        })
                        .collect();

                    if items.is_empty() {
                        return None;
                    }
                    listed("rewind · to before a prompt", items)
                }
            },
        })
    }

    /// What the grant holds of `tool`, each as it is now (or staged for the
    /// next request) and with the switch that turns its effective state the
    /// other way. Nothing held is nothing to list.
    fn held(&self, tool: &str) -> Option<Vec<Item<Choice>>> {
        let held = self
            .view
            .mirror
            .glance
            .held
            .get(tool)
            .filter(|held| !held.is_empty())?;

        let items = held.iter().map(|name| {
            let (effective_on, aside) = crate::switch_state(&self.view.mirror, tool, name);
            let switch = Switch {
                tool: tool.to_owned(),
                name: name.clone(),
                on: !effective_on,
            };

            item(name, "", aside.into(), Choice::Switch(switch))
        });

        Some(items.collect())
    }

    /// The session said something: an open list of what it holds says how
    /// each is now. The cursor stays on the one it was on.
    pub(super) fn reheld(&mut self) {
        let tool = self.menus.last().and_then(|stage| match stage.kind {
            StageKind::Held(tool) => Some(tool),
            _ => None,
        });
        let items = tool.and_then(|tool| self.held(tool));

        let (Some(stage), Some(items)) = (self.menus.last_mut(), items) else {
            return;
        };

        stage.menu.relist(
            items,
            |a, b| matches!((a, b), (Choice::Switch(a), Choice::Switch(b)) if a.name == b.name),
        );
    }

    /// The point the history's cursor stands for: before a prompt, which
    /// comes back to the draft, and after anything else.
    fn point(&self) -> Option<(Seq, Option<String>)> {
        if self.view.base != Focus::History {
            return None;
        }

        let id = match self.view.outline.cursor()? {
            page::Key::Node(id) | page::Key::Footer(id) => id,
            _ => return None,
        };
        let node = find(self.view.mirror.history().nodes(), id)?;

        let to = match &node.kind {
            Kind::User(said) => return Some((id.seq.checked_sub(1)?, written(said))),

            // Forward again: to the last of what the rewind left behind.
            Kind::Rewind { .. } => node.children.iter().map(last).max()?,

            _ => last(node),
        };

        Some((to, None))
    }

    /// A key no binding took, in the menu: it is typed.
    pub(super) fn typed(&mut self, key: Key, intents: &mut Vec<Intent>) {
        let Some(stage) = self.menus.last_mut() else {
            return;
        };
        let bound = key.for_binding();

        // A leading `/` on an empty draft opened the palette: pressing `/` or
        // Space before typing a command name lets paths like `/Users/...` or
        // literal `/ ` be typed naturally.
        if matches!(stage.kind, StageKind::SlashPalette) && stage.menu.query().is_empty() {
            let literal = if bound == Key::new(Code::Char('/')) {
                Some("/")
            } else if bound == Key::new(Code::Char(' ')) {
                Some("/ ")
            } else {
                None
            };

            if let Some(literal) = literal {
                self.menus.clear();
                self.write(literal);
                return;
            }
        }

        // A command's name and a space, as one types a command: what
        // follows is its argument.
        let named = matches!(
            stage.menu.chosen(),
            Some(Choice::Run(command))
                if command.argument != Argument::None && command.name == stage.menu.query()
        );
        if named && bound == Key::new(Code::Char(' ')) {
            return self.choose(intents);
        }

        stage.menu.key(key);

        // In an inline `@` mention, Space ends the token and inserts literal
        // text into the draft; zero-match letters stay open so Backspace can
        // fix typos in place. Explicit `/load` never auto-ejects.
        if matches!(stage.kind, StageKind::Load { inline: true })
            && bound == Key::new(Code::Char(' '))
        {
            let typed = format!("{}{}", along::SIGIL, stage.menu.query());

            self.menus.clear();
            self.write(&typed);
        }
    }

    /// Tab: on to the argument of a command that takes one, and otherwise
    /// the name of what the cursor is on.
    pub(super) fn complete(&mut self, intents: &mut Vec<Intent>) {
        let Some(stage) = self.menus.last_mut() else {
            return;
        };

        match stage.menu.chosen() {
            Some(Choice::Run(command)) if command.argument != Argument::None => {
                self.choose(intents);
            }
            _ => stage.menu.complete(),
        }
    }

    /// Activates the selected item; disclosure is handled before choosing.
    pub(super) fn choose(&mut self, intents: &mut Vec<Intent>) {
        let Some(stage) = self.menus.last() else {
            return;
        };

        // Where text is asked for, what is listed and chosen goes first:
        // the text is the choice only when it names nothing listed.
        let chosen = stage.menu.chosen().cloned();

        // A shell runs where any text says, a word of what is listed too: a
        // shell is chosen from the list only while nothing is typed.
        let typed = !stage.menu.query().trim().is_empty();
        let chosen =
            chosen.filter(|_| !(typed && matches!(stage.kind, StageKind::Text(Action::Shell))));

        if let StageKind::Explain { session, call } = &stage.kind
            && chosen.is_none()
        {
            let (session, call) = (session.clone(), call.clone());
            let text = stage.menu.query().trim().to_owned();
            let note = (!text.is_empty()).then_some(text);

            self.menus.clear();
            self.answer_target(session, call, Approval::Deny, note, intents);
            return;
        }

        let text_action = match stage.kind {
            StageKind::Text(action) => Some(action),
            StageKind::Load { inline: true } => Some(Action::Load),
            StageKind::Load { inline: false }
            | StageKind::Explain { .. }
            | StageKind::List
            | StageKind::SlashPalette
            | StageKind::Sessions
            | StageKind::Search { .. }
            | StageKind::Held(_) => None,
        };
        if let (Some(action), None) = (text_action, &chosen) {
            let text = stage.menu.query().trim().to_owned();

            self.menus.clear();
            return self.say(action, text, intents);
        }

        match chosen {
            Some(Choice::Run(command)) => {
                let open = self.menus.len();

                self.invoke(command, None, intents);

                if self.menus.len() <= open {
                    self.menus.clear();
                }
            }

            Some(Choice::Effort(effort)) => {
                self.menus.clear();

                let change = Change {
                    effort: Some(effort),
                    ..Change::default()
                };
                self.set(change, intents);
            }

            Some(Choice::Session(session)) => {
                self.show(&session);
                self.menus.clear();
            }

            Some(Choice::Line { key, line }) => {
                // The line chosen, not a word of what was typed: the block
                // may show more than one of them, and this is the one the
                // person read and went to.
                let chosen = self.source_line(key, line);

                self.sought = stage.menu.query().to_owned();
                self.menus.clear();
                self.reveal(key, chosen.as_deref());
            }

            Some(Choice::Profile(profile)) => {
                let action = match stage.kind {
                    StageKind::Text(action) => action,
                    _ => Action::New,
                };

                self.menus.clear();
                self.say(action, profile, intents);
            }

            Some(Choice::Shell(shell)) => {
                self.menus.clear();
                self.say(Action::Shell, shell, intents);
            }

            // The list stays for the next one, with all of it to see: what
            // was typed found this one. The session's word of the change
            // is what turns the row.
            Some(Choice::Switch(switch)) => {
                if let Some(stage) = self.menus.last_mut() {
                    stage.menu.clear();
                }

                let change = Change {
                    switch: Some(switch),
                    ..Change::default()
                };
                self.set(change, intents);
            }

            Some(Choice::Text(text)) => {
                self.menus.clear();
                self.write(&text);
            }

            Some(Choice::File(name)) => {
                // A name is a word of its own.
                let begins = self.view.composer.begins_word();
                let gap = if begins { "" } else { " " };

                self.menus.clear();
                self.write(&format!("{gap}{}{name} ", along::SIGIL));
            }

            Some(Choice::Point {
                to,
                draft,
                sure: false,
            }) => self.menus.push(rewind_confirm(to, draft)),

            Some(Choice::Point {
                to,
                draft,
                sure: true,
            }) => {
                self.menus.clear();

                let tag = self.tagged(|session, tag| Up::Rewind { tag, session, to }, intents);
                self.view.rewinding = draft.map(|draft| (tag, draft));
            }

            Some(Choice::Archive { session, listed }) => {
                if listed {
                    self.menus.pop();
                } else {
                    self.menus.clear();
                }

                self.tag += 1;
                intents.push(Intent::Send(Up::Archive {
                    tag: self.tag,
                    session,
                }));
            }

            Some(Choice::Delete { session, listed }) => {
                // The name it had when it was asked for, while it is still
                // known: only this request's own `Done` speaks of its files.
                let label = self.label(&session);

                if listed {
                    self.menus.pop();
                } else {
                    self.menus.clear();
                }

                self.tag += 1;
                self.deleting = Some((self.tag, label));
                intents.push(Intent::Send(Up::Delete {
                    tag: self.tag,
                    session,
                }));
            }

            // The query leaves nothing to choose, or the row only informs.
            Some(Choice::None) | None => {}
        }
    }

    /// The owner's profiles have come: the stage that asks for one lists
    /// them, under what was typed meanwhile.
    pub(super) fn offer(&mut self, profiles: Vec<String>) {
        let asks = |stage: &&mut Stage| {
            matches!(stage.kind, StageKind::Text(Action::New | Action::Profile))
        };
        let Some(stage) = self.menus.iter_mut().find(asks) else {
            return;
        };

        // Where the session's own profile is asked for, the one it has and any
        // staged change waiting for the next request are said.
        let (now, pending) = match stage.kind {
            StageKind::Text(Action::Profile) => (
                self.view.mirror.glance.profile.as_str(),
                self.view.mirror.runtime.pending.profile.as_deref(),
            ),
            _ => ("", None),
        };

        let pending = pending.filter(|&next| next != now);
        let items = profiles
            .into_iter()
            .map(|name| {
                let aside = if name == now {
                    "now"
                } else if pending == Some(name.as_str()) {
                    "next"
                } else {
                    ""
                };

                item(&name, "", aside.into(), Choice::Profile(name.clone()))
            })
            .collect();

        stage.menu.relist(
            items,
            |a, b| matches!((a, b), (Choice::Profile(a), Choice::Profile(b)) if a == b),
        );
    }

    /// What was typed for `action`.
    fn say(&mut self, action: Action, text: String, intents: &mut Vec<Intent>) {
        let text = Some(text).filter(|text| !text.is_empty());

        match action {
            Action::Compact => {
                if self.lost.is_none()
                    && self.view.mirror.runtime.can_compact
                    && self.view.mirror.runtime.defers_settings
                {
                    self.tell("compacts on the next request".into());
                }

                let compact = |session, tag| Up::Compact {
                    tag,
                    session,
                    focus: text,
                };
                self.tagged(compact, intents);
            }

            // No name is the name taken away.
            Action::Name => {
                let change = Change {
                    name: Some(text.unwrap_or_default()),
                    ..Change::default()
                };
                self.set(change, intents);
            }

            // No profile is the owner's default.
            Action::Profile => {
                let change = Change {
                    profile: Some(text.unwrap_or_default()),
                    ..Change::default()
                };
                self.set(change, intents);
            }

            Action::Shell => self.launch(&text.unwrap_or_default(), intents),

            // No profile is the owner's default.
            Action::New => self.create(text.unwrap_or_default(), intents),

            // No file is named so: it is text.
            Action::Load => {
                let typed = format!("{}{}", along::SIGIL, text.unwrap_or_default());

                self.write(&typed);
            }

            _ => {}
        }
    }

    /// Sends what `up` makes under the next tag, and says which it was.
    pub(super) fn tagged(
        &mut self,
        up: impl FnOnce(String, u64) -> Up,
        intents: &mut Vec<Intent>,
    ) -> u64 {
        self.tag += 1;
        intents.push(Intent::Send(up(self.view.session.clone(), self.tag)));

        self.tag
    }

    /// Asks for a shell of the session to run where the rest of `text` says:
    /// the shell `text` begins with the name of, else the first. With nothing
    /// to read, the shell runs where it did when the session began.
    fn launch(&mut self, text: &str, intents: &mut Vec<Intent>) {
        let shells = self
            .view
            .mirror
            .runtime
            .pending
            .shells
            .as_deref()
            .unwrap_or(&self.view.mirror.glance.shells);
        let (first, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));

        let (shell, word) = match shells.iter().find(|shell| shell.name == first) {
            Some(shell) => (Some(shell), rest.trim()),
            None => (shells.first(), text),
        };
        let Some(shell) = shell else {
            return self.tell("the session has no shell".into());
        };

        let launch = Launch {
            name: shell.name.clone(),
            words: Some(word.to_owned())
                .filter(|word| !word.is_empty())
                .into_iter()
                .collect(),
        };
        let change = Change {
            shell: Some(launch),
            ..Change::default()
        };
        self.set(change, intents);
    }

    /// Asks for the session's settings to change.
    pub(super) fn set(&mut self, change: Change, intents: &mut Vec<Intent>) {
        // Deferred changes asked for while a request or call runs apply at the next request.
        let deferred = change.effort.is_some()
            || change.profile.is_some()
            || change.shell.is_some()
            || change.switch.is_some();
        if self.lost.is_none() && deferred && self.view.mirror.runtime.defers_settings {
            self.tell("taken on the next request".into());
        }

        let set = |session, tag| Up::Set {
            tag,
            session,
            name: change.name,
            effort: change.effort,
            profile: change.profile,
            shell: change.shell,
            switch: change.switch,
        };
        self.tagged(set, intents);
    }
}

/// What of a session's settings is to change: the rest stays.
#[derive(Default)]
pub(super) struct Change {
    pub(super) name: Option<String>,
    pub(super) effort: Option<Effort>,
    pub(super) profile: Option<String>,
    pub(super) shell: Option<Launch>,
    pub(super) switch: Option<Switch>,
}

/// The one stage between a choice that loses something and taking it.
pub(super) fn confirm(
    title: &str,
    name: &str,
    about: &str,
    aside: String,
    choice: Choice,
) -> Stage {
    listed(title, vec![item(name, about, aside, choice)])
}

/// The one stage between a point and going back to it.
fn rewind_confirm(to: Seq, draft: Option<String>) -> Stage {
    let (name, about) = match draft {
        Some(_) => (
            "back to before this prompt",
            "it returns to the draft, and what came after leaves the context",
        ),
        None => ("back to here", "what came after leaves the context"),
    };
    let sure = Choice::Point {
        to,
        draft,
        sure: true,
    };

    confirm("rewind", name, about, String::new(), sure)
}

/// What the person wrote of a prompt: the files sent along with it are
/// read again when it is.
fn written(said: &Message) -> Option<String> {
    let text = said.content.as_deref()?;

    Some(Message::written(text, said.own).to_owned())
}

/// Find a history node by its stable identity.
pub(super) fn find(nodes: &[Node], id: Id) -> Option<&Node> {
    nodes.iter().find_map(|node| match node.id == id {
        true => Some(node),
        false => find(&node.children, id),
    })
}

/// The last record a node or anything under it was made from.
fn last(node: &Node) -> Seq {
    let under = node.children.iter().map(last);

    under.fold(node.id.seq, Seq::max)
}
