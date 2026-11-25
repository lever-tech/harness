//! Keys and commands change the app, never the terminal directly.
use super::{
    App, Intent, REPEAT, along,
    menus::{self, StageKind},
    review::Review,
    view::Fetch,
};
use crate::{
    command::{Action, Command, Focus, Scroll, Way, Zooming},
    keys::Press,
    outline::{Glyph, Part, Step},
    page::{self, lines::live::Live},
};
use lh_core::policy::Approval;
use lh_front::keys::{Code, Key};
use lh_session::{history::Kind, protocol::Up};

impl App {
    /// Gives a key to the command map or the focused editor.
    pub(super) fn key(&mut self, key: Key, intents: &mut Vec<Intent>) {
        self.notice = None;

        let focus = self.focus();

        if key.for_binding() == Key::control('c') {
            self.pending.clear();
        }

        match self.keymap.press(&mut self.pending, focus, key) {
            Press::Run { command, count } => self.invoke(command, count, intents),

            Press::More => {}

            Press::Miss => {
                let bound = key.for_binding();
                match self.focus() {
                    // A command is typed as `/name`: on an empty draft the
                    // slash opens the palette.
                    Focus::Composer
                        if bound == Key::new(Code::Char('/')) && self.view.composer.is_empty() =>
                    {
                        self.menus.push(self.slash_palette());
                    }
                    // And a file to send along as `@name`, where a word begins.
                    Focus::Composer
                        if bound == Key::new(Code::Char(along::SIGIL)) && self.mention(intents) => {
                    }
                    Focus::Composer => {
                        self.view.composer.key(key);
                        self.full();
                    }
                    Focus::Menu => self.typed(key, intents),
                    Focus::History | Focus::Question => {}
                }
            }
        }
    }

    /// Runs a command from a key or the palette, asking for its argument first
    /// when it needs one.
    pub(super) fn invoke(
        &mut self,
        command: &'static Command,
        count: Option<u32>,
        intents: &mut Vec<Intent>,
    ) {
        self.did(command, intents);

        // What a command needs first, the menu asks for.
        if let Some(stage) = self.argument(command) {
            self.menus.push(stage);

            // The owner knows which profiles there are. Until it has said, and
            // for one it does not list, the profile is what is typed.
            if matches!(command.action, Action::New | Action::Profile) {
                self.tag += 1;
                intents.push(Intent::Send(Up::Profiles { tag: self.tag }));
            }
            return;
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

    /// Tells the owner that the person ran `command` here: it keeps how
    /// they work, to look back on. How they read and type is not told.
    fn did(&self, command: &Command, intents: &mut Vec<Intent>) {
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

    /// Scrolls history without changing focus, prefetching an earlier page
    /// within one screen of the top.
    pub(super) fn scroll(&mut self, lines: usize, way: Way) {
        let lines = isize::try_from(lines).unwrap_or(isize::MAX);
        match way {
            Way::On => self.view.outline.scroll(lines),
            Way::Back => {
                self.view.outline.scroll(-lines);
                if self.view.outline.top() <= self.view.rows
                    && self.view.mirror.history().first() > 0
                {
                    self.view.fetch = Fetch::Page;
                }
            }
        }
    }

    /// Runs a command after its arguments have been collected.
    pub(super) fn act(&mut self, action: Action, intents: &mut Vec<Intent>) {
        match action {
            Action::Send => self.send(intents),

            Action::Newline => {
                self.view.composer.key(Key::new(Code::Enter));
                self.full();
            }

            // The editor the keys are in: the menu's query or the draft.
            Action::Clear => match self.focus() {
                Focus::Menu => {
                    if let Some(stage) = self.menus.last_mut() {
                        stage.menu.clear_query();
                    }
                }
                _ => self.view.composer.clear(),
            },

            Action::Edit => {
                let draft = self.view.composer.text().to_owned();

                intents.push(Intent::Edit(draft));
            }

            Action::Stop => self.stop(intents),

            Action::Quit => intents.push(Intent::Quit),

            Action::Focus(focus) => {
                self.view.base = focus;
            }

            Action::Palette => {
                self.menus.push(self.palette());
            }
            Action::Help => {
                self.menus.push(self.help());
            }

            Action::Move(way) => {
                let has_items = self
                    .menus
                    .last()
                    .is_some_and(|stage| stage.menu.has_items());

                if has_items {
                    if let Some(stage) = self.menus.last_mut() {
                        stage.menu.step(way);
                    }
                } else {
                    let key = match way {
                        Way::Back => Key::new(Code::Up),
                        Way::On => Key::new(Code::Down),
                    };

                    self.typed(key, intents);
                }
            }
            Action::Tree(way) => {
                let in_tree = self
                    .menus
                    .last_mut()
                    .is_some_and(|stage| stage.menu.browse(way));

                // A list that is flat, and one a query has narrowed, leaves
                // the key to the caret of what is typed.
                if !in_tree {
                    let key = match way {
                        Way::Back => Key::new(Code::Left),
                        Way::On => Key::new(Code::Right),
                    };

                    self.typed(key, intents);
                }
            }
            // In the list the row under the cursor is the choice itself:
            // what stands beneath it is the arrows' to open and close.
            Action::Choose => self.choose(intents),
            Action::Complete => self.complete(intents),
            // A list that stayed open is left by whoever is done with it:
            // that is the menu's end, not a step back to choose again.
            Action::Back => {
                let left = self.menus.pop();

                if left.is_some_and(|stage| matches!(stage.kind, StageKind::Held(_))) {
                    self.menus.clear();
                }
            }

            Action::Step(step) => {
                self.view.outline.step(step);
                let more = self.view.mirror.history().first() > 0;

                match step {
                    Step::First if more => self.view.fetch = Fetch::First,
                    Step::Up if more && self.view.outline.top() <= self.view.rows => {
                        self.view.fetch = Fetch::Page;
                    }
                    Step::Last => self.view.outline.follow(),
                    _ => {}
                }
            }

            Action::Scroll(Scroll::Page(way)) if !self.menus.is_empty() => {
                if let Some(stage) = self.menus.last_mut() {
                    stage.menu.page(way);
                }
            }

            // A request read whole is what scrolling moves, while it is read.
            Action::Scroll(scroll) if self.review.is_some() && self.menus.is_empty() => {
                let rows = self.review.as_ref().map_or(1, Review::rows);
                let (lines, way) = match scroll {
                    Scroll::Line(way) => (1, way),
                    Scroll::Half(way) => ((rows / 2).max(1), way),
                    Scroll::Page(way) => (rows, way),
                };
                let delta = isize::try_from(lines).unwrap_or(isize::MAX);
                let signed = match way {
                    Way::On => delta,
                    Way::Back => -delta,
                };

                self.scroll_review(signed);
            }

            // Without an open review, only PageUp/PageDown scroll history
            // behind a question; line and half-page keys belong to review.
            Action::Scroll(Scroll::Line(_) | Scroll::Half(_))
                if self.focus() == Focus::Question || !self.menus.is_empty() => {}

            // The draft's own line scroll moves what it shows, leaving the
            // caret where it is; the history's line scroll is below.
            Action::Scroll(Scroll::Line(way)) if self.focus() == Focus::Composer => {
                self.view.composer.scroll(way == Way::On);
            }

            Action::Scroll(scroll) => {
                let (lines, way) = match scroll {
                    Scroll::Line(way) => (1, way),
                    Scroll::Half(way) => ((self.view.rows / 2).max(1), way),
                    Scroll::Page(way) => (self.view.rows.max(1), way),
                };
                self.scroll(lines, way);
            }

            Action::Prompt(way) => self.prompt(way),

            Action::Copy => self.copy(intents),

            Action::Read => {
                let text = if self.review.is_some() || self.focus() == Focus::Question {
                    self.waiting_view()
                        .map(|waiting| Live::review_text(&waiting))
                } else {
                    self.selected()
                };

                if let Some(text) = text {
                    intents.push(Intent::Read(text));
                }
            }

            Action::Search => {
                let stage = self.search();
                self.menus.push(stage);
            }

            Action::Again(way) => {
                self.again(way);
            }

            Action::Toggle => {
                self.fold(None);
            }

            // In the history, what the cursor is on is opened even where
            // what stands beneath it is closed: the chevron opens those. A
            // menu has no open of its own: the row is its choice.
            Action::Open => {
                if self.menus.is_empty() {
                    self.fold(Some(Glyph::Closed));
                }
            }
            Action::Close => {
                if !self.fold(Some(Glyph::Open)) {
                    self.view.outline.step(Step::Out);
                    self.lay();
                }
            }

            Action::Zoom(zooming) => self.zooms(zooming),

            Action::Review => self.open_review(),

            Action::Allow => self.answer(Approval::AllowOnce, None, intents),
            Action::Deny => self.answer(Approval::Deny, None, intents),
            Action::Later => {
                if self.review.take().is_some() {
                    return;
                }
                if let Some((session, call)) = self
                    .waiting_target()
                    .map(|(session, call)| (session.to_owned(), call.to_owned()))
                {
                    self.view.deferred.insert(session, call);
                }
            }

            Action::Continue => {
                self.tagged(|session, tag| Up::Continue { tag, session }, intents);
            }

            Action::Warm => self.warm(intents),
            Action::Withdraw => self.withdraw(intents),

            Action::Sessions => {
                self.menus.push(self.sessions());
            }
            Action::Fork => self.fork(intents),
            Action::Before => self.before(),
            Action::Archive { listed } => self.archive(listed, intents),
            Action::Delete { listed } => self.delete(listed),
            Action::Waiting(way) => self.waiting(way),

            // These say what they need in the menu, and run from there. A
            // rewind that is offered no menu has no point to go back to.
            Action::Rewind => self.tell("there is no prompt to go back to yet".into()),
            Action::Switch("mcp") => self.tell("this session has no MCP server".into()),
            Action::Switch(_) => self.tell("this session has no profile for agents".into()),
            Action::Explain => {}
            Action::Compact
            | Action::Name
            | Action::Effort
            | Action::Profile
            | Action::Shell
            | Action::New => debug_assert!(false, "handled by argument(): {action:?}"),

            Action::Load => self.load(intents),
            Action::Recall => self.recall(),
        }
    }

    /// Sends the draft as a prompt, or force-sends queued prompts when the
    /// draft is empty.
    fn send(&mut self, intents: &mut Vec<Intent>) {
        if self.view.composer.is_empty() {
            if !self.view.mirror.glance.queue.is_empty() {
                if self.lost.is_some() {
                    self.tell("not sent: there is no connection to lh yet".into());
                    return;
                }

                intents.push(Intent::Send(Up::Steer {
                    session: self.view.session.clone(),
                }));
                self.view.outline.follow();
            }
            return;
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
        let up =
            self.view
                .mirror
                .send_prompt(&mut self.tag, self.key, text, load, self.connections);
        intents.push(Intent::Send(up));
        self.view.outline.follow();
    }

    /// Whether any descendant session under the shown session is currently running.
    fn has_running_children(&self) -> bool {
        self.briefs.iter().any(|(id, brief)| {
            lh_session::approvals::relative_child(&self.view.session, id).is_some()
                && brief.phase.is_some()
        })
    }

    /// Staged Ctrl+C:
    /// 1. Clear any non-empty draft in the composer (undoable via Ctrl+Z) when focused on Composer or History.
    /// 2. Withdraw the latest queued prompt into the draft when focused on Composer or History.
    /// 3. Stop only the primary session.
    /// 4. On a subsequent press (or once primary is idle), stop running children too.
    fn stop(&mut self, intents: &mut Vec<Intent>) {
        let on_transcript = matches!(self.focus(), Focus::Composer | Focus::History);

        if on_transcript && !self.view.composer.is_empty() {
            self.view.composer.clear();
            return;
        }

        if on_transcript && !self.view.mirror.glance.queue.is_empty() {
            if self.lost.is_some() {
                self.tell("not withdrawn: there is no connection to lh yet".into());
                return;
            }
            if !self.view.withdrawing.is_empty() {
                return;
            }
            if let Some(last) = self.view.mirror.glance.queue.last() {
                let id = last.id;
                self.view.withdrawing.insert(id);
                intents.push(Intent::Send(Up::Withdraw {
                    session: self.view.session.clone(),
                    inputs: vec![id],
                }));
            }
            return;
        }

        let children_running = self.has_running_children();
        if let Some(status) = &self.view.mirror.status {
            let already_stopping = status.phase == lh_core::status::Phase::Stopping
                || self.view.stopped_run == Some(status.run);
            if already_stopping && children_running {
                intents.push(Intent::Send(Up::Stop {
                    session: self.view.session.clone(),
                    children: true,
                }));
            } else {
                self.view.stopped_run = Some(status.run);
                intents.push(Intent::Send(Up::Stop {
                    session: self.view.session.clone(),
                    children: false,
                }));
            }
        } else if children_running {
            intents.push(Intent::Send(Up::Stop {
                session: self.view.session.clone(),
                children: true,
            }));
        } else if self.view.mirror.head().is_none() {
            // Whether a turn runs is not known before the session is followed:
            // a stop with nothing to stop does no harm.
            intents.push(Intent::Send(Up::Stop {
                session: self.view.session.clone(),
                children: false,
            }));
        }
    }

    /// Asks the owner to send the session's prefix so the provider keeps it cached.
    fn warm(&mut self, intents: &mut Vec<Intent>) {
        if self.lost.is_some() {
            self.tell("not warmed: there is no connection to lh yet".into());
            return;
        }
        if self.view.warming.is_some() {
            self.tell("already warming".into());
            return;
        }

        self.tag += 1;
        self.view.warming = Some(self.tag);
        intents.push(Intent::Send(Up::Warm {
            tag: self.tag,
            session: self.view.session.clone(),
        }));
    }

    /// Takes back the queued prompt under the history cursor, or the latest
    /// queued prompt if none is selected.
    fn withdraw(&mut self, intents: &mut Vec<Intent>) {
        if self.lost.is_some() {
            self.tell("not withdrawn: there is no connection to lh yet".into());
            return;
        }

        let queue = &self.view.mirror.glance.queue;
        let selected = (self.view.base == Focus::History)
            .then(|| self.view.outline.cursor())
            .flatten()
            .and_then(|key| match key {
                page::Key::Queued(id) => queue.iter().any(|input| input.id == id).then_some(id),
                _ => None,
            });
        let Some(id) = selected.or_else(|| queue.last().map(|input| input.id)) else {
            self.tell("there is no queued prompt to withdraw".into());
            return;
        };

        self.view.withdrawing.insert(id);
        intents.push(Intent::Send(Up::Withdraw {
            session: self.view.session.clone(),
            inputs: vec![id],
        }));
    }

    /// Goes to the prompt after the selected block, or the one before
    /// it, asking for earlier pages until one arrives when there is none before.
    fn prompt(&mut self, way: Way) {
        if !self.prompt_in(way) && way == Way::Back && self.view.mirror.history().first() > 0 {
            self.view.fetch = Fetch::PrevPrompt;
        }
    }

    /// Moves to the next or previous prompt in the loaded history. Returns
    /// whether one was found.
    pub(super) fn prompt_in(&mut self, way: Way) -> bool {
        let outline = &self.view.outline;
        let heads = outline
            .rows()
            .iter()
            .filter(|row| row.part == Part::Head(0));
        let blocks: Vec<page::Key> = heads.filter_map(|row| row.key).collect();
        let at = blocks.iter().position(|key| Some(*key) == outline.cursor());

        let nodes = self.view.mirror.history().nodes();
        let prompt = |key: &&page::Key| match key {
            page::Key::Node(id) => {
                let kind = menus::find(nodes, *id).map(|node| &node.kind);

                matches!(kind, Some(Kind::User(_)))
            }
            _ => false,
        };

        let to = match way {
            Way::On => blocks.iter().skip(at.map_or(0, |at| at + 1)).find(prompt),
            Way::Back => {
                let before = &blocks[..at.unwrap_or(blocks.len())];

                before.iter().rev().find(prompt)
            }
        };

        if let Some(key) = to {
            self.view.outline.go(*key);
            true
        } else {
            false
        }
    }

    /// Shows more or less of each block, and says which.
    fn zooms(&mut self, zooming: Zooming) {
        self.zoom = match zooming {
            Zooming::Next => self.zoom.next(),
            Zooming::Step(way) => self.zoom.step(way == Way::On),
            Zooming::To(zoom) => zoom,
        };
        self.tell(format!("{}: {}", self.zoom.name(), self.zoom.about()));
        self.lay();
    }
}
