//! The reducer: one message in, the commands the host must run out. A page and
//! a terminal drive the same fold, so nothing here reads a clock, writes a
//! byte, or holds a host's path: time arrives in `Msg::Tick` and
//! `Msg::Input { at_ms }`, and every command names one thing the authority or
//! the host's own machinery does next.
use crate::{
    Size,
    input::{Input, Mouse},
    prompt::INPUT_LIMIT,
    state::Action,
    view::View,
};
use lh_core::{
    authority::Receipt,
    command,
    error::Error,
    event::AuthorityEvent,
    keys::{Code, Key},
    policy::Approval,
    time::Moment,
};
use serde::{Deserialize, Serialize};

/// Rows one notch of the wheel moves, as the terminal reads it.
const WHEEL: usize = 3;
/// Characters kept of a failure the host names: a status line is one row.
const FAILED: usize = 200;

/// A text change as a browser sends it: replace `start..end` with `text`.
/// Offsets are bytes on character boundaries of the core's own prompt; a
/// range the prompt cannot hold is refused, never applied.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextEdit {
    pub start: usize,
    pub end: usize,
    pub text: String,
}

/// A `/` command as it crosses to the host: the name the entry lists and the
/// argument it takes, if any. The name is a `String` here because a host
/// matches it against the same help text the core parsed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arg: Option<String>,
}
impl From<command::Command> for Command {
    fn from(command: command::Command) -> Self {
        Self {
            name: command.name.into(),
            arg: command.arg,
        }
    }
}

/// What a view asks its host to do. A command with a reply takes the view's
/// next correlation `id`, and the identity of the authority it saw, so a late
/// one cannot act on a newer process. `Notify`, `Latest`, and source-bound
/// `Detail` ask for no command completion.
///
/// The wire form is internally tagged: `{"type":"submit",…}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Cmd {
    /// Moves the document viewport by half a page, as `Local::page` does.
    Scroll {
        back: bool,
    },
    Pager {
        id: u64,
        text: String,
    },
    Pick {
        id: u64,
        name: String,
        argument: String,
    },
    SendNow {
        id: u64,
        incarnation: String,
        run: u64,
    },
    Latest,
    /// One owner read a page or detail replay waits on; answer with
    /// `Msg::Read` under the same serial, or `Msg::ReadFailed`.
    Read {
        serial: u64,
        read: lh_core::projection::Read,
    },
    Submit {
        id: u64,
        text: String,
        incarnation: String,
        run: Option<u64>,
        seen: u64,
    },
    Answer {
        id: u64,
        incarnation: String,
        run: u64,
        question: u64,
        choice: Approval,
    },
    Cancel {
        id: u64,
        incarnation: String,
        run: u64,
    },
    /// Which snippet file the `$` word at `start` names, replacing at most
    /// `limit` bytes of prompt. The reply is `Reply::Snippet`.
    Snippet {
        id: u64,
        start: usize,
        word: String,
        limit: usize,
    },
    /// A desktop notification. Fire and forget; hosts supply delivery only.
    Notify {
        title: String,
        body: String,
    },
    /// Run a `/` command the user typed. A command that costs something is
    /// confirmed before it runs, and the confirmation names the same identity.
    Command {
        id: u64,
        command: Command,
        incarnation: String,
        run: Option<u64>,
        seen: u64,
    },
}

/// What a host says back to a `Cmd` that carries an `id`. Adjacent tagging
/// keeps every shape one object: `{"type":"answered","reply":true}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "reply", rename_all = "snake_case")]
pub enum Reply {
    Choices(Vec<crate::pick::Item>),
    Submitted {
        receipt: Receipt,
        queued: bool,
        log_end: Option<u64>,
    },
    /// The authority took the answer, or refused it as stale.
    Answered(bool),
    /// The first removed prompt, private to the view that requested rewind.
    Rewound(String),
    /// The file the `$` word names, or none when it names nothing.
    Snippet(Option<String>),
    /// The text a lent surface came back with, or none when it came back as
    /// it went.
    Ok,
    /// A cancel stopped the run's own work; this many of its children still
    /// run, until another cancel stops them.
    Stopping(u64),
}

/// One thing that happened, as a view hears it. No arm is left to a wildcard:
/// a message this build does not know is a decode failure, which the loader
/// reports rather than guessing at.
// A message is decoded and dispatched at once, so the event it carries is
// never held beside another: boxing it would put an allocation on every one.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Msg {
    Presented {
        presentation: Option<crate::view::Presentation>,
    },
    Unpresented,
    HostError {
        error: String,
    },
    Key {
        at_ms: u64,
        key: Key,
        cursor: usize,
    },
    Reconcile {
        base: String,
        text: String,
    },
    Input {
        at_ms: u64,
        input: Input,
    },
    /// A browser's text change. A terminal sends keys instead.
    Edit(TextEdit),
    Resize(Size),
    Tick {
        now_ms: u64,
    },
    /// A name cannot carry its own tag inside this one, so it keeps its key.
    Authority {
        event: AuthorityEvent,
    },
    Page {
        newer: bool,
    },
    /// The owner's answer to the `Cmd::Read` with this serial.
    Read {
        serial: u64,
        reply: lh_core::projection::Reply,
    },
    ReadFailed {
        serial: u64,
    },
    Transport {
        connected: bool,
        #[serde(default)]
        retry_ms: Option<u32>,
        #[serde(default)]
        refused: Option<String>,
    },
    Done {
        id: u64,
        reply: Reply,
    },
    /// A host's own failure, by the name of the error it made.
    Failed {
        id: u64,
        error: String,
        #[serde(default)]
        uncertain: bool,
    },
    Settings {
        settings: crate::env::UiSettings,
    },
    Act {
        action: crate::Act,
    },
    Cursor {
        at: usize,
    },
    Reset,
}

/// Bounded effect bookkeeping, not an admission/retry ledger.
#[derive(Clone, Debug)]
pub(crate) enum Pending {
    Submit(String),
    Command,
    Rewind,
    Answer(u64, u64),
    Cancel,
    Snippet,
    SendNow,
    Pager,
    Pick {
        base: String,
        cursor: usize,
        start: usize,
        revision: u64,
    },
}
impl Pending {
    fn control(&self) -> bool {
        matches!(self, Self::Cancel | Self::SendNow)
    }
    fn bytes(&self) -> usize {
        match self {
            Self::Submit(text) | Self::Pick { base: text, .. } => text.capacity(),
            _ => 0,
        }
    }
    fn accepts(&self, reply: &Reply) -> bool {
        matches!(
            (self, reply),
            (Self::Submit(_), Reply::Submitted { .. } | Reply::Ok)
                | (Self::Command, Reply::Ok)
                | (Self::Rewind, Reply::Rewound(_))
                | (Self::Answer(..), Reply::Answered(_))
                | (Self::Cancel, Reply::Stopping(_))
                | (Self::Cancel | Self::SendNow, Reply::Ok)
                | (Self::Snippet, Reply::Snippet(_))
                | (Self::Pager, Reply::Ok)
                | (Self::Pick { .. }, Reply::Choices(_))
        )
    }
}

impl View {
    /// Fold one message and say what the host must do next, in order. The
    /// clock is the one the message carries; nothing here sleeps or reads one.
    pub fn dispatch(&mut self, msg: Msg) -> Vec<Cmd> {
        let mut out = Vec::new();
        let input = matches!(&msg, Msg::Input { .. } | Msg::Key { .. } | Msg::Act { .. });
        if input && self.next_id == u64::MAX {
            self.core.message = "too many pending commands; wait for completion".into();
            return out;
        }
        // Route configured keys normally, including escape controls. Reserve
        // effect storage below, before anything is exposed to the host. A
        // rejected effect must not consume the draft or a snippet correlation.
        let mut restore = (input && self.effect_pressure()).then(|| {
            (
                self.core.prompt.text.clone(),
                self.core.prompt.cursor,
                self.snippet.clone(),
            )
        });
        match msg {
            Msg::Presented { presentation } => self.presented(presentation),
            Msg::Unpresented => self.invalidate_presentation(),
            Msg::HostError { error } => self.host_failed(&error),
            Msg::Key { at_ms, key, cursor } => {
                self.intent();
                if cursor <= self.core.prompt.text.len()
                    && self.core.prompt.text.is_char_boundary(cursor)
                {
                    self.core.prompt.cursor = cursor;
                    self.key(key, Moment::from_millis(at_ms), &mut out);
                }
            }
            Msg::Reconcile { base, text } => {
                self.invalidate_presentation();
                self.control_revision = self
                    .control_revision
                    .checked_add(1)
                    .expect("view revision exhausted");
                self.local.armed = None;
                self.editor_conflict = false;
                if text.len() > INPUT_LIMIT {
                    self.editor_conflict = true;
                    self.core.message = "InputLimit".into();
                } else if self.core.prompt.text == base {
                    self.core.prompt.set(text);
                    self.refilter();
                    self.prompt_held = None;
                } else if let Err(error) = self.core.prompt.recover(&[&text]) {
                    self.editor_conflict = true;
                    self.core.fail(&error);
                } else {
                    self.prompt_held = None;
                    self.core.message =
                        "composed draft retained in Up history; returned text kept".into();
                }
            }
            Msg::Input { at_ms, input } => self.press(at_ms, &input, &mut out),
            Msg::Edit(edit) => {
                self.intent();
                self.edit(edit);
            }
            Msg::Resize(size) => self.resize(size),
            Msg::Tick { now_ms } => self.tick(now_ms),
            Msg::Authority { event } => self.apply(event),
            Msg::Page { newer } => {
                self.intent();
                if self.page.is_none()
                    && let Err(error) = self.page(newer, true)
                {
                    self.core.fail(&error);
                }
            }
            Msg::Read { serial, reply } => {
                let newer = (self.page.as_ref())
                    .is_some_and(|page| page.asked == Some(serial) && page.newer());
                // A refusal is the owner's word that this window moved: reseed
                // it whole, exactly as the terminal does, and never show it.
                let given = match reply {
                    lh_core::projection::Reply::Stale(head) => self.stale(head, None),
                    reply => self.give(Some(serial), reply),
                };
                if let Err(error) = given {
                    self.core.fail(&error);
                }
                if newer && self.page.is_none() && self.core.detached && !self.doc_newer() {
                    out.push(Cmd::Latest);
                }
            }
            Msg::ReadFailed { serial } => self.read_failed(Some(serial)),
            Msg::Transport {
                connected,
                retry_ms,
                refused,
            } => self.apply(AuthorityEvent::Transport {
                connected,
                retry_ms,
                refused,
            }),
            Msg::Done { id, reply } => self.done(id, reply),
            Msg::Failed {
                id,
                error,
                uncertain,
            } => self.failed_command(id, &error, uncertain),
            Msg::Settings { settings } => {
                self.invalidate_presentation();
                self.local.armed = None;
                if let Err(error) = settings.install(&mut self.core) {
                    self.core.fail(&error);
                }
            }
            Msg::Cursor { at } => {
                if at <= self.core.prompt.text.len() && self.core.prompt.text.is_char_boundary(at) {
                    if self.core.prompt.cursor != at {
                        self.control_revision = self
                            .control_revision
                            .checked_add(1)
                            .expect("view revision exhausted");
                    }
                    self.core.prompt.cursor = at;
                }
            }
            Msg::Act { action } => self.act(action, &mut out),
            Msg::Reset => self.reset(),
        }
        out.retain(|command| {
            let pending = match command {
                Cmd::Pager { id, .. } => Some((*id, Pending::Pager)),
                Cmd::Pick { id, argument, .. } => Some((
                    *id,
                    Pending::Pick {
                        base: self.core.prompt.text.clone(),
                        cursor: self.core.prompt.cursor,
                        start: self.core.prompt.cursor.saturating_sub(argument.len()),
                        revision: self.control_revision,
                    },
                )),
                Cmd::Submit { id, text, .. } => Some((*id, Pending::Submit(text.clone()))),
                Cmd::Command { id, command, .. } => Some((
                    *id,
                    // `/shell` alone puts the shell's words back in the prompt.
                    if command.name == "rewind"
                        || (command.name == "shell" && command.arg.is_none())
                    {
                        Pending::Rewind
                    } else {
                        Pending::Command
                    },
                )),
                Cmd::Answer {
                    id, run, question, ..
                } => Some((*id, Pending::Answer(*run, *question))),
                Cmd::Cancel { id, .. } => Some((*id, Pending::Cancel)),
                Cmd::Snippet { id, .. } => Some((*id, Pending::Snippet)),
                Cmd::SendNow { id, .. } => Some((*id, Pending::SendNow)),
                _ => None,
            };
            if let Some((id, pending)) = pending {
                if !pending.control() && self.effect_pressure() {
                    if let Some((text, cursor, snippet)) = restore.take() {
                        self.core.prompt.set(text);
                        self.core.prompt.cursor = cursor;
                        self.snippet = snippet;
                    }
                    if let Pending::Answer(run, question) = pending {
                        if let Some(ask) = self.core.asking.front_mut()
                            && ask.question.run == run
                            && ask.question.id == question
                        {
                            ask.answering = false;
                        }
                        self.invalidate_presentation();
                    }
                    self.core.message = "too many pending commands; wait for completion".into();
                    return false;
                }
                self.pending.insert(id, pending);
            }
            true
        });
        self.filter_commands();
        self.ask(&mut out);
        if let Some(scroll) = self.scroll_request.take() {
            out.push(match scroll {
                crate::view::Scroll::Page { back } => Cmd::Scroll { back },
                crate::view::Scroll::Latest => Cmd::Latest,
            });
        }
        if let Some(body) = self.core.take_notice() {
            let _ = self.core.take_notification();
            out.push(Cmd::Notify {
                title: self.title(),
                body,
            });
        }
        out
    }
    /// Normal effects share the slot and body budget. Cancel and `SendNow` each
    /// get one separately coalesced, body-free slot.
    fn effect_pressure(&self) -> bool {
        self.pending
            .values()
            .filter(|pending| !pending.control())
            .count()
            >= lh_core::input::PENDING_LIMIT
            || self.pending.values().map(Pending::bytes).sum::<usize>()
                + self
                    .core
                    .pending
                    .iter()
                    .map(String::capacity)
                    .sum::<usize>()
                > 4 * 1024 * 1024 - INPUT_LIMIT
    }

    fn act(&mut self, action: crate::Act, out: &mut Vec<Cmd>) {
        use crate::Act;
        match action {
            Act::Open { id } => {
                self.core.row_click(id);
                if let Err(error) = self.relay() {
                    self.core.fail(&error);
                }
            }
            Act::Cancel { incarnation, run } => {
                if incarnation == self.incarnation && self.run == Some(run) {
                    self.cancel(out);
                }
            }
            Act::Answer {
                incarnation,
                run,
                id: question,
                choice,
            } => {
                if incarnation != self.incarnation {
                    return;
                }
                let action = self.route_answer(run, question, choice, self.now);
                self.emit(action, out);
            }
            Act::Session { id } => out.push(self.session_command(id)),
            Act::Pick {
                revision,
                index,
                take,
            } => {
                if revision == self.control_revision {
                    self.control_revision += 1;
                    self.choose(index, take, out);
                }
            }
            Act::Latest => {
                self.local.scroll = 0;
                out.push(Cmd::Latest);
            }
            Act::Jump { start } => {
                self.core.prompt.leap(start);
                self.refilter();
            }
            Act::Send => {
                // Empty-Enter routing remains a keyboard operation. A generic
                // displayed Send button must not turn into a newer run's
                // SendNow control after its projection has gone stale.
                if !self.core.prompt.text.trim().is_empty() {
                    let action = self.route_send();
                    self.emit(action, out);
                }
            }
            Act::SendNow { incarnation, run } => {
                if incarnation == self.incarnation && self.run == Some(run) {
                    self.send_now(out);
                }
            }
            Act::Transcript => {
                let text = self.core.transcript();
                let id = self.next();
                self.invalidate_presentation();
                out.push(Cmd::Pager { id, text });
            }
        }
    }

    /// The `/session` command the host runs to change the session shown, with
    /// the id a row names when it names one.
    fn session_command(&mut self, arg: Option<String>) -> Cmd {
        let (incarnation, run, seen) = self.identity();
        let id = self.next();
        Cmd::Command {
            id,
            command: Command {
                name: "session".into(),
                arg,
            },
            incarnation,
            run,
            seen,
        }
    }

    /// A page's picker names a match by its absolute index: the list moves
    /// there, and a choice that means to take it fills the prompt and runs it
    /// as Enter would.
    fn choose(&mut self, index: usize, take: bool, out: &mut Vec<Cmd>) {
        let Some(pick) = self.local.pick.as_mut() else {
            return;
        };
        pick.choose(index);
        if take {
            let action = self.route_take(true);
            self.emit(action, out);
        }
    }

    /// The next correlation id: one per command that brings a reply.
    fn next(&mut self) -> u64 {
        self.next_id = self
            .next_id
            .checked_add(1)
            .expect("command ids exhausted before fold");
        self.next_id
    }

    /// The authority this view may control, as every command carries it.
    fn identity(&self) -> (String, Option<u64>, u64) {
        (self.incarnation.clone(), self.run, self.seen)
    }

    fn press(&mut self, at_ms: u64, input: &Input, out: &mut Vec<Cmd>) {
        match input {
            Input::Key(key) => self.key(*key, Moment::from_millis(at_ms), out),
            Input::Paste(text) => self.paste(text.as_deref()),
            Input::Mouse(mouse) => self.mouse(mouse),
        }
    }

    /// One key, at the moment the host read it. A question that waits takes
    /// the key first; the prompt reads what no question and no control key
    /// claimed.
    fn key(&mut self, key: Key, now: Moment, out: &mut Vec<Cmd>) {
        let action = self.route_key(key, now);
        self.emit(action, out);
    }

    fn emit(&mut self, action: Action, out: &mut Vec<Cmd>) {
        match action {
            Action::Send(text) => {
                // Reserve retained queue storage before emitting an effect. A
                // full originating queue must still allow cancel/empty Enter.
                let bytes = self.pending.values().map(Pending::bytes).sum::<usize>()
                    + self
                        .core
                        .pending
                        .iter()
                        .map(String::capacity)
                        .sum::<usize>();
                if self
                    .pending
                    .values()
                    .filter(|pending| !pending.control())
                    .count()
                    + self.core.pending.len()
                    >= lh_core::input::PENDING_LIMIT
                    || bytes + text.capacity() > 4 * 1024 * 1024
                {
                    self.core.prompt.set(text);
                    self.core.message = "too many pending commands; wait for completion".into();
                    return;
                }
                let (incarnation, run, seen) = self.identity();
                let id = self.next();
                out.push(Cmd::Submit {
                    id,
                    text,
                    incarnation,
                    run,
                    seen,
                });
            }
            Action::Run(command) | Action::Confirmed(command) if command.name == "transcript" => {
                let text = self.core.transcript();
                let id = self.next();
                self.invalidate_presentation();
                out.push(Cmd::Pager { id, text });
            }
            Action::Page(text) => {
                let id = self.next();
                self.invalidate_presentation();
                out.push(Cmd::Pager { id, text });
            }
            Action::Pick(name, argument) => {
                let id = self.next();
                out.push(Cmd::Pick {
                    id,
                    name: name.into(),
                    argument,
                });
            }
            Action::Run(command) | Action::Confirmed(command) if command.name == "help" => {
                self.help()
            }
            Action::Run(command) | Action::Confirmed(command) => {
                let (incarnation, run, seen) = self.identity();
                let id = self.next();
                out.push(Cmd::Command {
                    id,
                    command: command.into(),
                    incarnation,
                    run,
                    seen,
                });
            }
            Action::Answer {
                run,
                id: question,
                choice,
            } => {
                let (incarnation, _, _) = self.identity();
                let id = self.next();
                out.push(Cmd::Answer {
                    id,
                    incarnation,
                    run,
                    question,
                    choice,
                });
            }
            Action::Cancel => self.cancel(out),
            Action::Latest => out.push(Cmd::Latest),
            Action::Snippet(start, word, limit) => self.snippet(start, word, limit, out),
            Action::SendNow => self.send_now(out),
            Action::None
            | Action::Quit
            | Action::Edit
            | Action::View(_)
            | Action::Relay
            | Action::Step(_) => {}
        }
    }

    /// Pasted text, or why it does not fit. A question a costly command waits
    /// on takes no text.
    pub fn paste(&mut self, text: Option<&str>) {
        self.invalidate_presentation();
        self.local.armed = None;
        if self.local.confirm.is_some() {
            return;
        }
        let pasted = text.map_or(Err(Error::new("InputLimit")), |text| {
            self.core.prompt.insert(text)
        });
        if let Err(error) = pasted {
            self.core.fail(&error);
        }
        if self.local.pick.is_some() {
            self.refilter();
        }
    }

    /// A text change the page made, in place of the keys a terminal sends.
    /// The prompt is the one thing it edits, and it sends nothing by itself.
    fn edit(&mut self, edit: TextEdit) {
        self.invalidate_presentation();
        self.local.armed = None;
        self.control_revision += 1;
        self.core.message.clear();
        // The prompt moved on, or the page counts bytes another way: the
        // prompt refuses a range it does not hold, never applying it.
        match self.core.prompt.splice(edit.start, edit.end, &edit.text) {
            Ok(verbatim) => {
                if self.local.pick.is_some() {
                    self.refilter();
                } else {
                    self.open_commands();
                }
                // Only an exact textarea edit is already shown. Cleaning can
                // remove bytes or replace CR: send its canonical text/caret
                // through the existing patch path before the next byte edit.
                self.prompt_held =
                    verbatim.then(|| (self.core.prompt.text.clone(), self.core.prompt.cursor));
            }
            Err(error) => {
                self.prompt_held = None;
                self.core.fail(&error);
            }
        }
    }

    /// The pointer: the wheel scrolls the transcript. A press, a drag, and a
    /// release are the page's to resolve against the frame it drew.
    fn mouse(&mut self, mouse: &Mouse) {
        match mouse.code {
            Code::WheelUp => {
                self.core.message.clear();
                self.local.back(WHEEL);
            }
            Code::WheelDown => {
                self.core.message.clear();
                self.local.forward(WHEEL);
            }
            // A press names a cell of the frame, which the page already holds
            // as hits; it calls `hit` with the one it landed on.
            Code::Click | Code::Drag | Code::Release => {}
            _ => {}
        }
    }

    /// Ctrl-C, or the cancel a question's Esc asks for: only a run this view
    /// shows running is this view's to cancel.
    fn cancel(&mut self, out: &mut Vec<Cmd>) {
        if let Some(command) = self.cancel_cmd() {
            out.push(command);
        }
    }

    fn cancel_cmd(&mut self) -> Option<Cmd> {
        if !self.busy
            || self
                .pending
                .values()
                .any(|pending| matches!(pending, Pending::Cancel))
        {
            return None;
        }
        let run = self.run?;
        let (incarnation, _, _) = self.identity();
        let id = self.next();
        Some(Cmd::Cancel {
            id,
            incarnation,
            run,
        })
    }

    fn send_now(&mut self, out: &mut Vec<Cmd>) {
        if self
            .pending
            .values()
            .any(|pending| matches!(pending, Pending::SendNow))
        {
            return;
        }
        if let Some(run) = self.run {
            let id = self.next();
            out.push(Cmd::SendNow {
                id,
                incarnation: self.incarnation.clone(),
                run,
            });
        }
    }
    /// Ask the host which snippet file the `$` word before the cursor names.
    /// Only the host reads the snippet directories, so the word goes out and
    /// the file comes back as `Reply::Snippet`.
    fn snippet(&mut self, start: usize, word: String, limit: usize, out: &mut Vec<Cmd>) {
        let id = self.next();
        // Retain only the routed word, never another copy of the whole draft.
        self.snippet = Some((id, start, format!("${word}")));
        out.push(Cmd::Snippet {
            id,
            start,
            word,
            limit,
        });
    }

    /// A `/` line whose name is being typed opens the commands it matches.
    /// No match, or a space, leaves the list closed.
    fn open_commands(&mut self) {
        self.core.commands(&mut self.local);
    }

    fn refilter(&mut self) {
        self.core.refilter(&mut self.local);
    }

    /// What a host says back to a command this view sent. A reply asks for
    /// nothing further: it is the end of a command, not another one.
    fn done(&mut self, id: u64, reply: Reply) {
        let Some(pending) = self.pending.get(&id) else {
            return;
        };
        if !pending.accepts(&reply) {
            return;
        }
        if let Pending::Answer(run, question) = pending
            && !self
                .core
                .asking
                .front()
                .is_some_and(|ask| ask.question.run == *run && ask.question.id == *question)
        {
            self.pending.remove(&id);
            return;
        }
        // From here the reply is this slot's last word, valid or not.
        let pending = self.pending.remove(&id).expect("accepted completion");
        if matches!(
            &reply,
            Reply::Submitted {
                queued: true,
                log_end: None,
                ..
            }
        ) {
            // A malformed reply is not permission to forget accepted text.
            self.core.fail(&Error::new("AdmissionFenceMissing"));
            return;
        }
        if let Reply::Rewound(text) = &reply {
            // An attachment-only prompt may have an empty body. The slot is
            // already spent; these checks decide only whether the body applies.
            if text.len() > INPUT_LIMIT || text.contains('\0') {
                self.core.fail(&Error::new("InvalidRewindReply"));
                return;
            }
            if let Err(error) = self.core.prompt.recover(&[text]) {
                self.core.fail(&error);
                return;
            }
        }
        match reply {
            Reply::Choices(items) => {
                if let Pending::Pick {
                    base,
                    cursor,
                    start,
                    revision,
                } = pending
                    && revision == self.control_revision
                    && self.core.prompt.text == base
                    && self.core.prompt.cursor == cursor
                    && let Some(head) = base.get(..start)
                    && let Some(word) = base.get(start..cursor)
                {
                    self.control_revision = self
                        .control_revision
                        .checked_add(1)
                        .expect("picker revision exhausted");
                    self.local.pick = Some(crate::pick::Pick::new(
                        crate::pick::Kind::Argument,
                        head,
                        items,
                        word,
                    ));
                }
            }
            Reply::Submitted {
                receipt,
                queued,
                log_end,
            } => {
                if let Pending::Submit(text) = pending
                    && queued
                {
                    // A status or private return can precede the HTTP reply.
                    // Neither may resurrect a consumed/recovered admission.
                    if self.recovered.contains(&receipt) {
                        return;
                    }
                    let end = log_end.expect("queued admission fence checked");
                    if self
                        .queue_status
                        .as_ref()
                        .is_none_or(|(through, receipts)| {
                            *through < end || receipts.contains(&receipt)
                        })
                    {
                        self.core.admitted(text, receipt, end);
                    }
                }
            }
            Reply::Ok | Reply::Answered(true) | Reply::Rewound(_) => {}
            Reply::Answered(false) => {
                self.core.message =
                    "the authority refused the answer; waiting for resolution".into()
            }
            Reply::Snippet(text) => self.spliced(id, text),
            Reply::Stopping(children) => self.core.stopping(children),
        }
    }
    fn failed_command(&mut self, id: u64, error: &str, uncertain: bool) {
        let Some(pending) = self.pending.remove(&id) else {
            return;
        };
        if let Pending::Submit(text) = pending {
            if !uncertain && let Err(error) = self.core.prompt.recover(&[&text]) {
                self.core.fail(&error);
                return;
            }
            self.core.message = if uncertain {
                "may have been sent; waiting for authority"
            } else {
                "not sent; the complete draft was retained"
            }
            .into();
        } else {
            self.host_failed(error);
        }
    }
    /// The snippet answer: the word asked about is replaced, while the prompt
    /// still holds it. A word the answer names nothing for stays as typed.
    fn spliced(&mut self, id: u64, text: Option<String>) {
        if !self
            .snippet
            .as_ref()
            .is_some_and(|(waiting, _, _)| *waiting == id)
        {
            return;
        }
        let Some((_, start, word)) = self.snippet.take() else {
            return;
        };
        let Some(text) = text else {
            return;
        };
        let end = start + word.len();
        let prompt = &self.core.prompt.text;
        let held = prompt.is_char_boundary(start)
            && prompt.is_char_boundary(end)
            && prompt.get(start..end) == Some(word.as_str());
        if !held {
            // The prompt moved on while the host looked: nothing to replace.
            return;
        }
        if let Err(error) = self.core.prompt.splice(start, end, &text) {
            self.core.fail(&error);
        }
    }

    /// A host's own failure, by the name it made. It names itself on the
    /// status line, which is one row, and the prompt is untouched.
    fn host_failed(&mut self, error: &str) {
        let error = if error == "AdapterFailed" {
            "page operation failed; reconnect or reopen this session"
        } else {
            error
        };
        let name = lh_core::text::escape(error, &[]);
        let name: String = name.chars().take(FAILED).collect();
        self.core.message = name;
    }
}

/// The `$` word that ends at `cursor`: where its `$` is, and the name typed
/// after it. A word with a space, a second `$`, or a line break in it is none.
pub(crate) fn snippet_word(text: &str, cursor: usize) -> Option<(usize, &str)> {
    let before = text.get(..cursor)?;
    let start = before.rfind('$')?;
    let word = before.get(start + 1..)?;
    let opened = start == 0 || before[..start].ends_with(char::is_whitespace);
    let whole = !word.chars().any(|ch| ch.is_whitespace() || ch == '$');
    (opened && whole).then_some((start, word))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Act, Size, router::Capabilities};
    use lh_core::input::PENDING_LIMIT;
    fn press(view: &mut View, code: Code, at_ms: u64) -> Vec<Cmd> {
        view.dispatch(Msg::Input {
            at_ms,
            input: Input::Key(Key::new(code)),
        })
    }
    fn control(incarnation: &str, run: Option<u64>, seen: u64) -> AuthorityEvent {
        AuthorityEvent::Control {
            incarnation: incarnation.into(),
            run,
            seen,
        }
    }
    fn authority(view: &mut View) {
        view.apply(control("literal-authority", Some(7), 19));
    }
    fn done(view: &mut View, id: u64, reply: Reply) -> Vec<Cmd> {
        view.dispatch(Msg::Done { id, reply })
    }
    fn rewound(text: &str) -> Reply {
        Reply::Rewound(text.into())
    }
    fn insert(view: &mut View, text: &str) {
        view.dispatch(Msg::Edit(TextEdit {
            start: 0,
            end: 0,
            text: text.into(),
        }));
    }
    fn controls(state: crate::Ui) -> Vec<Act> {
        state.status.into_iter().filter_map(|t| t.action).collect()
    }
    fn resolved(incarnation: &str, run: u64) -> AuthorityEvent {
        AuthorityEvent::Resolved {
            incarnation: incarnation.into(),
            run,
            id: 3,
        }
    }
    fn ask(id: u64) -> AuthorityEvent {
        AuthorityEvent::Approval {
            incarnation: "literal-authority".into(),
            run: 7,
            id,
            tool_call_id: format!("call-{id}"),
            call: "printf literal".into(),
            why: "ask".into(),
            child: None,
        }
    }
    fn present(view: &mut View) {
        view.frame();
        view.presented(view.presentation());
    }
    fn snapshot(incarnation: &str, head: lh_core::Head) -> lh_core::Snapshot {
        lh_core::Snapshot {
            status: None,
            incarnation: incarnation.into(),
            run: None,
            seen: 20,
            busy: false,
            cursor: Default::default(),
            head: lh_core::Head { end: 20, ..head },
        }
    }
    #[test]
    fn snippet_words_include_empty_names_and_stop_at_unicode_whitespace() {
        for (text, cursor, expected) in [
            ("see $no", 7, Some((4, "no"))),
            ("a\t$b", 4, Some((2, "b"))),
            ("$", 1, Some((0, ""))),
            ("no dollar", 9, None),
            ("a$b", 3, None),
            ("", 0, None),
            ("$a$b", 4, None),
            ("$a\u{00a0}b", 5, None),
            ("$a\rb", 4, None),
            ("é $中 suffix", 7, Some((3, "中"))),
            ("é $中", 5, None),
            ("$", 2, None),
        ] {
            assert_eq!(snippet_word(text, cursor), expected, "{text:?} at {cursor}");
        }
    }

    #[test]
    fn bare_snippet_completion_respects_capabilities_and_keeps_the_suffix() {
        for capabilities in [Capabilities::TERMINAL, Capabilities::PAGE] {
            let mut v = View::sample();
            v.capabilities = capabilities;
            v.core.prompt.set("see $ suffix".into());
            v.core.prompt.cursor = 5;
            let commands = press(&mut v, Code::Tab, 0);
            if capabilities == Capabilities::PAGE {
                assert!(commands.is_empty());
                assert_eq!(v.core.prompt.text, "see $\t suffix");
                assert_eq!(v.core.prompt.cursor, 6);
                assert!(v.pending.is_empty());
                continue;
            }
            let [
                Cmd::Snippet {
                    id,
                    start,
                    word,
                    limit,
                },
            ] = commands.as_slice()
            else {
                panic!("bare $ must request configured snippet names");
            };
            assert_eq!((*start, word.as_str(), *limit), (4, "", INPUT_LIMIT - 11));
            assert_eq!(v.core.prompt.text, "see $ suffix");
            assert_eq!(v.core.prompt.cursor, 5);
            assert!(done(&mut v, *id, Reply::Snippet(Some("expanded".into()))).is_empty());
            assert_eq!(v.core.prompt.text, "see expanded suffix");
            assert_eq!(v.core.prompt.cursor, "see expanded".len());
            assert!(v.pending.is_empty());
        }
    }

    #[test]
    fn normalized_textarea_edits_resync_once_before_more_typing() {
        let mut v = View::sample();
        for (start, end, text, expected, cursor, changed) in [
            // A textarea click can move without updating the core's caret.
            (0, 0, "é中", "é中", 5, false),
            (2, 2, "\u{7}", "é中", 2, true),
            (2, 2, "🙂", "é🙂中", 6, false),
            (0, 9, "AB", "AB", 2, false),
            (2, 2, "x\u{7}y", "ABxy", 4, true),
            (4, 4, "Q", "ABxyQ", 5, false),
            (2, 4, "é\u{85}中", "ABé中Q", 7, true),
            (7, 7, "🙂", "ABé中🙂Q", 11, false),
            (11, 11, "\u{7}", "ABé中🙂Q", 11, true),
            (7, 11, "", "ABé中Q", 7, false),
        ] {
            let text = text.into();
            assert!(
                v.dispatch(Msg::Edit(TextEdit { start, end, text }))
                    .is_empty()
            );
            let ui = v.state();
            assert_eq!(v.core.prompt.text, expected);
            assert_eq!(v.core.prompt.cursor, cursor);
            assert_eq!(ui.prompt.changed, changed);
            assert_eq!(ui.prompt.text.as_deref(), changed.then_some(expected));
            assert_eq!(ui.prompt.cursor, cursor);
            assert!(!v.state().prompt.changed, "canonical patch is sent once");
        }
    }

    #[test]
    fn projected_controls_refuse_a_successor_run_or_incarnation_before_repaint() {
        for (incarnation, run) in [("literal-authority", 8), ("replacement-authority", 7)] {
            let mut v = View::sample();
            authority(&mut v);
            v.running();
            v.core.queued("queued original");
            let shown = v.state();
            let send = shown.send.clone();
            let actions = controls(shown);
            let inc = "literal-authority".to_string();
            assert_eq!(
                actions,
                [
                    Act::Cancel {
                        incarnation: inc.clone(),
                        run: 7
                    },
                    Act::SendNow {
                        incarnation: inc,
                        run: 7
                    },
                ]
            );
            assert_eq!(send, actions[1]);
            v.apply(control(incarnation, Some(run), 29));
            let next_id = v.next_id;
            for action in actions.into_iter().chain([send]) {
                assert!(v.dispatch(Msg::Act { action }).is_empty());
            }
            assert_eq!(v.next_id, next_id, "stale controls emit no correlation");
            assert!(v.pending.is_empty());
            // A pre-queue ordinary Send projection must not silently become
            // an empty-Enter operation on the current run either.
            assert!(v.dispatch(Msg::Act { action: Act::Send }).is_empty());
            v.core.queued("replacement queued original");
            let current = v.state();
            let send = current.send.clone();
            let incarnation = incarnation.to_string();
            assert_eq!(
                send,
                Act::SendNow {
                    incarnation: incarnation.clone(),
                    run
                }
            );
            let cancel = controls(current).swap_remove(0);
            let action = cancel.clone();
            assert!(
                matches!(v.dispatch(Msg::Act { action }).as_slice(), [Cmd::Cancel { incarnation: target, run: target_run, .. }]
                if *target == incarnation && *target_run == run)
            );
            assert!(
                matches!(v.dispatch(Msg::Act { action: send }).as_slice(), [Cmd::SendNow { incarnation: target, run: target_run, .. }]
                if *target == incarnation && *target_run == run)
            );
            assert!(v.dispatch(Msg::Act { action: cancel }).is_empty());
        }
        for body in [
            serde_json::json!({"type":"cancel"}),
            serde_json::json!({"type":"send_now","run":7}),
        ] {
            assert!(serde_json::from_value::<Act>(body).is_err());
        }
    }

    #[test]
    fn projected_send_now_does_not_change_raw_empty_enter_or_draft_sending() {
        let mut v = View::sample();
        authority(&mut v);
        v.core.queued("accepted original");
        assert!(v.dispatch(Msg::Act { action: Act::Send }).is_empty());
        assert!(matches!(
            press(&mut v, Code::Enter, 0).as_slice(),
            [Cmd::SendNow { run: 7, .. }]
        ));
        v.core.prompt.set("newer draft".into());
        assert_eq!(v.state().send, Act::Send);
        assert!(matches!(
            v.dispatch(Msg::Act { action: Act::Send }).as_slice(),
            [Cmd::Submit { text, run: Some(7), .. }] if text == "newer draft"
        ));
    }

    #[test]
    fn a_cancel_that_leaves_children_running_says_so_and_how_to_stop_them() {
        let mut v = View::sample();
        for (children, said) in [(1, "1 child"), (3, "3 children")] {
            let id = v.next();
            v.pending.insert(id, Pending::Cancel);
            let done = serde_json::json!({
                "type": "done", "id": id, "reply": {"type": "stopping", "reply": children},
            });
            v.dispatch(serde_json::from_value(done).unwrap());
            assert!(!v.pending.contains_key(&id));
            assert_eq!(
                v.core.body.last().unwrap().line.text(),
                format!("stopping \u{b7} {said} still running \u{b7} cancel again to stop them")
            );
        }
        // A plain stop says nothing more; no other command takes this reply.
        let rows = v.core.body.len();
        for (pending, reply, kept) in [
            (Pending::Cancel, Reply::Ok, false),
            (Pending::SendNow, Reply::Stopping(1), true),
        ] {
            let id = v.next();
            v.pending.insert(id, pending);
            done(&mut v, id, reply);
            assert_eq!(v.pending.contains_key(&id), kept);
            assert_eq!(v.core.body.len(), rows);
        }
    }

    fn rewind_view() -> View {
        let mut v = View::sample();
        v.apply(control("literal-authority", None, 19));
        v
    }
    fn rewind_id(v: &mut View) -> u64 {
        v.core.prompt.set("/rewind 2".into());
        let commands = press(v, Code::Enter, 0);
        let [Cmd::Command { id, command, .. }] = commands.as_slice() else {
            panic!("one rewind command")
        };
        assert_eq!(command.name, "rewind");
        assert_eq!(command.arg.as_deref(), Some("2"));
        assert!(matches!(v.pending[id], Pending::Rewind));
        *id
    }
    fn reseed(v: &mut View, incarnation: &str, reset: bool) {
        let snapshot = snapshot(incarnation, Default::default());
        v.apply(if reset {
            AuthorityEvent::Reset { snapshot }
        } else {
            AuthorityEvent::Snapshot(snapshot)
        });
    }
    fn recall(v: &mut View, at_ms: u64) -> String {
        v.core.prompt.set(String::new());
        press(v, Code::Up, at_ms);
        v.core.prompt.text.clone()
    }
    #[test]
    fn rewind_result_before_or_after_document_reseed_is_retained_once() {
        let text = "first removed é中\nsecond line\n\nlast line";
        for reset in [false, true] {
            for result_first in [false, true] {
                let mut v = rewind_view();
                let id = rewind_id(&mut v);
                if !result_first {
                    reseed(&mut v, "literal-authority", reset);
                    assert!(matches!(v.pending[&id], Pending::Rewind));
                }
                let restored = done(&mut v, id, rewound(text));
                assert!(restored.is_empty(), "restoring a prompt never submits it");
                if result_first {
                    reseed(&mut v, "literal-authority", reset);
                }
                assert_eq!(v.core.prompt.text, text);
                assert!(!v.pending.contains_key(&id));
                done(
                    &mut v,
                    id,
                    rewound("duplicate must not replace or enter history"),
                );
                assert_eq!(recall(&mut v, 1), text);
                // Up walks a multi-line prompt's rows before older history.
                v.core.prompt.cursor = 0;
                press(&mut v, Code::Up, 2);
                assert_eq!(v.core.prompt.text, "/rewind 2", "only one history entry");
            }
        }
    }
    #[test]
    fn rewind_keeps_new_typing_caret_and_scroll_and_recovers_the_whole_prompt() {
        let mut v = rewind_view();
        let id = rewind_id(&mut v);
        insert(&mut v, "newer é中\ntyping");
        v.dispatch(Msg::Cursor { at: 3 });
        v.core.prompt.scroll = 2;
        done(&mut v, id, rewound("removed first\nremoved second"));
        assert_eq!(v.core.prompt.text, "newer é中\ntyping");
        assert_eq!(v.core.prompt.cursor, 3);
        assert_eq!(v.core.prompt.scroll, 2);
        assert_eq!(recall(&mut v, 1), "removed first\nremoved second");
    }
    #[test]
    fn rewind_id_and_kind_are_checked_before_spending_the_id() {
        let mut v = rewind_view();
        let id = rewind_id(&mut v);
        for (reply_id, reply) in [
            (id + 1, rewound("wrong id")),
            (id, Reply::Ok),
            (id, Reply::Answered(true)),
            (id, Reply::Choices(Vec::new())),
        ] {
            done(&mut v, reply_id, reply);
            assert!(matches!(v.pending[&id], Pending::Rewind));
            assert!(v.core.prompt.text.is_empty());
        }
        done(&mut v, id, rewound("bad\0body"));
        assert!(!v.pending.contains_key(&id));
        assert_eq!(v.core.message, "InvalidRewindReply");
        let id = rewind_id(&mut v);
        done(&mut v, id, Reply::Rewound("é".repeat(INPUT_LIMIT / 2 + 1)));
        assert!(!v.pending.contains_key(&id));
        assert_eq!(v.core.message, "InvalidRewindReply");
        for reply in [
            serde_json::json!({"type": "rewound"}),
            serde_json::json!({"type": "rewound", "reply": null}),
            serde_json::json!({"type": "rewound", "reply": 7}),
            serde_json::json!({"type": "rewound", "reply": {"text": "body"}}),
        ] {
            let body = serde_json::json!({"type": "done", "id": id, "reply": reply});
            assert!(serde_json::from_value::<Msg>(body).is_err());
        }
        let id = rewind_id(&mut v);
        let text = "é".repeat(INPUT_LIMIT / 2);
        done(&mut v, id, rewound(&text));
        assert_eq!(v.core.prompt.text, text, "exact byte limit is admitted");
        assert!(!v.pending.contains_key(&id));

        v.core.prompt.set("/name literal".into());
        let commands = press(&mut v, Code::Enter, 1);
        let [Cmd::Command { id, .. }] = commands.as_slice() else {
            panic!("one ordinary command")
        };
        done(&mut v, *id, rewound("not a rewind"));
        assert!(matches!(v.pending[id], Pending::Command));
        assert!(v.core.prompt.text.is_empty());
        done(&mut v, *id, Reply::Ok);
        assert!(!v.pending.contains_key(id));
    }
    #[test]
    fn a_rewind_recovery_failure_consumes_the_completion() {
        let mut v = rewind_view();
        let id = rewind_id(&mut v);
        let draft = "x".repeat(4 * INPUT_LIMIT);
        v.core.prompt.set(draft.clone());
        v.core.prompt.cursor = 3;
        done(&mut v, id, rewound("whole\nreturn"));
        assert_eq!(v.core.prompt.text, draft);
        assert_eq!(v.core.prompt.cursor, 3);
        assert_eq!(v.core.message, "RecoveryLimit");
        assert!(!v.pending.contains_key(&id));
        // A fresh completion still admits an attachment-only empty body.
        v.core.prompt.set(String::new());
        let empty = rewind_id(&mut v);
        done(&mut v, empty, rewound(""));
        assert!(!v.pending.contains_key(&empty));
        assert_eq!(v.core.prompt.text, "");
        assert_eq!(v.core.message, "", "an empty body is admitted");
        // A reply to the spent id cannot replace the prompt or enter history.
        v.core.message = "sentinel".into();
        done(&mut v, id, rewound("must be ignored"));
        assert_eq!(v.core.prompt.text, "");
        assert_eq!(v.core.message, "sentinel");
    }
    #[test]
    fn a_malformed_submit_reply_frees_its_slot() {
        let mut v = rewind_view();
        let id = v.next();
        v.pending.insert(id, Pending::Submit("accepted".into()));
        done(
            &mut v,
            id,
            Reply::Submitted {
                receipt: Receipt {
                    input: 1,
                    client: "literal".into(),
                    id,
                },
                queued: true,
                log_end: None,
            },
        );
        assert!(v.pending.is_empty());
        assert_eq!(v.core.message, "AdmissionFenceMissing");
    }
    #[test]
    fn a_malformed_rewind_reply_frees_its_slot() {
        let mut v = rewind_view();
        let id = rewind_id(&mut v);
        done(&mut v, id, rewound("bad\0body"));
        assert!(v.pending.is_empty());
        assert_eq!(v.core.message, "InvalidRewindReply");
    }
    #[test]
    fn a_rewind_recover_failure_frees_its_slot() {
        let mut v = rewind_view();
        let id = rewind_id(&mut v);
        v.core.prompt.set("x".repeat(4 * INPUT_LIMIT));
        done(&mut v, id, rewound("whole\nreturn"));
        assert!(v.pending.is_empty());
        assert_eq!(v.core.message, "RecoveryLimit");
    }
    #[test]
    fn reset_keeps_a_lost_link_lost() {
        let mut v = View::sample();
        v.dispatch(Msg::Transport {
            connected: false,
            retry_ms: None,
            refused: None,
        });
        v.dispatch(Msg::Reset);
        assert!(!v.connected);
        assert!(!v.state().can_send);
    }
    #[test]
    fn explicit_reset_and_new_authorities_fence_late_rewind_completions() {
        for fence in 0..4 {
            let mut v = rewind_view();
            let old = rewind_id(&mut v);
            match fence {
                0 => {
                    v.dispatch(Msg::Reset);
                    v.apply(control("literal-authority", None, 20));
                }
                1 => v.apply(control("new-authority", None, 20)),
                _ => reseed(&mut v, "new-authority", fence == 3),
            }
            let new = rewind_id(&mut v);
            assert!(new > old);
            done(&mut v, old, rewound("stale private body"));
            assert!(v.core.prompt.text.is_empty());
            assert!(v.pending.contains_key(&new));
            done(&mut v, new, rewound("current\nprivate body"));
            assert_eq!(v.core.prompt.text, "current\nprivate body");
        }
    }
    #[test]
    fn failed_rewind_completions_never_restore_or_retry_a_late_result() {
        for uncertain in [false, true] {
            let mut v = rewind_view();
            let id = rewind_id(&mut v);
            v.core.prompt.set("new typing".into());
            v.core.prompt.cursor = 2;
            let error = "RewindFailed".into();
            assert!(
                v.dispatch(Msg::Failed {
                    id,
                    error,
                    uncertain
                })
                .is_empty()
            );
            done(&mut v, id, rewound("late\nbody"));
            assert_eq!(v.core.prompt.text, "new typing");
            assert_eq!(v.core.prompt.cursor, 2);
            assert!(!v.pending.contains_key(&id));
        }
    }
    #[test]
    fn rewind_and_ime_reconcile_keep_both_complete_texts_in_either_order() {
        let composed = "new composed é中\nall lines";
        let reconcile = |v: &mut View| {
            let base = String::new();
            v.dispatch(Msg::Reconcile {
                base,
                text: composed.into(),
            });
        };
        for result_first in [false, true] {
            let mut v = rewind_view();
            let id = rewind_id(&mut v);
            if !result_first {
                reconcile(&mut v);
                v.dispatch(Msg::Cursor { at: 3 });
            }
            done(&mut v, id, rewound("removed\nwhole prompt"));
            if result_first {
                reconcile(&mut v);
                assert_eq!(v.core.prompt.text, "removed\nwhole prompt");
                assert_eq!(recall(&mut v, 1), composed);
            } else {
                assert_eq!(v.core.prompt.text, composed);
                assert_eq!(v.core.prompt.cursor, 3);
            }
            recall(&mut v, 2);
            if result_first {
                v.core.prompt.cursor = 0;
                press(&mut v, Code::Up, 3);
            }
            assert_eq!(v.core.prompt.text, "removed\nwhole prompt");
        }
    }
    #[test]
    fn outstanding_rewinds_use_the_existing_bounded_effect_slots() {
        let mut v = rewind_view();
        for _ in 0..PENDING_LIMIT {
            rewind_id(&mut v);
        }
        reseed(&mut v, "literal-authority", true);
        assert_eq!(v.pending.len(), PENDING_LIMIT);
        v.core.prompt.set("/rewind 2".into());
        assert!(press(&mut v, Code::Enter, 1).is_empty());
        assert_eq!(v.core.prompt.text, "/rewind 2");
        assert_eq!(v.pending.len(), PENDING_LIMIT);
    }

    #[test]
    fn completion_ids_kind_reset_and_new_typing_are_fenced() {
        let mut v = View::sample();
        authority(&mut v);
        insert(&mut v, "first draft");
        let commands = press(&mut v, Code::Enter, 0);
        let Cmd::Submit { id, text, .. } = &commands[0] else {
            panic!("one submit")
        };
        assert_eq!(text, "first draft");
        insert(&mut v, "newer typing");
        done(&mut v, *id, Reply::Answered(true));
        let kept = v.pending.contains_key(id);
        assert!(kept, "wrong kind cannot consume a pending effect");
        for (id, uncertain) in [(*id + 1, false), (*id, true)] {
            let error = "network".into();
            v.dispatch(Msg::Failed {
                id,
                error,
                uncertain,
            });
            assert_eq!(v.core.prompt.text, "newer typing");
        }
        assert_eq!(v.core.message, "may have been sent; waiting for authority");
        v.reset();
        done(&mut v, *id, Reply::Ok);
        assert!(v.pending.is_empty());
    }
    #[test]
    fn one_answer_remains_until_exact_authoritative_resolution() {
        let mut v = View::sample();
        authority(&mut v);
        v.apply(ask(3));
        present(&mut v);
        let commands = press(&mut v, Code::Char('y'), 0);
        let Cmd::Answer {
            id, run, question, ..
        } = commands[0]
        else {
            panic!("answer")
        };
        assert_eq!((run, question), (7, 3));
        assert!(v.core.asking());
        assert!(press(&mut v, Code::Char('y'), 1).is_empty());
        done(&mut v, id, Reply::Answered(true));
        assert!(v.core.asking(), "HTTP success is not resolution");
        for (incarnation, run, asking) in [
            ("other", 7, true),
            ("literal-authority", 8, true),
            ("literal-authority", 7, false),
        ] {
            v.apply(resolved(incarnation, run));
            assert_eq!(v.core.asking(), asking);
        }
    }
    #[test]
    fn consent_requires_the_exact_flushed_presentation_and_never_spends_a_successor() {
        let y = Code::Char('y');
        for capabilities in [Capabilities::TERMINAL, Capabilities::PAGE] {
            let mut v = View::sample();
            v.capabilities = capabilities;
            authority(&mut v);
            v.apply(ask(3));
            for _ in 0..3 {
                assert!(press(&mut v, y, 0).is_empty());
            }
            v.frame();
            let old = v.presentation();
            v.presented(old.clone());
            assert!(matches!(
                press(&mut v, y, 0).as_slice(),
                [Cmd::Answer { question: 3, .. }]
            ));
            v.apply(resolved("literal-authority", 7));
            v.apply(ask(4));
            for _ in 0..3 {
                assert!(press(&mut v, y, 0).is_empty());
            }
            v.presented(old);
            assert!(press(&mut v, y, 0).is_empty());
            v.frame();
            let before_resize = v.presentation();
            v.resize(Size {
                width: 79,
                height: 24,
            });
            v.presented(before_resize);
            assert!(press(&mut v, y, 0).is_empty());
            present(&mut v);
            v.dispatch(Msg::Input {
                at_ms: 0,
                input: Input::Paste(Some("yyy".into())),
            });
            assert_eq!(v.core.prompt.text, "yyy");
            assert!(!v.core.asking.front().unwrap().answering);
            v.core.prompt.set(String::new());
            assert!(press(&mut v, y, 0).is_empty(), "paste is not consent");
            present(&mut v);
            assert!(matches!(
                press(&mut v, y, 0).as_slice(),
                [Cmd::Answer { question: 4, .. }]
            ));
        }
    }

    #[test]
    fn carried_view_scenarios_have_declared_commands_and_warm_record_totals() {
        for capabilities in [Capabilities::TERMINAL, Capabilities::PAGE] {
            for (draft, queued, expected) in [
                ("", true, "send_now"),
                ("/compact literal summary", false, "compact"),
                ("", false, "idle"),
            ] {
                let mut v = View::sample();
                v.capabilities = capabilities;
                v.apply(control("literal", Some(7), 19));
                v.core.prompt.set(draft.into());
                if queued {
                    v.core.pending.push("queued original".into());
                }
                let commands = press(&mut v, Code::Enter, 0);
                match expected {
                    "send_now" => {
                        assert!(matches!(commands.as_slice(), [Cmd::SendNow { run: 7, .. }]))
                    }
                    "compact" => assert!(
                        matches!(commands.as_slice(),[Cmd::Command{command:Command{name,arg:Some(arg)},..}] if name=="compact"&&arg=="literal summary")
                    ),
                    _ => assert!(commands.is_empty()),
                }
            }
            let mut v = View::sample();
            v.capabilities = capabilities;
            let mut total = lh_core::usage::UsageTotal::default();
            let usage = serde_json::json!({"prompt_tokens":100,"completion_tokens":1,"cost":0.25});
            let exchange = lh_core::record::Attempt {
                attempt: 1,
                http_status: 200,
                usage: Some(lh_core::usage::Usage::parse(&usage).unwrap()),
                ..Default::default()
            };
            let phase = lh_core::warming::Phase::Idle;
            let warm = lh_core::record::Warm {
                at_ms: 20,
                phase,
                source: 19,
                exchange,
            };
            warm.count(&mut total);
            let record = lh_core::wire::Recorded::Warm(warm);
            let event = AuthorityEvent::Recorded { at: 20, record };
            assert!(v.dispatch(Msg::Authority { event }).is_empty());
            assert_eq!(v.core.usage.prompt, 0);
            for reset in [false, true] {
                if reset {
                    let head = lh_core::Head {
                        warming: total.clone(),
                        warm_requests: 1,
                        ..Default::default()
                    };
                    let snapshot = snapshot("literal", head);
                    v.apply(AuthorityEvent::Reset { snapshot });
                }
                assert_eq!(v.core.warm_requests, 1);
                assert_eq!(v.core.warming_usage.prompt, 100);
                assert_eq!(v.core.warming_usage.cost_usd, 0.25);
            }
        }
    }
}
