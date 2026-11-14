//! Keys and commands change the app, never the terminal directly.
use super::{App, Intent, REPEAT, along, menus, menus::Change, view::Sent};
use crate::{
    command::{Action, Command, Focus, Scroll, Way, Zooming},
    keys::Press,
    outline::{Glyph, Part, Step},
    page,
};
use lh_core::{argv::Argv, policy::Approval};
use lh_front::keys::{Code, Key};
use lh_session::{history::Kind, protocol::Up};

impl App {
    /// Gives a key to the command map or the focused editor.
    pub(super) fn key(&mut self, key: Key, intents: &mut Vec<Intent>) {
        self.notice = None;
        let armed = std::mem::take(&mut self.quit_armed);

        if armed && key == Key::control('c') {
            intents.push(Intent::Quit);
            return;
        }

        let focus = self.focus();

        if key == Key::control('c') && matches!(focus, Focus::Composer | Focus::History) {
            self.pending.clear();
        }

        match self.keymap.press(&mut self.pending, focus, key) {
            Press::Run { command, count } => {
                self.did(command, intents);

                // What a command needs first, the menu asks for.
                if let Some(stage) = self.argument(command) {
                    return self.menus.push(stage);
                }

                let moves = matches!(
                    command.action,
                    Action::Step(_) | Action::Scroll(_) | Action::Prompt(_) | Action::Again(_)
                );
                let times = if moves {
                    count.unwrap_or(1).min(REPEAT)
                } else {
                    1
                };

                for _ in 0..times {
                    self.act(command.action, intents);
                }
            }

            Press::More => {}

            Press::Miss => match self.focus() {
                // A command is typed as `/name`: on an empty draft the
                // slash opens the palette.
                Focus::Composer
                    if key == Key::new(Code::Char('/')) && self.view.composer.is_empty() =>
                {
                    self.menus.push(self.palette());
                }
                // And a file to send along as `@name`, where a word begins.
                Focus::Composer
                    if key == Key::new(Code::Char(along::SIGIL)) && self.mention(intents) => {}
                Focus::Composer => {
                    self.view.composer.key(key);
                    self.full();
                }
                Focus::Menu => self.typed(key, intents),
                Focus::History | Focus::Question => {}
            },
        }
    }

    /// Tells the owner that the person ran `command` here: it keeps how
    /// they work, to look back on. How they read and type is not told.
    pub(super) fn did(&self, command: &Command, intents: &mut Vec<Intent>) {
        if command.action.passes() {
            return;
        }

        let what = match command.name {
            "" => command.about,
            name => name,
        };
        intents.push(Intent::Send(Up::Did {
            session: self.view.session.clone(),
            what: what.into(),
        }));
    }

    /// Scrolls history without changing focus, asking for an earlier page at the top.
    pub(super) fn scroll(&mut self, lines: usize, way: Way) {
        let lines = isize::try_from(lines).unwrap_or(isize::MAX);
        match way {
            Way::On => self.view.outline.scroll(lines),
            Way::Back => {
                self.view.further |= self.view.outline.top() == 0;
                self.view.outline.scroll(-lines);
            }
        }
    }

    /// Runs a command after its arguments have been collected.
    pub(super) fn act(&mut self, action: Action, intents: &mut Vec<Intent>) {
        match action {
            Action::Send => {
                if self.view.composer.is_empty() {
                    return;
                }

                if launcher(self.view.composer.text()).is_some() {
                    return self.launch(intents);
                }

                // Nobody would take it: the draft stays the person's.
                if self.lost.is_some() {
                    self.tell("not sent: there is no connection to lh yet".into());
                    return;
                }

                let text = self.view.composer.take();
                let load = self.mentioned(&text);

                self.wrote(&text);

                self.key += 1;
                let sent = Sent {
                    key: self.key,
                    text,
                    load,
                };
                intents.push(Intent::Send(sent.prompt(&self.view.session)));

                self.view.sent = Some(sent);
                self.view.outline.follow();
            }

            Action::Newline => {
                self.view.composer.key(Key::new(Code::Enter));
                self.full();
            }

            Action::Edit => {
                let draft = self.view.composer.text().to_owned();

                intents.push(Intent::Edit(draft));
            }

            Action::Stop => {
                if self.focus() == Focus::Composer && !self.view.composer.is_empty() {
                    self.view.composer.take();
                } else if self.view.mirror.status.is_some() || !self.view.follows() {
                    // Whether a turn runs is not known before the session
                    // is followed: a stop with nothing to stop does no harm.
                    intents.push(Intent::Send(Up::Stop {
                        session: self.view.session.clone(),
                    }));
                } else {
                    self.tell("ctrl+c again leaves; the session goes on".into());
                    self.quit_armed = true;
                }
            }

            Action::Quit => intents.push(Intent::Quit),

            Action::Focus(focus) => self.view.base = focus,

            Action::Palette => self.menus.push(self.palette()),
            Action::Help => self.menus.push(self.help()),

            Action::Move(way) => {
                if let Some(stage) = self.menus.last_mut() {
                    stage.menu.step(way);
                }
            }
            Action::Choose => self.choose(intents),
            Action::Complete => self.complete(intents),
            Action::Back => {
                self.menus.pop();
            }

            Action::Step(step) => {
                // Stepping back at the top asks for what is before it.
                self.view.further |=
                    matches!(step, Step::Up | Step::First) && self.view.outline.top() == 0;

                self.view.outline.step(step);
                if step == Step::Last {
                    self.view.outline.follow();
                }
            }

            Action::Scroll(scroll) => {
                let (lines, way) = match scroll {
                    Scroll::Line(way) => (1, way),
                    Scroll::Half(way) => ((self.view.rows / 2).max(1), way),
                    Scroll::Page(way) => (self.view.rows.max(1), way),
                };
                self.scroll(lines, way);
            }

            Action::Prompt(way) => {
                let nodes = self.view.mirror.history().nodes();
                let blocks: Vec<_> = self
                    .view
                    .outline
                    .rows()
                    .iter()
                    .filter(|row| row.part == Part::Head(0))
                    .map(|row| row.key)
                    .collect();
                let at = blocks
                    .iter()
                    .position(|key| Some(*key) == self.view.outline.cursor());
                let prompt = |key: &&page::Key| match key {
                    page::Key::Node(id) => matches!(
                        menus::find(nodes, *id).map(|node| &node.kind),
                        Some(Kind::User(_))
                    ),
                    _ => false,
                };
                let to = match way {
                    Way::On => blocks.iter().skip(at.map_or(0, |at| at + 1)).find(prompt),
                    Way::Back => blocks[..at.unwrap_or(blocks.len())]
                        .iter()
                        .rev()
                        .find(prompt),
                };

                if let Some(key) = to {
                    self.view.outline.go(*key);
                } else if way == Way::Back {
                    self.view.further = true;
                }
            }

            Action::Copy => self.copy(intents),

            Action::Read => {
                if let Some(text) = self.selected() {
                    intents.push(Intent::Read(text));
                }
            }

            Action::Search => {
                let stage = self.search();
                self.menus.push(stage);
            }

            Action::Again(way) => self.again(way),

            Action::Toggle => {
                self.fold(None);
            }
            Action::Open => {
                self.fold(Some(Glyph::Closed));
            }
            Action::Close => {
                if !self.fold(Some(Glyph::Open)) {
                    self.view.outline.step(Step::Out);
                    self.lay();
                }
            }

            Action::Zoom(zooming) => {
                self.zoom = match zooming {
                    Zooming::Next => self.zoom.next(),
                    Zooming::Step(way) => self.zoom.step(way == Way::On),
                    Zooming::To(zoom) => zoom,
                };
                self.tell(format!("{}: {}", self.zoom.name(), self.zoom.about()));
                self.lay();
            }

            Action::Allow => self.answer(Approval::AllowOnce, None, intents),
            Action::Deny => self.answer(Approval::Deny, None, intents),
            Action::Later => self.view.deferred = self.view.question().map(str::to_owned),

            Action::Continue => {
                self.keyed(|session, key| Up::Continue { session, key }, intents);
            }

            Action::Sessions => self.menus.push(self.sessions()),
            Action::Before => self.before(),
            Action::Archive { listed } => self.archive(listed, intents),
            Action::Waiting(way) => self.waiting(way),

            // These say what they need in the menu, and run from there. A
            // rewind that is offered no menu has no point to go back to.
            Action::Rewind => self.tell("there is no prompt to go back to yet".into()),
            Action::Compact
            | Action::Name
            | Action::Effort
            | Action::Profile
            | Action::Explain
            | Action::New => {}

            Action::Shell => self.shell(),
            Action::Load => self.load(intents),
            Action::Recall => self.recall(),
        }
    }

    /// Puts what the session's commands run through in the draft, under
    /// the command's name: a word a line, as a profile's `shell` prints
    /// it. Sent, such a draft is the session's shell from then on.
    fn shell(&mut self) {
        let Some(shell) = &self.view.mirror.glance.shell else {
            return self.tell("the session is not read yet".into());
        };

        // A draft is the person's: nothing takes its place.
        if !self.view.composer.is_empty() {
            let why = "the shell goes in the draft: send or clear this one first";

            return self.tell(why.into());
        }

        let draft = format!("{SHELL}\n{}", shell.words().join("\n"));

        // What such a draft is, its border says while it is one.
        match self.view.composer.set(draft) {
            Ok(()) => self.view.base = Focus::Composer,
            Err(_) => self.tell("the shell is too long for a draft".into()),
        }
    }

    /// Sends the draft as the session's shell. One that cannot be a shell,
    /// or cannot be taken now, stays in the draft.
    fn launch(&mut self, intents: &mut Vec<Intent>) {
        let words = launcher(self.view.composer.text()).unwrap_or_default();

        let Ok(shell) = Argv::read(words) else {
            let how = "a program, then its arguments, a line each";

            return self.tell(format!("not a shell: {how}"));
        };

        if self.lost.is_some() {
            return self.tell("not sent: there is no connection to lh yet".into());
        }
        if self.view.mirror.status.is_some() {
            return self.tell("the session is at work: its shell changes between turns".into());
        }

        self.view.composer.take();

        let change = Change {
            shell: Some(shell.words()),
            ..Change::default()
        };
        self.set(change, intents);
    }
}

/// The first line of a draft that is the session's shell.
const SHELL: &str = "/shell";

/// The lines that say the shell, in a draft that is one.
pub(super) fn launcher(draft: &str) -> Option<&str> {
    let (first, rest) = draft.split_once('\n').unwrap_or((draft, ""));

    (first == SHELL).then_some(rest)
}
