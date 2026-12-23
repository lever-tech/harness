//! Keys and commands change the app, never the terminal directly.
use super::{
    App, CTRL_C_MS, ESC_MS, HOLD_MS, Intent, along,
    menus::{self, StageKind},
    review::Review,
    view::Fetch,
};
use crate::keys::Press;
use lh_client::{history::Kind, protocol::Up};
use lh_core::policy::Approval;
use lh_core::tool::Builtin;
use lh_front::keys::{Code, Key};
use lh_view::{
    command::{Action, COMMANDS, Command, Focus, Scroll, Way},
    outline::Part,
    page::{self, lines::live::Live},
};

impl App {
    /// Gives a key to the command map or the focused editor.
    pub(super) fn key(&mut self, key: Key, intents: &mut Vec<Intent>) {
        self.notice = None;

        // What a terminal without event types cannot say: the same vertical key
        // again within `HOLD_MS` is the one key still held down.
        let key = self.held_key(key);

        let focus = self.focus();

        // A Ctrl+C is the only press that arms or spends the leaving.
        self.via_ctrl_c = key.for_binding() == Key::control('c');
        if self.via_ctrl_c {
            self.pending.clear();
        }
        // Any key but `esc` ends the gesture a lone `esc` may have begun.
        if key.for_binding() != Key::new(Code::Esc) {
            self.last_esc = None;
        }
        // Any key but Ctrl+C ends the leaving an idle Ctrl+C may have begun.
        if key.for_binding() != Key::control('c') {
            self.last_ctrl_c = None;
        }

        // What the keys pressed before this one had begun: a key that ends
        // such a sequence ends it instead of typing.
        let begun = (!self.pending.is_empty()).then(|| self.pending.said());

        match self
            .keymap
            .press(&mut self.pending, focus, key, self.now_ms)
        {
            Press::Run { command } => self.invoke(command, intents),

            Press::More => {}

            Press::Miss => match begun {
                // `esc` puts a sequence down, as it puts down a gesture.
                Some(_) if key.for_binding() == Key::new(Code::Esc) => {}
                // A key no sequence names reaches nothing, and is no text.
                Some(said) => {
                    let key = crate::keys::name(&[key.for_binding()]);

                    self.tell(format!("{said} {key}: no command"));
                }
                None => self.unbound(key, intents),
            },
        }

        // The dispatch is spent: a menu run outside a key is no Ctrl+C's.
        self.via_ctrl_c = false;
    }

    /// Takes a key that no binding reaches: in the draft it is text, and
    /// elsewhere it is nothing.
    fn unbound(&mut self, key: Key, intents: &mut Vec<Intent>) {
        let bound = key.for_binding();
        match self.focus() {
            // A command is typed as `/name`: on an empty draft the
            // slash opens the palette.
            Focus::Composer
                if bound == Key::new(Code::Char('/')) && self.view.composer.is_empty() =>
            {
                // The same command as its chord, and told the same way.
                if let Some(command) = COMMANDS
                    .iter()
                    .find(|command| command.action == Action::Palette)
                {
                    self.did(command, intents);
                }
                self.menus.push(self.slash_palette());
            }
            // And a file to send along as `@name`, where a word begins.
            Focus::Composer
                if bound == Key::new(Code::Char(along::SIGIL)) && self.mention(intents) => {}
            Focus::Composer => {
                self.view.composer.key(key);
                self.full();
            }
            Focus::Menu => self.typed(key, intents),
            Focus::Question => {}
        }
    }

    /// Runs a command from a key or the palette, asking for its argument first
    /// when it needs one.
    pub(super) fn invoke(&mut self, command: &'static Command, intents: &mut Vec<Intent>) {
        self.did(command, intents);

        // A child runs on the model its session began with: a model is the
        // session's to choose, not an agent's.
        if command.action == Action::Model && self.view.session.contains('/') {
            self.tell(format!(
                "{}: an agent goes with the session that began it",
                self.view.session
            ));
            return;
        }

        // One listed profile is no question: a session of it is the owner's
        // default, and begins at once.
        if command.action == Action::New && self.listed_profiles() == Some(1) {
            self.create(String::new(), intents);
            return;
        }

        // What a command needs first, the menu asks for.
        if let Some(stage) = self.argument(command) {
            self.menus.push(stage);

            // The owner knows which profiles there are. Until it has said, and
            // for one it does not list, the profile is what is typed.
            if matches!(command.action, Action::New | Action::Profile) {
                self.tag += 1;
                intents.push(Intent::Send(Up::Profiles { tag: self.tag }));
            }

            // The models the owner's configuration offers, for the same reason.
            if command.action == Action::Model {
                self.tag += 1;
                intents.push(Intent::Send(Up::Models { tag: self.tag }));
            }
            return;
        }

        self.act(command.action, intents);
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
                _ => self.discard(intents),
            },

            Action::Edit => {
                let draft = self.view.composer.text().to_owned();

                intents.push(Intent::Edit(draft));
            }

            Action::EditContext => self.edit_context(intents),

            Action::Stop => self.stop(intents),

            // What is typed goes before the client does.
            Action::Quit => {
                intents.extend(self.flush());
                intents.push(Intent::Quit);
            }

            Action::Escape => self.escape(intents),

            Action::Palette => {
                self.menus.push(self.palette());
            }
            Action::Help => {
                self.menus.push(self.help());
            }
            Action::Stats => {
                intents.push(Intent::Stats(String::new()));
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

                if left.is_some_and(|stage| {
                    matches!(stage.kind, StageKind::Held(_) | StageKind::Detach)
                }) {
                    self.menus.clear();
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
                    Scroll::Page(way) => (rows, way),
                    // A review reads one fixed request: an end key moves it
                    // a line, as the review has no ends of its own.
                    Scroll::End(way) => (1, way),
                };
                let delta = isize::try_from(lines).unwrap_or(isize::MAX);
                let signed = match way {
                    Way::On => delta,
                    Way::Back => -delta,
                };

                self.scroll_review(signed);
            }

            // Without an open review, only PageUp/PageDown scroll history
            // behind a question; the line keys belong to the review.
            Action::Scroll(Scroll::Line(_))
                if self.focus() == Focus::Question || !self.menus.is_empty() => {}

            Action::Scroll(scroll) => match scroll {
                // The whole of it: the newest, which the view then follows,
                // or the first record, which is read back to.
                Scroll::End(Way::On) => self.view.outline.follow(),
                Scroll::End(Way::Back) => {
                    self.view.outline.start();

                    if self.view.mirror.history().first() > 0 {
                        self.view.fetch = Fetch::First;
                    }
                }
                Scroll::Line(way) => self.scroll(1, way),
                Scroll::Page(way) => self.scroll(self.view.rows.max(1), way),
            },

            Action::Prompt(way) => self.prompt(way),

            Action::Copy => self.copy(intents),

            Action::Read => {
                let text = if self.review.is_some() || self.focus() == Focus::Question {
                    self.waiting_view()
                        .map(|waiting| Live::review_text(&waiting))
                } else {
                    self.view.outline.here().and_then(|key| self.whole(key))
                };

                match text {
                    Some(text) => intents.push(Intent::Read(text)),
                    None => self.tell("there is nothing here to read".into()),
                }
            }

            Action::Search => {
                let stage = self.search();
                self.menus.push(stage);
            }

            Action::Zoom => self.zoom(),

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

            Action::Compact => self.compact(intents),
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

            // These say what they need in the menu, and run from there.
            Action::Timeline => match self.timeline() {
                Some(stage) => {
                    // The conversation stands before what the window holds:
                    // read the rest of the log, so that the next look has it.
                    if self.view.mirror.history().timeline().earlier() {
                        self.view.fetch = Fetch::First;
                    }
                    self.menus.push(stage);
                }
                None => self.tell("there is no prompt to go back to yet".into()),
            },
            Action::Switch(Builtin::Mcp) => self.tell("this session has no MCP server".into()),
            Action::Switch(Builtin::Agent) => {
                self.tell("this session has no profile for agents".into())
            }
            Action::Explain => {}
            Action::Name
            | Action::Effort
            | Action::Profile
            | Action::Model
            | Action::Shell
            | Action::Attach
            | Action::New => debug_assert!(false, "handled by argument(): {action:?}"),

            Action::Paste => self.paste_clipboard(intents),
            Action::Detach => self.detach_menu(),
            Action::Recall => self.recall(),
        }
    }

    /// Clears the draft, keeping what was typed in recall as a prompt nobody
    /// sent: a clear is not a way to lose words.
    fn discard(&mut self, intents: &mut Vec<Intent>) {
        let session = self.view.session.clone();
        let typed = self.view.composer.text().to_owned();

        self.view.composer.clear();
        self.dropped(&session, typed, intents);
    }

    /// Sends the draft (and any staged attachments) as a prompt, or
    /// force-sends queued prompts when both draft and attachments are empty.
    fn send(&mut self, intents: &mut Vec<Intent>) {
        let session = self.view.session.clone();
        if self.uploading_any(&session) {
            self.tell_problem("not sent: a file is still arriving".into());
            return;
        }

        let has_files = !self.tray.staged(&session).is_empty();
        if self.view.composer.is_empty() && !has_files {
            if !self.view.mirror.glance.queue.is_empty() {
                if self.lost.is_some() {
                    self.tell_problem("not sent: there is no connection to lh yet".into());
                    return;
                }

                intents.push(Intent::Send(Up::Steer { session }));
                self.view.outline.follow();
                return;
            }

            // Nothing typed says what nothing typed means: a session that
            // waits on the model goes on, and one that does not has nothing
            // to do.
            if self.view.mirror.runtime.can_continue {
                if self.lost.is_some() {
                    self.tell("not sent: there is no connection to lh yet".into());
                    return;
                }

                self.tagged(|session, tag| Up::Continue { tag, session }, intents);
            }
            return;
        }

        // Nobody would take it: the draft and files stay the person's.
        if self.lost.is_some() {
            self.tell_problem("not sent: there is no connection to lh yet".into());
            return;
        }

        let raw = self.view.composer.take();
        let text = if raw.trim().is_empty() && has_files {
            String::new()
        } else {
            raw
        };
        let load = self.mentioned(&text);
        let files = self.tray.take_for_prompt(&session);

        if !text.is_empty() {
            self.wrote(&text);
        }

        self.key += 1;
        let up = self.view.mirror.send_prompt(
            &mut self.tag,
            self.key,
            text,
            load,
            files,
            self.connections,
        );
        intents.push(Intent::Send(up));
        self.view.outline.follow();
    }

    /// Whether any descendant session under the shown session is currently running.
    fn has_running_children(&self) -> bool {
        self.briefs.iter().any(|(id, brief)| {
            lh_client::approvals::relative_child(&self.view.session, id).is_some()
                && brief.phase.is_some()
        })
    }

    /// Staged Ctrl+C:
    /// 1. Clear any non-empty draft in the composer (undoable via Ctrl+Z).
    /// 2. Withdraw the latest queued prompt into the draft.
    /// 3. Stop only the primary session.
    /// 4. On a subsequent press (or once primary is idle), stop running children too.
    /// 5. With nothing left to unwind, a second Ctrl+C within `CTRL_C_MS` leaves.
    fn stop(&mut self, intents: &mut Vec<Intent>) {
        // Every press spends the leaving it may have armed; only the rung
        // below finds nothing to unwind, and only a Ctrl+C arms it again.
        let soon = self
            .last_ctrl_c
            .take()
            .is_some_and(|at| self.now_ms >= at && self.now_ms - at <= CTRL_C_MS);

        let on_transcript = self.focus() == Focus::Composer;

        if on_transcript && !self.view.composer.is_empty() {
            self.discard(intents);
            return;
        }

        if on_transcript && !self.view.mirror.glance.queue.is_empty() {
            if self.lost.is_some() {
                self.tell_problem("not withdrawn: there is no connection to lh yet".into());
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
        } else if self.via_ctrl_c {
            // Ctrl+C with nothing left to unwind arms the leaving; a second
            // within `CTRL_C_MS` leaves. Only this key arms it: a `/stop`
            // from a menu finds nothing to stop too, and is no half of it.
            if soon {
                if let Some(quit) = (COMMANDS.iter()).find(|command| command.action == Action::Quit)
                {
                    self.invoke(quit, intents);
                }
            } else {
                self.last_ctrl_c = Some(self.now_ms);
            }
        }
    }

    /// Fetches the session's active context to edit in the person's own editor.
    fn edit_context(&mut self, intents: &mut Vec<Intent>) {
        if self.lost.is_some() {
            self.tell_problem("not edited: there is no connection to lh yet".into());
            return;
        }
        if self.fetching_context.is_some() || self.applying_edit.is_some() {
            self.tell("already editing context".into());
            return;
        }
        if self.view.mirror.status.is_some() {
            self.tell("cannot edit while the session is busy".into());
            return;
        }

        self.tag += 1;
        self.fetching_context = Some(self.tag);
        intents.push(Intent::Send(Up::Context {
            tag: self.tag,
            session: self.view.session.clone(),
        }));
    }

    /// Asks the owner to send the session's prefix so the provider keeps it cached.
    fn compact(&mut self, intents: &mut Vec<Intent>) {
        let runtime = &self.view.mirror.runtime;

        if self.lost.is_none() && runtime.can_compact && runtime.defers_settings {
            self.tell("compacts on the next request".into());
        }

        self.tagged(|session, tag| Up::Compact { tag, session }, intents);
    }

    fn warm(&mut self, intents: &mut Vec<Intent>) {
        if self.lost.is_some() {
            self.tell_problem("not warmed: there is no connection to lh yet".into());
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

    /// Takes back the newest queued prompt: the one the turn will run next
    /// is the last to have waited.
    fn withdraw(&mut self, intents: &mut Vec<Intent>) {
        if self.lost.is_some() {
            self.tell_problem("not withdrawn: there is no connection to lh yet".into());
            return;
        }

        let Some(id) = self.view.mirror.glance.queue.last().map(|input| input.id) else {
            self.tell("there is no queued prompt to withdraw".into());
            return;
        };

        self.view.withdrawing.insert(id);
        intents.push(Intent::Send(Up::Withdraw {
            session: self.view.session.clone(),
            inputs: vec![id],
        }));
    }

    /// Goes to the prompt after the block the screen begins with, or the
    /// one before it, asking for earlier pages until one arrives when there
    /// is none before.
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
        // The reading position may be a later row of a wrapped head, or a
        // turn's footer: both are in `blocks` as the block they belong to.
        let at = blocks.iter().position(|key| Some(*key) == outline.here());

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
            self.view.outline.show(*key);
            true
        } else {
            false
        }
    }

    /// Shows more or less of each block, and says which.
    fn zoom(&mut self) {
        self.zoom = self.zoom.next();
        self.tell(format!("{}: {}", self.zoom.name(), self.zoom.about()));
        self.lay();
    }

    /// The key, marked when no fresh press of it is what arrived. A terminal
    /// that reports event types says when a key is held; one that does not sends
    /// the same key again and again, so the vertical key that came last, again
    /// within `HOLD_MS`, is that key still down. Any other key ends the hold,
    /// and a press that follows one this closely is taken for another repeat:
    /// the only step it can cost is the first one into what was sent.
    fn held_key(&mut self, key: Key) -> Key {
        let bound = key.for_binding();
        if !vertical(&bound) {
            self.holding = None;
            return key;
        }

        let before = self.holding.replace((bound, self.now_ms));
        let held = before
            .is_some_and(|(last, at)| last == bound && self.now_ms.saturating_sub(at) <= HOLD_MS);

        Key {
            repeat: key.repeat || held,
            ..key
        }
    }

    /// The draft's `esc`: alone it does nothing, and a second one within
    /// `ESC_MS` goes back to a point of the conversation.
    fn escape(&mut self, intents: &mut Vec<Intent>) {
        let soon = self
            .last_esc
            .is_some_and(|at| self.now_ms >= at && self.now_ms - at <= ESC_MS);

        if !soon {
            self.last_esc = Some(self.now_ms);
            return;
        }

        self.last_esc = None;

        if let Some(timeline) = (COMMANDS.iter()).find(|c| c.action == Action::Timeline) {
            self.invoke(timeline, intents);
        }
    }
}

/// The keys the draft reads as motion in its rows: the arrows, and the Ctrl+P
/// and Ctrl+N that stand for them. A Ctrl or Alt arrow is a command of its own
/// and never the draft's.
fn vertical(key: &Key) -> bool {
    match key.code {
        Code::Up | Code::Down => !key.control && !key.alt,
        Code::Char('p' | 'n') => key.control && !key.alt,
        _ => false,
    }
}
