//! The reducer: one message in, the commands the host must run out. A page and
//! a terminal drive the same fold, so nothing here reads a clock, writes a
//! byte, or holds a host's path: time arrives in `Msg::Tick` and
//! `Msg::Input { at_ms }`, and every command names one thing the authority or
//! the host's own machinery does next.
use crate::{
    Size,
    input::{Input, Mouse},
    pick::Kind,
    prompt::INPUT_LIMIT,
    scene::{HitKind, Scene},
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
    wire::Recorded,
};
use serde::{Deserialize, Serialize};

/// Rows one notch of the wheel moves, as the terminal reads it.
const WHEEL: usize = 3;
/// What a click on an approval that is no longer the one waiting says.
const STALE_ANSWER: &str = "that call is no longer the one waiting";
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

/// A surface the host lends the view: an editor or a pager, its own choice of
/// which. The view keeps folding while it is open; the result comes back as
/// `Reply::Paged`, and only then is the frame rebuilt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Modal {
    pub title: String,
    pub text: String,
}

/// What the authority says about the run, when a view asks. `claim` asks it
/// for the run itself, which only a host that will control it sets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    #[serde(default)]
    pub run: Option<u64>,
    #[serde(default)]
    pub busy: bool,
}

/// What a view asks its host to do. A command with a reply takes the view's
/// next correlation `id`, and the identity of the authority it saw, so a late
/// one cannot act on a newer process. `Wait`, `Copy`, `Notify`, and `Modal`
/// answer nothing and carry no id.
///
/// The wire form is internally tagged: `{"type":"submit",…}`. A newtype of a
/// plain string cannot carry a tag, so `Copy` names its text.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Cmd {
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
    /// Ask the authority what the run is doing. The reply is `Reply::Status`.
    Status { id: u64, claim: bool },
    /// Read the log from `from`, at most `limit` bytes. The reply is
    /// `Reply::Records`.
    ReadLog { id: u64, from: u64, limit: u64 },
    /// Which snippet file the `$` word at `start` names, replacing at most
    /// `limit` bytes of prompt. The reply is `Reply::Snippet`.
    Snippet {
        id: u64,
        start: usize,
        word: String,
        limit: usize,
    },
    /// A host timer: send no message, wait, and carry on. Fire and forget.
    Wait { ms: u32 },
    /// The host's clipboard. Fire and forget, and native hosts only.
    Copy { text: String },
    /// A desktop notification. Fire and forget, and native hosts only.
    Notify { title: String, body: String },
    /// Lend the view a surface. The result arrives as `Reply::Paged`.
    Modal(Modal),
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
    Status(Status),
    Receipt(Receipt),
    /// The authority took the answer, or refused it as stale.
    Answered(bool),
    Records(Vec<Recorded>),
    /// The file the `$` word names, or none when it names nothing.
    Snippet(Option<String>),
    /// The text a lent surface came back with, or none when it came back as
    /// it went.
    Paged(Option<String>),
    Acked,
    Ok,
}

/// One thing that happened, as a view hears it. No arm is left to a wildcard:
/// a message this build does not know is a decode failure, which the loader
/// reports rather than guessing at.
// A message is decoded and dispatched at once, so the event it carries is
// never held beside another: boxing it would put an allocation on every one.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Msg {
    /// A key, a paste, or a pointer event, at the host's clock.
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
        error: String,
    },
    /// A click on a span of the frame, as the scene carried it: the kind of
    /// hit, and the value a pick row names.
    Hit {
        kind: HitKind,
        #[serde(default)]
        value: String,
    },
    /// A choice from the page's own picker: the absolute index of the match,
    /// counted from the list's first, and whether the choice takes it.
    Choose {
        index: usize,
        #[serde(default)]
        take: bool,
    },
    Reset,
}

/// The frame the view draws now, for a host that names the pair.
pub fn view(view: &mut View) -> Scene<'static> {
    view.scene()
}

/// One message into the view, for a host that names the pair.
pub fn update(view: &mut View, msg: Msg) -> Vec<Cmd> {
    view.dispatch(msg)
}

impl View {
    /// Fold one message and say what the host must do next, in order. The
    /// clock is the one the message carries; nothing here sleeps or reads one.
    pub fn dispatch(&mut self, msg: Msg) -> Vec<Cmd> {
        let mut out = Vec::new();
        match msg {
            Msg::Input { at_ms, input } => self.press(at_ms, &input, &mut out),
            Msg::Edit(edit) => self.edit(edit),
            Msg::Resize(size) => self.resize(size),
            Msg::Tick { now_ms } => self.tick(now_ms),
            Msg::Authority { event } => self.authority(event, &mut out),
            Msg::Transport {
                connected,
                retry_ms,
                refused,
            } => self.transport(connected, retry_ms, refused, &mut out),
            Msg::Done { id, reply } => self.done(id, reply),
            Msg::Failed { error } => self.host_failed(&error),
            Msg::Hit { kind, value } => {
                out.extend(self.hit(kind, &value));
            }
            Msg::Choose { index, take } => self.choose(index, take, &mut out),
            Msg::Reset => self.reset(),
        }
        out
    }

    /// What a click on a span of the frame this view drew does. The page
    /// resolves the row's own hit, so the answer names the question it
    /// landed on and no other.
    pub fn hit(&mut self, kind: HitKind, value: &str) -> Option<Cmd> {
        match kind {
            HitKind::AnswerYes => self.answer_click(Approval::AllowOnce, value),
            HitKind::AnswerNo => self.answer_click(Approval::Deny, value),
            HitKind::Cancel => self.cancel_cmd(),
            HitKind::Pick => {
                let index = value.parse().ok()?;
                self.local.pick.as_mut()?.choose(index);
                None
            }
            HitKind::Latest => {
                self.local.scroll = 0;
                None
            }
            HitKind::JumpStart | HitKind::JumpEnd => {
                self.core.prompt.leap(kind == HitKind::JumpStart);
                self.refilter();
                None
            }
            HitKind::Session => Some(self.session_command(None)),
            // A running child's row opens that child's session.
            HitKind::Child if !value.is_empty() => Some(self.session_command(Some(value.into()))),
            HitKind::Child => None,
            HitKind::None => None,
        }
    }

    /// `/session`, with the id a row names when it names one: the command the
    /// host runs to change the session shown.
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
            self.take(true, out);
        }
    }

    /// The next correlation id: one per command that brings a reply.
    fn next(&mut self) -> u64 {
        self.next_id = self.next_id.wrapping_add(1);
        self.next_id
    }

    /// The authority this view may control, as every command carries it.
    fn identity(&self) -> (String, Option<u64>, u64) {
        (self.incarnation.clone(), self.run, self.seen)
    }

    /// One input event: a key, a paste, or the pointer.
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
        self.core.message.clear();
        if self.local.confirm.is_some() {
            // The question a costly command waits on takes the key first: yes
            // runs the command it names, and anything else closes it.
            if let Action::Confirmed(command) = self.local.confirm_key(key) {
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
            return;
        }
        // A waiting approval takes the key: y and n answer the call shown, esc
        // and ctrl-c cancel the turn, and anything else restarts the guard. A
        // list of this view's own is open on top of it, so it answers nothing.
        let open = self.local.pick.is_some();
        match self.core.answer(&Input::Key(key), now, open) {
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
            // A page keeps no process to exit and no queue of its own to send.
            Action::Quit | Action::SendNow | Action::Relay | Action::Step(_) | Action::Page(_) => {}
            Action::None
            | Action::Send(_)
            | Action::Run(_)
            | Action::Pick(_, _)
            | Action::Confirmed(_)
            | Action::Edit
            | Action::View(_)
            | Action::Snippet(_, _, _, _) => match key.code {
                Code::Enter if self.local.pick.is_some() => self.take(true, out),
                Code::Enter if key.shift => self.edit_key(key),
                Code::Enter => self.submit(out),
                Code::Esc => self.close(),
                Code::Char('c') if key.control => self.cancel(out),
                // The palette stands over the draft, or opens a command line
                // when there is nothing to write over.
                Code::Char('p' | 'k') if key.control && !key.alt => {
                    self.core.palette(&mut self.local);
                }
                Code::Up | Code::Down if self.local.pick.is_some() => {
                    let down = key.code == Code::Down;
                    if let Some(pick) = self.local.pick.as_mut() {
                        pick.step(down);
                    }
                }
                // Shift and the arrows read the transcript, as the page keys do,
                // and Ctrl-Down is the way back to its newest row.
                Code::Up | Code::Down if key.shift => self.scroll(key.code == Code::Down),
                Code::Down if key.control => self.local.scroll = 0,
                // Alt and the arrows read the prompt's own hidden rows.
                Code::Up | Code::Down if key.alt => self.window(key.code == Code::Down),
                Code::PageUp | Code::PageDown => self.scroll(key.code == Code::Down),
                // A page has no sessions of its own to step through; the
                // list it can open is what it offers.
                Code::Left | Code::Right if key.control => {
                    out.push(self.session_command(None));
                }
                Code::Tab => self.complete_key(out),
                _ => self.edit_key(key),
            },
        }
    }

    /// Pasted text, or why it does not fit. A question a costly command waits
    /// on takes no text.
    fn paste(&mut self, text: Option<&str>) {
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
        self.core.message.clear();
        // The prompt moved on, or the page counts bytes another way: the
        // prompt refuses a range it does not hold, never applying it.
        match self.core.prompt.splice(edit.start, edit.end, &edit.text) {
            Ok(()) if self.local.pick.is_some() => self.refilter(),
            Ok(()) => self.open_commands(),
            Err(error) => self.core.fail(&error),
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
            // A pointer event carries no keyboard key.
            _ => {}
        }
    }

    /// Move the window over the prompt one row further back, or nearer the
    /// cursor: what Alt and the arrows do.
    fn window(&mut self, down: bool) {
        let width = self.local.width.max(1);
        let rows = crate::line::layout(
            &self.core.prompt.text,
            "",
            "",
            width,
            self.core.prompt.cursor,
        )
        .0
        .len();
        self.core.prompt.window(!down, rows);
    }

    /// Read the transcript a page further back, or nearer its newest row.
    fn scroll(&mut self, down: bool) {
        let page = self.local.page();
        match down {
            true => self.local.forward(page),
            false => self.local.back(page),
        }
    }

    /// One editing key, read by the prompt.
    fn edit_key(&mut self, key: Key) {
        match self.core.prompt.key(key) {
            // A key that did nothing leaves a list where it was.
            Ok(false) => {}
            Ok(true) if self.local.pick.is_some() => self.refilter(),
            Ok(true) => self.open_commands(),
            Err(error) => self.core.fail(&error),
        }
    }

    /// Esc closes the list or the question this view opened, and nothing else.
    fn close(&mut self) {
        self.core.close_pick(&mut self.local);
        self.local.confirm = None;
    }

    /// Enter: the list's choice when one is open, else the prompt, sent or
    /// run as the `/` command it names.
    fn submit(&mut self, out: &mut Vec<Cmd>) {
        self.local.pick = None;
        let text = self.core.prompt.text.clone();
        if text.trim().is_empty() {
            return;
        }
        // A line that names no command sends nothing, and keeps its text for
        // its author to fix.
        let parsed = match text.strip_prefix('/') {
            Some(line) => match command::parse(line, &self.core.aliases) {
                Ok(command) => Some(command),
                Err(error) => {
                    self.core.fail(&error);
                    return;
                }
            },
            None => None,
        };
        let (incarnation, run, seen) = self.identity();
        let id = self.next();
        let command = match parsed {
            Some(command) => Cmd::Command {
                id,
                command: command.into(),
                incarnation,
                run,
                seen,
            },
            None => Cmd::Submit {
                id,
                text: text.clone(),
                incarnation,
                run,
                seen,
            },
        };
        self.core.prompt.sent();
        self.core.prompt.remember(&text);
        self.local.scroll = 0;
        out.push(command);
    }

    /// Ctrl-C, or the cancel a question's Esc asks for: only a run this view
    /// shows running is this view's to cancel.
    fn cancel(&mut self, out: &mut Vec<Cmd>) {
        if let Some(command) = self.cancel_cmd() {
            out.push(command);
        }
    }

    /// The cancel a run this view shows running earns, and no other.
    fn cancel_cmd(&mut self) -> Option<Cmd> {
        if !self.busy {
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

    /// The answer a click on the question's own hint carries: the question
    /// `presented`, the id the page drew it for, and no other. A click drawn
    /// for a question that is gone, a held Enter on its button among them,
    /// answers nothing.
    fn answer_click(&mut self, choice: Approval, presented: &str) -> Option<Cmd> {
        // A list or a question of this view's is open on top: the hints are
        // not what the pointer is on.
        if self.local.pick.is_some() || self.local.confirm.is_some() {
            return None;
        }
        let waiting = self.core.asking.front()?.question.id;
        if presented.parse() != Ok(waiting) {
            self.core.message = STALE_ANSWER.into();
            return None;
        }
        let ask = self.core.asking.pop_front()?;
        let (incarnation, _, _) = self.identity();
        let id = self.next();
        Some(Cmd::Answer {
            id,
            incarnation,
            run: ask.question.run,
            question: ask.question.id,
            choice,
        })
    }

    /// Tab: fill in from the list this view opened, complete a `/` name, or
    /// ask the host which file a `$` word names.
    fn complete_key(&mut self, out: &mut Vec<Cmd>) {
        if self.local.pick.is_some() {
            self.take(false, out);
            return;
        }
        let (text, cursor) = (self.core.prompt.text.clone(), self.core.prompt.cursor);
        if text.starts_with('/') && !text.contains('\n') {
            self.complete();
            return;
        }
        self.snippet(&text, cursor, out);
    }

    /// Ask the host which snippet file the `$` word before the cursor names.
    /// Only the host reads the snippet directories, so the word goes out and
    /// the file comes back as `Reply::Snippet`.
    fn snippet(&mut self, text: &str, cursor: usize, out: &mut Vec<Cmd>) {
        let Some((start, word)) = snippet_word(text, cursor) else {
            return;
        };
        // Room for the replacement: what the prompt has free, plus the word it
        // takes away.
        let limit = INPUT_LIMIT.saturating_sub(text.len()) + (cursor - start);
        let id = self.next();
        out.push(Cmd::Snippet {
            id,
            start,
            word: word.to_owned(),
            limit,
        });
        // The whole word, `$` and all: what the answer replaces.
        self.snippet = Some((id, start, text[start..cursor].to_owned()));
    }

    /// Tab on a `/` line: a name with one match completes, several open the
    /// list. A line that already names its argument leaves the choices to the
    /// host, which holds them.
    fn complete(&mut self) {
        self.core.complete(&mut self.local);
    }

    /// A `/` line whose name is being typed opens the commands it matches.
    /// No match, or a space, leaves the list closed.
    fn open_commands(&mut self) {
        self.core.commands(&mut self.local);
    }

    /// Filter the open list by the prompt's word, or close it.
    fn refilter(&mut self) {
        self.core.refilter(&mut self.local);
    }

    /// Close the list and put its choice in place of the word. `run` sends the
    /// line, or expands the snippet it names.
    fn take(&mut self, run: bool, out: &mut Vec<Cmd>) {
        // A list whose word the prompt no longer holds closes, taking nothing.
        if self.core.word(&self.local).is_none() {
            self.local.pick = None;
            return;
        }
        let Some(item) = (self.local.pick.as_ref()).and_then(|pick| pick.chosen().cloned()) else {
            self.local.pick = None;
            return;
        };
        // Enter on the palette runs the command it names, leaving the draft
        // as it was before the palette opened: a draft in hand is not lost to
        // a command, and the letters that found it leave with the list.
        if self
            .local
            .pick
            .as_ref()
            .is_some_and(|pick| pick.kind == Kind::Palette)
            && run
        {
            self.core.close_pick(&mut self.local);
            return self.run_choice(&item.value, out);
        }
        let Some(pick) = self.local.pick.take() else {
            return;
        };
        let cursor = self.core.prompt.cursor;
        if let Err(error) = self.core.prompt.splice(pick.start, cursor, &item.value) {
            self.core.fail(&error);
            return;
        }
        match (pick.kind, run) {
            (Kind::Snippet, true) => {
                let (text, cursor) = (self.core.prompt.text.clone(), self.core.prompt.cursor);
                self.snippet(&text, cursor, out);
            }
            (Kind::Snippet, false) => {}
            // Tab on the palette fills the prompt and sends nothing: the
            // words are the user's to change before they run.
            (Kind::Palette, false) => self.core.space(&item.value),
            (_, true) => self.submit(out),
            (Kind::Command, false) => self.core.space(&item.value),
            (Kind::Argument, false) => {}
        }
    }

    /// A command the palette chose, run by its name while the prompt keeps
    /// whatever its author wrote.
    fn run_choice(&mut self, value: &str, out: &mut Vec<Cmd>) {
        let name = value.trim_start_matches('/');
        let command = match command::parse(name, &self.core.aliases) {
            Ok(command) => command,
            Err(error) => return self.core.fail(&error),
        };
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

    /// One authority event, folded. A question that arrives while the session
    /// notifies asks the host to ring for it.
    fn authority(&mut self, event: AuthorityEvent, out: &mut Vec<Cmd>) {
        let approval = matches!(event, AuthorityEvent::Approval { .. });
        self.apply(event);
        if approval && self.core.meta.notify && self.core.asking.len() == 1 {
            let notify = Cmd::Notify {
                title: self.title(),
                body: "approval waiting".into(),
            };
            out.push(notify);
        }
    }

    /// The transport's own news: a loss tells the host when to try again, and
    /// a reconnection asks the authority what this view missed. It claims no
    /// run: a view reads what runs.
    fn transport(
        &mut self,
        connected: bool,
        retry_ms: Option<u32>,
        refused: Option<String>,
        out: &mut Vec<Cmd>,
    ) {
        self.apply(AuthorityEvent::Transport {
            connected,
            retry_ms,
            refused,
        });
        match (connected, retry_ms) {
            (true, _) => {
                let id = self.next();
                out.push(Cmd::Status { id, claim: false });
            }
            (false, Some(ms)) => out.push(Cmd::Wait { ms }),
            (false, None) => {}
        }
    }

    /// What a host says back to a command this view sent. A reply asks for
    /// nothing further: it is the end of a command, not another one.
    fn done(&mut self, id: u64, reply: Reply) {
        match reply {
            Reply::Status(status) => {
                self.run = status.run;
                match status.busy {
                    true => self.running(),
                    false => self.stopped(),
                }
            }
            // The authority's own receipt: what it shows, this view already
            // showed when it sent the prompt.
            Reply::Receipt(_) => {}
            Reply::Answered(true) => {}
            Reply::Answered(false) => self
                .core
                .note("the authority refused the answer: the call it named is gone"),
            // Rows a host read back for a reader past what this view keeps.
            // They carry no offset of their own, so the boundary stays.
            Reply::Records(records) => {
                for record in records {
                    self.fold(record);
                }
            }
            Reply::Snippet(text) => self.spliced(id, text),
            Reply::Paged(text) => {
                if let Some(text) = text {
                    // What a lent surface came back with is the prompt's: and
                    // the screen is drawn again around it.
                    self.core.prompt.set(text);
                    self.local.repaint();
                }
            }
            Reply::Acked | Reply::Ok => {}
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
        let name = lh_core::text::escape(error, &[]);
        let name: String = name.chars().take(FAILED).collect();
        self.core.message = name;
    }
}

/// The `$` word that ends at `cursor`: where its `$` is, and the name typed
/// after it. A word with a space, a second `$`, or a line break in it is none.
fn snippet_word(text: &str, cursor: usize) -> Option<(usize, &str)> {
    let before = text.get(..cursor)?;
    let start = before.rfind('$')?;
    let word = before.get(start + 1..)?;
    let opened = start == 0 || before[..start].ends_with(char::is_whitespace);
    let whole = !word.is_empty() && !word.contains([' ', '\t', '\n', '$']);
    (opened && whole).then_some((start, word))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Env;
    use crate::state::{GUARD, Program, Selection};
    use lh_core::{event::Snapshot, meta::Meta};

    /// The three words an approval's own buttons send, as the page spells
    /// them: PascalCase, the scene's own names.
    #[test]
    fn a_hit_names_the_answer_it_means() {
        for (word, expected) in [
            ("AnswerYes", HitKind::AnswerYes),
            ("AnswerNo", HitKind::AnswerNo),
            ("Cancel", HitKind::Cancel),
        ] {
            let msg: Msg = serde_json::from_value(serde_json::json!({
                "type": "hit",
                "kind": word,
            }))
            .unwrap_or_else(|error| panic!("{word} is not a hit: {error}"));
            assert_eq!(
                msg,
                Msg::Hit {
                    kind: expected,
                    value: String::new(),
                },
                "{word} names {expected:?}"
            );
        }
    }

    #[test]
    fn esc_closes_a_picker_that_stands_over_an_approval() {
        let mut view = a_view();
        view.apply(AuthorityEvent::Snapshot(Snapshot {
            incarnation: "inc-1".into(),
            run: Some(3),
            seen: 1,
            busy: true,
            cursor: lh_core::event::Cursor { log: 0, live: 0 },
            head: Default::default(),
        }));
        view.apply(AuthorityEvent::Approval {
            incarnation: "inc-1".into(),
            run: 3,
            id: 7,
            tool_call_id: "call-1".into(),
            call: "rm -rf build".into(),
            why: "no shell rule matches: ask".into(),
            child: None,
        });
        // A palette stands over the question.
        view.core.palette(&mut view.local);
        assert!(view.local.pick.is_some());
        assert!(!view.core.asking.is_empty());
        let commands = view.dispatch(press(Key::new(Code::Esc)));
        assert_eq!(commands, Vec::new(), "esc cancels nothing");
        assert!(view.local.pick.is_none(), "it closed the list");
        assert!(
            !view.core.asking.is_empty(),
            "and left the question waiting"
        );
    }

    fn program() -> Program {
        Program {
            name: "lh",
            title: "lever harness",
            version: "0.0.0",
        }
    }

    /// A view of one session, attached to one authority, with one prompt.
    fn a_view() -> View {
        let meta = Meta {
            id: "abcd1234".into(),
            name: Some("parser".into()),
            ..Meta::default()
        };
        let mut view = View::new(
            Env { meta, window: None },
            program(),
            Size {
                width: 40,
                height: 10,
            },
        );
        view.dispatch(Msg::Authority {
            event: AuthorityEvent::Snapshot(Snapshot {
                incarnation: "inc-7".into(),
                run: Some(4),
                seen: 12,
                busy: false,
                cursor: Default::default(),
                head: Default::default(),
            }),
        });
        view
    }

    /// One key, read well past any guard a question set.
    fn press(key: Key) -> Msg {
        Msg::Input {
            at_ms: 5_000,
            input: Input::Key(key),
        }
    }
    fn key(code: Code) -> Msg {
        press(Key::new(code))
    }
    fn type_text(view: &mut View, text: &str) {
        for ch in text.chars() {
            let commands = view.dispatch(key(Code::Char(ch)));
            assert!(commands.is_empty(), "typing sends nothing: {commands:?}");
        }
    }
    /// A turn this view sees start, so it may cancel it.
    fn running() -> AuthorityEvent {
        AuthorityEvent::Recorded {
            at: 13,
            record: Recorded::Started { at_ms: 0 },
        }
    }
    /// A question waiting for the user's answer, shown at `now`.
    fn asking() -> View {
        let mut view = a_view();
        view.dispatch(Msg::Tick { now_ms: 1_000 });
        view.dispatch(Msg::Authority {
            event: AuthorityEvent::Approval {
                incarnation: "inc-7".into(),
                run: 4,
                id: 9,
                tool_call_id: "call-1".into(),
                call: "rm -rf build".into(),
                why: "no shell rule matches: ask".into(),
                child: None,
            },
        });
        view
    }
    fn text(scene: &Scene<'static>) -> Vec<String> {
        (scene.rows.iter())
            .map(|row| row.spans.iter().map(|span| span.text.as_ref()).collect())
            .collect()
    }

    #[test]
    fn a_sent_prompt_carries_one_id_and_the_identity_it_saw() {
        let mut view = a_view();
        type_text(&mut view, "hello");
        assert_eq!(
            view.dispatch(key(Code::Enter)),
            vec![Cmd::Submit {
                id: 1,
                text: "hello".into(),
                incarnation: "inc-7".into(),
                run: Some(4),
                seen: 12,
            }]
        );
        assert_eq!(view.core.prompt.text, "", "the prompt is spent");
        assert_eq!(view.next_id, 1, "one command, one id");
        assert_eq!(
            view.dispatch(key(Code::Enter)),
            Vec::new(),
            "an empty prompt sends nothing"
        );
        assert_eq!(view.next_id, 1, "and takes no id");
    }

    #[test]
    fn a_slash_line_asks_the_host_for_the_command_it_names() {
        let mut view = a_view();
        type_text(&mut view, "/new plan");
        assert_eq!(
            view.dispatch(key(Code::Enter)),
            vec![Cmd::Command {
                id: 1,
                command: Command {
                    name: "new".into(),
                    arg: Some("plan".into()),
                },
                incarnation: "inc-7".into(),
                run: Some(4),
                seen: 12,
            }]
        );
    }

    #[test]
    fn enter_on_the_palette_runs_its_command_and_leaves_the_draft() {
        let mut view = a_view();
        view.core.prompt.set("look at ".into());
        view.core.palette(&mut view.local);
        // Typing after the key filters the list: the letters find a command,
        // and leave the draft with the list.
        type_text(&mut view, "he");
        assert_eq!(
            view.dispatch(key(Code::Enter)),
            vec![Cmd::Command {
                id: 1,
                command: Command {
                    name: "help".into(),
                    arg: None,
                },
                incarnation: "inc-7".into(),
                run: Some(4),
                seen: 12,
            }]
        );
        assert_eq!(
            view.core.prompt.text, "look at ",
            "the draft is as it was before the palette opened"
        );
        assert!(view.local.pick.is_none(), "the list closed");
    }

    #[test]
    fn a_list_whose_word_the_cursor_left_takes_nothing() {
        for jump in [HitKind::JumpStart, HitKind::JumpEnd] {
            let mut view = a_view();
            let draft = "a long draft that the palette must leave alone";
            view.core.prompt.set(draft.into());
            view.dispatch(press(Key {
                control: true,
                ..Key::new(Code::Char('p'))
            }));
            assert!(view.local.pick.is_some(), "ctrl-p opens the palette");
            let hit = Msg::Hit {
                kind: jump,
                value: String::new(),
            };
            assert_eq!(view.dispatch(hit), Vec::new());
            let commands = view.dispatch(key(Code::Tab));
            assert!(commands.is_empty(), "{commands:?}");
            assert!(
                view.core.prompt.text.contains(draft),
                "the draft survives: {:?}",
                view.core.prompt.text
            );
        }
    }

    #[test]
    fn an_alias_is_typed_and_listed_as_the_command_it_names() {
        let mut view = a_view();
        view.core.aliases = command::Aliases::new(&std::collections::BTreeMap::from([(
            "s".to_owned(),
            "session".to_owned(),
        )]))
        .unwrap();
        type_text(&mut view, "/s k7m2x9qd");
        assert_eq!(
            view.dispatch(key(Code::Enter)),
            vec![Cmd::Command {
                id: 1,
                command: Command {
                    name: "session".into(),
                    arg: Some("k7m2x9qd".into()),
                },
                incarnation: "inc-7".into(),
                run: Some(4),
                seen: 12,
            }]
        );
        // The palette lists it, and say whose name it is.
        let mut view = a_view();
        view.core.aliases = command::Aliases::new(&std::collections::BTreeMap::from([(
            "s".to_owned(),
            "session".to_owned(),
        )]))
        .unwrap();
        view.core.palette(&mut view.local);
        let items = (view.local.pick.as_ref().unwrap().matches()).len();
        assert_eq!(items, crate::pick::commands(&view.core.aliases).len());
    }

    #[test]
    fn a_line_that_names_no_command_sends_nothing_and_keeps_its_text() {
        let mut view = a_view();
        type_text(&mut view, "/nope");
        assert_eq!(view.dispatch(key(Code::Enter)), Vec::new());
        assert_eq!(view.core.message, "UnknownCommand");
        assert_eq!(view.core.prompt.text, "/nope");
        assert_eq!(view.next_id, 0, "no id was spent");
    }

    #[test]
    fn an_answer_names_the_run_and_question_that_was_shown() {
        let mut view = asking();
        let shown = 1_000;
        // A key that lands inside the guard cannot answer the question, and
        // asking it moves the guard on, as typing meant for the prompt does.
        let early = |at_ms| Msg::Input {
            at_ms,
            input: Input::Key(Key::new(Code::Char('y'))),
        };
        assert_eq!(
            view.dispatch(early(shown + GUARD - 1)),
            Vec::new(),
            "the guard holds"
        );
        assert_eq!(
            view.dispatch(early(shown + GUARD)),
            Vec::new(),
            "the key moved the guard with it"
        );
        assert_eq!(
            view.dispatch(early(shown + 2 * GUARD)),
            vec![Cmd::Answer {
                id: 1,
                incarnation: "inc-7".into(),
                run: 4,
                question: 9,
                choice: Approval::AllowOnce,
            }]
        );
        // Answered once, and the next key is the prompt's again: what the
        // guard refused was typed, not swallowed.
        assert_eq!(view.dispatch(key(Code::Char('n'))), Vec::new());
        assert_eq!(view.core.prompt.text, "yyn", "the prompt kept the keys");
        assert!(view.core.asking.is_empty(), "the question is answered");
    }

    #[test]
    fn a_cancel_needs_a_run_this_view_shows_running() {
        let mut view = a_view();
        assert_eq!(
            view.dispatch(press(Key::control('c'))),
            Vec::new(),
            "no run, no cancel"
        );
        view.dispatch(Msg::Authority { event: running() });
        assert!(view.busy, "the started record runs");
        assert_eq!(
            view.dispatch(press(Key::control('c'))),
            vec![Cmd::Cancel {
                id: 1,
                incarnation: "inc-7".into(),
                run: 4,
            }]
        );
    }

    #[test]
    fn an_edit_replaces_the_range_the_page_names() {
        let mut view = a_view();
        let inserted = view.dispatch(Msg::Edit(TextEdit {
            start: 0,
            end: 0,
            text: "hello".into(),
        }));
        assert_eq!(inserted, Vec::new(), "an edit sends nothing by itself");
        assert_eq!(view.core.prompt.text, "hello");
        assert_eq!(view.core.prompt.cursor, 5, "the cursor goes after it");
        view.dispatch(Msg::Edit(TextEdit {
            start: 0,
            end: 5,
            text: "hi".into(),
        }));
        let state = view.state();
        assert_eq!(state["prompt"]["text"], "hi");
        assert_eq!(state["prompt"]["cursor"], 2);
        assert!(text(&view.scene()).iter().any(|row| row.contains("hi")));
    }

    #[test]
    fn an_edit_past_the_limit_says_so_and_changes_nothing() {
        let mut view = a_view();
        view.dispatch(Msg::Edit(TextEdit {
            start: 0,
            end: 0,
            text: "x".repeat(INPUT_LIMIT),
        }));
        assert_eq!(
            view.dispatch(Msg::Edit(TextEdit {
                start: 0,
                end: 0,
                text: "y".into(),
            })),
            Vec::new()
        );
        assert_eq!(view.core.message, "InputLimit");
        assert_eq!(view.core.prompt.text.len(), INPUT_LIMIT);
    }

    #[test]
    fn an_edit_outside_the_prompt_is_refused_rather_than_panicking() {
        let mut view = a_view();
        view.dispatch(Msg::Edit(TextEdit {
            start: 0,
            end: 0,
            text: "é".into(),
        }));
        assert_eq!(view.core.prompt.text, "é");
        // A byte inside a character, past its end, and backwards: each is a
        // range the prompt does not hold.
        for edit in [
            TextEdit {
                start: 1,
                end: 2,
                text: "x".into(),
            },
            TextEdit {
                start: 0,
                end: 9,
                text: "x".into(),
            },
            TextEdit {
                start: 2,
                end: 0,
                text: "x".into(),
            },
        ] {
            assert_eq!(view.dispatch(Msg::Edit(edit)), Vec::new());
            assert_eq!(view.core.message, "InvalidEdit");
            assert_eq!(view.core.prompt.text, "é");
        }
    }

    #[test]
    fn tab_lists_the_commands_a_slash_word_matches() {
        let mut view = a_view();
        type_text(&mut view, "/pr");
        assert!(view.local.pick.is_some(), "several commands match");
        assert_eq!(view.dispatch(key(Code::Tab)), Vec::new());
        assert_eq!(view.core.prompt.text, "/profile ");
        assert!(view.local.pick.is_none(), "filling in closes the list");
    }

    #[test]
    fn tab_asks_the_host_which_file_a_dollar_word_names() {
        let mut view = a_view();
        type_text(&mut view, "please $rev");
        let asked = view.dispatch(key(Code::Tab));
        assert_eq!(
            asked,
            vec![Cmd::Snippet {
                id: 1,
                start: 7,
                word: "rev".into(),
                limit: INPUT_LIMIT - 7,
            }]
        );
        let answered = view.dispatch(Msg::Done {
            id: 1,
            reply: Reply::Snippet(Some("review it".into())),
        });
        assert_eq!(answered, Vec::new(), "the answer asks for nothing");
        assert_eq!(view.core.prompt.text, "please review it");
        // A second answer replaces nothing: the word is already gone.
        view.dispatch(Msg::Done {
            id: 1,
            reply: Reply::Snippet(Some("again".into())),
        });
        assert_eq!(view.core.prompt.text, "please review it");
    }

    #[test]
    fn an_answer_drawn_for_a_question_that_is_gone_answers_nothing() {
        let mut view = asking();
        view.dispatch(Msg::Authority {
            event: AuthorityEvent::Approval {
                incarnation: "inc-7".into(),
                run: 4,
                id: 10,
                tool_call_id: "call-2".into(),
                call: "rm -rf /".into(),
                why: "no shell rule matches: ask".into(),
                child: None,
            },
        });
        let allow = |id: &str| Msg::Hit {
            kind: HitKind::AnswerYes,
            value: id.into(),
        };
        let answered = view.dispatch(allow("9"));
        assert!(
            matches!(answered[..], [Cmd::Answer { question: 9, .. }]),
            "{answered:?}"
        );
        // A held Enter on the first question's button: the second is drawn
        // now, and the answer still names the first.
        assert_eq!(
            view.dispatch(allow("9")),
            Vec::new(),
            "a stale id is refused"
        );
        assert_eq!(view.dispatch(allow("")), Vec::new(), "so is none");
        assert_eq!(view.core.message, STALE_ANSWER);
        assert_eq!(
            view.core.asking.front().map(|ask| ask.question.id),
            Some(10)
        );
        let answered = view.dispatch(allow("10"));
        assert!(
            matches!(answered[..], [Cmd::Answer { question: 10, .. }]),
            "{answered:?}"
        );
    }

    #[test]
    fn the_phase_token_cancels_the_turn() {
        let mut view = a_view();
        view.dispatch(Msg::Authority { event: running() });
        let state = view.state();
        let phase = &state["status"][0];
        assert_eq!(phase["action"], "cancel", "{state}");
        assert_eq!(phase["rank"], 0);
        assert!(phase["text"].as_str().unwrap().starts_with("working "));
        let commands = view.dispatch(Msg::Hit {
            kind: HitKind::Cancel,
            value: String::new(),
        });
        assert!(
            matches!(commands[..], [Cmd::Cancel { run: 4, .. }]),
            "{commands:?}"
        );
        // Idle, nothing is there to cancel, and no token offers it.
        let idle = a_view().state();
        let offered =
            (idle["status"].as_array().unwrap().iter()).any(|token| token["action"] == "cancel");
        assert!(!offered, "{idle}");
    }

    #[test]
    fn a_hit_answers_the_question_it_landed_on() {
        let mut view = asking();
        assert_eq!(
            view.hit(HitKind::AnswerNo, "9"),
            Some(Cmd::Answer {
                id: 1,
                incarnation: "inc-7".into(),
                run: 4,
                question: 9,
                choice: Approval::Deny,
            })
        );
        assert_eq!(view.hit(HitKind::AnswerYes, "9"), None, "answered once");
        assert_eq!(view.hit(HitKind::Cancel, ""), None, "no run, no cancel");
        assert_eq!(view.hit(HitKind::Latest, ""), None, "a scroll asks nothing");
        assert_eq!(view.hit(HitKind::JumpStart, ""), None);
        assert_eq!(
            view.hit(HitKind::Session, ""),
            Some(Cmd::Command {
                id: 2,
                command: Command {
                    name: "session".into(),
                    arg: None,
                },
                incarnation: "inc-7".into(),
                run: Some(4),
                seen: 12,
            })
        );
    }

    #[test]
    fn the_question_a_costly_command_waits_on_runs_it_when_the_user_says_yes() {
        let mut view = a_view();
        let command = command::parse("remove", &command::Aliases::default()).unwrap();
        view.local
            .confirm("hide this session: its files stay".into(), command);
        // Any other key closes the question and runs nothing.
        assert_eq!(view.dispatch(key(Code::Char('n'))), Vec::new());
        assert!(view.local.confirm.is_none());
        view.local.confirm(
            "hide this session: its files stay".into(),
            command::parse("remove", &command::Aliases::default()).unwrap(),
        );
        assert_eq!(
            view.dispatch(key(Code::Char('y'))),
            vec![Cmd::Command {
                id: 1,
                command: Command {
                    name: "remove".into(),
                    arg: None,
                },
                incarnation: "inc-7".into(),
                run: Some(4),
                seen: 12,
            }]
        );
        assert!(view.local.confirm.is_none(), "the question is answered");
        assert_eq!(view.core.prompt.text, "", "a confirmation is not typing");
    }

    #[test]
    fn a_session_that_notifies_asks_the_host_to_ring_for_a_question() {
        let mut view = a_view();
        view.core.meta.notify = true;
        let approval = |id: u64| AuthorityEvent::Approval {
            incarnation: "inc-7".into(),
            run: 4,
            id,
            tool_call_id: format!("call-{id}"),
            call: "rm -rf build".into(),
            why: "no shell rule matches: ask".into(),
            child: None,
        };
        let first = view.dispatch(Msg::Authority { event: approval(1) });
        assert_eq!(
            first,
            vec![Cmd::Notify {
                title: "lh · parser".into(),
                body: "approval waiting".into(),
            }]
        );
        // The question behind the first one is already shown beside it: it
        // rings nothing.
        assert_eq!(
            view.dispatch(Msg::Authority { event: approval(2) }),
            Vec::new()
        );
    }

    #[test]
    fn a_transport_loss_waits_and_a_reconnection_asks_for_the_status() {
        let mut view = a_view();
        assert_eq!(
            view.dispatch(Msg::Transport {
                connected: false,
                retry_ms: Some(4_000),
                refused: None,
            }),
            vec![Cmd::Wait { ms: 4_000 }]
        );
        assert_eq!(view.core.message, "reconnecting in 4s");
        assert_eq!(
            view.dispatch(Msg::Transport {
                connected: true,
                retry_ms: None,
                refused: None,
            }),
            vec![Cmd::Status {
                id: 1,
                claim: false,
            }]
        );
    }

    #[test]
    fn a_message_that_asks_for_nothing_emits_nothing() {
        let mut view = a_view();
        let quiet = [
            Msg::Tick { now_ms: 5_000 },
            Msg::Resize(Size {
                width: 20,
                height: 6,
            }),
            Msg::Authority {
                event: AuthorityEvent::Unknown(serde_json::json!({"type": "from_a_newer_one"})),
            },
            Msg::Authority {
                event: AuthorityEvent::Control {
                    incarnation: "inc-7".into(),
                    run: Some(4),
                    seen: 20,
                },
            },
            Msg::Done {
                id: 99,
                reply: Reply::Acked,
            },
        ];
        for msg in quiet {
            assert_eq!(view.dispatch(msg), Vec::new());
        }
        // Keys with nothing to do: no question, no list, nothing typed.
        for code in [
            Code::Enter,
            Code::Esc,
            Code::Left,
            Code::Backspace,
            Code::Tab,
            Code::PageUp,
            Code::PageDown,
        ] {
            assert_eq!(view.dispatch(key(code)), Vec::new(), "{code:?}");
        }
        assert_eq!(view.next_id, 0, "no command took an id");
    }

    #[test]
    fn a_failure_of_the_hosts_names_itself_on_the_status_line() {
        let mut view = a_view();
        assert_eq!(
            view.dispatch(Msg::Failed {
                error: "SessionBusy".into(),
            }),
            Vec::new()
        );
        assert_eq!(view.core.message, "SessionBusy");
        assert_eq!(view.core.prompt.text, "");
    }

    #[test]
    fn a_reply_that_ends_a_lend_replaces_the_prompt_and_says_what_it_did() {
        let mut view = a_view();
        assert_eq!(
            view.dispatch(Msg::Done {
                id: 0,
                reply: Reply::Paged(Some("edited".into())),
            }),
            Vec::new()
        );
        assert_eq!(view.core.prompt.text, "edited");
        assert_eq!(
            view.dispatch(Msg::Done {
                id: 0,
                reply: Reply::Answered(false),
            }),
            Vec::new()
        );
        let shown = text(&view.scene());
        assert!(
            shown.iter().any(|row| row.contains("refused")),
            "the view says the answer did not land: {shown:?}"
        );
    }

    #[test]
    fn up_recalls_a_sent_prompt_and_down_returns_the_draft() {
        let mut view = a_view();
        type_text(&mut view, "one");
        view.dispatch(key(Code::Enter));
        type_text(&mut view, "two");
        view.dispatch(key(Code::Up));
        assert_eq!(view.core.prompt.text, "one");
        view.dispatch(key(Code::Down));
        assert_eq!(view.core.prompt.text, "two");
    }

    #[test]
    fn two_views_that_hear_the_same_words_say_the_same_thing() {
        let heard = |view: &mut View| {
            let mut commands = Vec::new();
            for ch in "hello".chars() {
                commands.extend(view.dispatch(key(Code::Char(ch))));
            }
            commands.extend(view.dispatch(key(Code::Enter)));
            commands.extend(view.dispatch(Msg::Tick { now_ms: 2_000 }));
            (
                serde_json::to_value(&commands).unwrap(),
                serde_json::to_value(view.scene()).unwrap(),
            )
        };
        let (one, two) = (a_view(), a_view());
        let (mut one, mut two) = (one, two);
        assert_eq!(heard(&mut one), heard(&mut two));
    }

    #[test]
    fn a_drag_selects_rows_and_a_wheel_moves_the_reader() {
        let mut view = a_view();
        for index in 0..30 {
            view.dispatch(Msg::Authority {
                event: AuthorityEvent::Recorded {
                    at: 20 + index,
                    record: Recorded::Message {
                        message: lh_core::wire::RecordedMessage {
                            role: lh_core::conversation::Role::User,
                            content: Some(format!("row {index}")),
                            tool_calls: Vec::new(),
                            tool_call_id: None,
                            result: None,
                            prompt: None,
                            files: Vec::new(),
                        },
                    },
                },
            });
        }
        let _ = view.scene();
        let before = view.local.scroll;
        view.dispatch(Msg::Input {
            at_ms: 6_000,
            input: Input::Mouse(Mouse {
                code: Code::WheelUp,
                column: 0,
                row: 0,
            }),
        });
        assert!(view.local.scroll > before, "the wheel reads further back");
        view.local.selection = Some(Selection {
            start: (0, 0),
            end: (0, 5),
        });
        assert!(view.local.released().is_some(), "a release takes the drag");
    }
}
