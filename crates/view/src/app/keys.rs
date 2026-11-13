//! Keys and commands change the app, never the terminal directly.
use super::{App, Intent, REPEAT, menus};
use crate::{
    command::{Action, Focus, Scroll, Way},
    keys::Press,
    outline::{Glyph, Part, Step},
    page,
};
use lh_core::policy::Approval;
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
                // What a command needs first, the menu asks for.
                if let Some(stage) = self.argument(command) {
                    return self.menus.push(stage);
                }

                let moves = matches!(
                    command.action,
                    Action::Step(_) | Action::Scroll(_) | Action::Prompt(_)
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
                Focus::Composer if key == Key::new(Code::Char('/')) && self.composer.is_empty() => {
                    self.menus.push(self.palette());
                }
                Focus::Composer => {
                    self.composer.key(key);
                    self.full();
                }
                Focus::Menu => self.typed(key, intents),
                Focus::History | Focus::Question => {}
            },
        }
    }

    /// Runs a command after its arguments have been collected.
    pub(super) fn act(&mut self, action: Action, intents: &mut Vec<Intent>) {
        match action {
            Action::Send => {
                if self.composer.is_empty() {
                    return;
                }

                let text = self.composer.take();
                self.key += 1;
                self.sent = Some((self.key, text.clone()));
                self.outline.follow();

                intents.push(Intent::Send(Up::Prompt {
                    session: self.session.clone(),
                    key: self.key,
                    text,
                }));
            }

            Action::Newline => {
                self.composer.key(Key::new(Code::Enter));
                self.full();
            }

            Action::Stop => {
                if self.focus() == Focus::Composer && !self.composer.is_empty() {
                    self.composer.take();
                } else if self.mirror.status.is_some() {
                    intents.push(Intent::Send(Up::Stop {
                        session: self.session.clone(),
                    }));
                } else {
                    self.quit_armed = true;
                    self.notice = Some("ctrl+c again leaves; the session goes on".into());
                }
            }

            Action::Quit => intents.push(Intent::Quit),

            Action::Focus(focus) => self.base = focus,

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
                self.further |= matches!(step, Step::Up | Step::First) && self.outline.top() == 0;

                self.outline.step(step);
                if step == Step::Last {
                    self.outline.follow();
                }
            }

            Action::Scroll(scroll) => {
                let (lines, way) = match scroll {
                    Scroll::Line(way) => (1, way),
                    Scroll::Half(way) => ((self.rows / 2).max(1), way),
                    Scroll::Page(way) => (self.rows.max(1), way),
                };
                let lines = isize::try_from(lines).unwrap_or(isize::MAX);

                match way {
                    Way::On => self.outline.scroll(lines),
                    Way::Back => {
                        self.further |= self.outline.top() == 0;
                        self.outline.scroll(-lines);
                    }
                }
            }

            Action::Prompt(way) => {
                let nodes = self.mirror.history().nodes();
                let blocks: Vec<_> = self
                    .outline
                    .rows()
                    .iter()
                    .filter(|row| row.part == Part::Head(0))
                    .map(|row| row.key)
                    .collect();
                let at = blocks
                    .iter()
                    .position(|key| Some(*key) == self.outline.cursor());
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
                    self.outline.go(*key);
                } else if way == Way::Back {
                    self.further = true;
                }
            }

            Action::Toggle => {
                self.fold(None);
            }
            Action::Open => {
                self.fold(Some(Glyph::Closed));
            }
            Action::Close => {
                if !self.fold(Some(Glyph::Open)) {
                    self.outline.step(Step::Out);
                }
            }

            Action::FoldAll | Action::UnfoldAll => {
                let blocks = page::blocks(&self.mirror);
                self.outline.fold_all(&blocks, action == Action::UnfoldAll);
            }

            Action::Allow => self.answer(Approval::AllowOnce, None, intents),
            Action::Deny => self.answer(Approval::Deny, None, intents),
            Action::Later => self.deferred = self.question().map(str::to_owned),

            // This session is the first that needs the person: a question
            // put off is come back to as any other session's would be.
            Action::Waiting(_) => self.deferred = None,

            // These say what they need in the menu, and run from there. A
            // rewind that is offered no menu has no point to go back to.
            Action::Rewind => self.notice = Some("there is no prompt to go back to yet".into()),
            Action::Compact | Action::Name | Action::Effort | Action::Explain => {}
        }
    }
}
