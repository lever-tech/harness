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
    /// The command that what is typed is for, when the text is the choice.
    pub(super) text: Option<Action>,
    /// It lists the sessions, and is kept up to what is known of them.
    pub(super) sessions: bool,
    /// It lists the session's lines, from this record on: see `search`.
    pub(super) search: Option<Seq>,
    /// It lists what the session holds of this tool, each as it is now,
    /// and stays open for the next one to turn.
    pub(super) held: Option<&'static str>,
}

#[derive(Clone)]
pub(super) enum Choice {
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

fn listed(title: &str, items: Vec<Item<Choice>>) -> Stage {
    Stage {
        menu: Menu::new(title, items),
        text: None,
        sessions: false,
        search: None,
        held: None,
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
                    items.push(item(
                        &keys,
                        command.about,
                        place.into(),
                        Choice::Run(command),
                    ));
                }
            }
        }

        listed("keys", items)
    }

    /// The stage that asks for what `command` needs, if it needs anything.
    pub(super) fn argument(&self, command: &Command) -> Option<Stage> {
        let typed = |title: &str, text: &str| Stage {
            menu: Menu::new(title, Vec::new()).typed(text),
            text: Some(command.action),
            sessions: false,
            search: None,
            held: None,
        };
        let glance = &self.view.mirror.glance;

        Some(match (command.argument, command.action) {
            (Argument::None, _) => return None,

            // There is nobody to tell.
            (_, Action::Explain) if self.view.question().is_none() => return None,

            (Argument::Text, Action::Name) => typed("name", glance.name.as_deref().unwrap_or("")),
            (Argument::Text, Action::Explain) => Stage {
                menu: Menu::new("deny · what to do instead", Vec::new()).multiline(),
                ..typed("", "")
            },
            (Argument::Text, Action::Compact) => Stage {
                menu: Menu::new(&format!("{} · {}", command.name, command.about), Vec::new())
                    .multiline(),
                ..typed("", "")
            },

            // The words typed say where the shell runs: the session's
            // shells are listed, each with what it runs commands through now.
            (Argument::Text, Action::Shell) => {
                let shell = |shell: &Shell| {
                    let choice = Choice::Shell(shell.name.clone());

                    item(&shell.name, &shell.display(), String::new(), choice)
                };
                let items = glance.shells.iter().map(shell).collect();
                let asks = "shell · a shell, then where it runs, such as a directory";

                Stage {
                    menu: Menu::new(asks, items).typed(""),
                    ..typed("", "")
                }
            }
            (Argument::Text, _) => typed(&format!("{} · {}", command.name, command.about), ""),

            (Argument::Effort, _) => {
                let now = glance.effort.unwrap_or(Effort::Default);
                let items = Effort::ALL.map(|effort| {
                    let aside = if effort == now { "now" } else { "" };

                    item(effort.label(), "", aside.into(), Choice::Effort(effort))
                });

                listed("effort", items.into())
            }

            // What the grant holds of the tool, each as it is now. With
            // nothing held there is nothing to ask.
            (Argument::Held, Action::Switch(tool)) => {
                let asks = format!("{tool} · off for this conversation, or on again");

                Stage {
                    held: Some(tool),
                    ..listed(&asks, self.held(tool)?)
                }
            }
            (Argument::Held, _) => return None,

            // From the history, the block the cursor is on is the point.
            (Argument::Point, _) => match self.point().filter(|_| self.menus.is_empty()) {
                Some((to, draft)) => rewind_confirm(to, draft),
                None => {
                    let mut items = Vec::new();
                    prompts(self.view.mirror.history().nodes(), &mut items);
                    items.reverse();

                    if items.is_empty() {
                        return None;
                    }
                    listed("rewind · to before a prompt", items)
                }
            },
        })
    }

    /// What the grant holds of `tool`, each as it is now and with the
    /// switch that turns it the other way. Nothing held is nothing to list.
    fn held(&self, tool: &str) -> Option<Vec<Item<Choice>>> {
        let glance = &self.view.mirror.glance;
        let held = glance.held.get(tool).filter(|held| !held.is_empty())?;
        let off = |name: &String| glance.off.get(tool).is_some_and(|off| off.contains(name));

        let items = held.iter().map(|name| {
            let aside = if off(name) { "off" } else { "on" };
            let switch = Switch {
                tool: tool.to_owned(),
                name: name.clone(),
                on: off(name),
            };

            item(name, "", aside.into(), Choice::Switch(switch))
        });

        Some(items.collect())
    }

    /// The session said something: an open list of what it holds says how
    /// each is now. The cursor stays on the one it was on.
    pub(super) fn reheld(&mut self) {
        let tool = self.menus.last().and_then(|stage| stage.held);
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

        // A command's name and a space, as one types a command: what
        // follows is its argument.
        let named = matches!(
            stage.menu.chosen(),
            Some(Choice::Run(command))
                if command.argument != Argument::None && command.name == stage.menu.query()
        );
        if named && key == Key::new(Code::Char(' ')) {
            return self.choose(intents);
        }

        stage.menu.key(key);

        // What names no file was never a mention, and a space ends a
        // name: it is the draft's, as it was typed.
        let ended = key == Key::new(Code::Char(' ')) || stage.menu.chosen().is_none();

        if stage.text == Some(Action::Load) && ended {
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
        let chosen = chosen.filter(|_| !(typed && stage.text == Some(Action::Shell)));

        if let (Some(action), None) = (stage.text, &chosen) {
            let text = stage.menu.query().trim().to_owned();

            self.menus.clear();
            return self.say(action, text, intents);
        }

        match chosen {
            Some(Choice::Run(command)) => self.run(command, intents),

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
                let action = stage.text.unwrap_or(Action::New);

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

                let key = self.keyed(|session, key| Up::Rewind { session, key, to }, intents);
                self.view.rewinding = draft.map(|draft| (key, draft));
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

            // The query leaves nothing to choose.
            None => {}
        }
    }

    /// Runs a command chosen in the menu. One that opens no further stage
    /// closes the menu.
    fn run(&mut self, command: &'static Command, intents: &mut Vec<Intent>) {
        let open = self.menus.len();

        self.did(command, intents);

        match self.argument(command) {
            Some(stage) => self.menus.push(stage),
            None => self.act(command.action, intents),
        }

        // The owner knows which profiles there are. Until it has said, and
        // for one it does not list, the profile is what is typed.
        if matches!(command.action, Action::New | Action::Profile) {
            self.tag += 1;
            intents.push(Intent::Send(Up::Profiles { tag: self.tag }));
        }

        if self.menus.len() <= open {
            self.menus.clear();
        }
    }

    /// The owner's profiles have come: the stage that asks for one lists
    /// them, under what was typed meanwhile.
    pub(super) fn offer(&mut self, profiles: Vec<String>) {
        let asks = |stage: &&mut Stage| {
            let action = stage.text;

            matches!(action, Some(Action::New | Action::Profile))
        };
        let Some(stage) = self.menus.iter_mut().find(asks) else {
            return;
        };

        // Where the session's own profile is asked for, the one it has
        // is said.
        let now = match stage.text {
            Some(Action::Profile) => self.view.mirror.glance.profile.as_str(),
            _ => "",
        };

        let items = profiles
            .into_iter()
            .map(|name| {
                let aside = if name == now { "now" } else { "" };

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
                let compact = |session, key| Up::Compact {
                    session,
                    key,
                    focus: text,
                };
                self.keyed(compact, intents);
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

            Action::Explain => self.answer(Approval::Deny, text, intents),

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

    /// Sends what `up` makes under the next key, and says which it was.
    pub(super) fn keyed(
        &mut self,
        up: impl FnOnce(String, u64) -> Up,
        intents: &mut Vec<Intent>,
    ) -> u64 {
        self.key += 1;
        intents.push(Intent::Send(up(self.view.session.clone(), self.key)));

        self.key
    }

    /// Asks for a shell of the session to run where the rest of `text` says:
    /// the shell `text` begins with the name of, else the first. With nothing
    /// to read, the shell runs where it did when the session began.
    fn launch(&mut self, text: &str, intents: &mut Vec<Intent>) {
        let shells = &self.view.mirror.glance.shells;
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
        // A name or an effort asked for during a turn is taken at its end:
        // the session refuses the rest then, and says so.
        let waits = change.name.is_some() || change.effort.is_some();

        if waits && self.view.mirror.status.is_some() {
            self.tell("taken when this turn ends".into());
        }

        let set = |session, key| Up::Set {
            session,
            key,
            name: change.name,
            effort: change.effort,
            profile: change.profile,
            shell: change.shell,
            switch: change.switch,
        };
        self.keyed(set, intents);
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

/// Every prompt the model got, in the order of the history.
fn prompts(nodes: &[Node], items: &mut Vec<Item<Choice>>) {
    for node in nodes {
        if let Kind::User(said) = &node.kind
            && let Some(text) = written(said)
            && let Some(to) = node.id.seq.checked_sub(1)
        {
            let point = Choice::Point {
                to,
                draft: Some(text.clone()),
                sure: false,
            };
            items.push(item(&text, "", String::new(), point));
        }

        prompts(&node.children, items);
    }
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
