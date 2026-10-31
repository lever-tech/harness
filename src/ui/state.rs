//! Pure UI state: the prompt, `:` commands, and the rows a turn adds to the
//! transcript. Nothing here touches the terminal.
mod ask;
mod transcript;

#[cfg(test)]
use super::line::Line;
#[cfg(test)]
use super::line::{Style, safe};
use super::{
    input::{Code, Input, Key, Mouse},
    line::{Row, plural},
    snippet::{self, Found},
};
use crate::turn::Event;
#[cfg(test)]
use crate::turn::Request;
use lh_core::command::{Command, parse};
#[cfg(test)]
use lh_core::error::Fact;
use lh_core::error::{Error, Result};
use lh_core::keys::Bound;
#[cfg(test)]
use lh_core::{
    conversation::{self, Message, Role},
    usage::Rate,
};
use lh_core::{history::History, record::Outcome, record::Record};
#[cfg(test)]
use lh_front::width::columns;
use lh_front::{
    pick::{Item, Kind, Pick},
    prompt::INPUT_LIMIT,
};
use lh_host::clock::Clock;
use std::{
    ops::{Deref, DerefMut},
    path::PathBuf,
    time::{Duration, Instant},
};

/// Profile facts shown; set from the configuration. The portable core owns
/// them; the host's own sit beside them in [`Host`].
pub use lh_core::meta::Meta;
#[cfg(test)]
use lh_core::policy::Approval;
pub use lh_front::state::{Action, Click, Core, Frame, Local, Pinned, Program, Selection};
#[cfg(test)]
use lh_front::state::{COMPACTING, Call, GUARD, ModelActivity, duration};

/// The session's facts on this host: where its commands run, what `$name`
/// completes to, and how a notification goes out. A browser keeps only
/// [`Meta`].
#[derive(Clone, Default)]
pub struct Host {
    /// `$name` snippet dirs and files, in order; empty lists no names.
    pub snippets: Vec<PathBuf>,
    /// The working directory: where `$./` paths start.
    pub cwd: PathBuf,
    /// `$HOME`, for `$~/` paths; `None` leaves them unset.
    pub home: Option<PathBuf>,
    /// The UI runs inside tmux, so a notification goes through it.
    pub tmux: bool,
}

/// The turn a run of records leaves running: the newest `Started` with no
/// `Done` after it, as the record's own clock timed it.
fn started<'a>(records: impl Iterator<Item = &'a Record>) -> Option<u64> {
    let mut running = None;
    for record in records {
        match record {
            Record::Started { at_ms } => running = Some(*at_ms),
            Record::Done { .. } => running = None,
            _ => {}
        }
    }
    running
}

#[derive(Default)]
pub struct State {
    /// The session as any view shows it, shared with every other view of it.
    pub core: Core,
    /// Where this view reads the core: its screen and its place on it.
    pub local: Local,
    /// The host's own facts, which the core never reads.
    pub host: Host,
    /// Times the turn and its calls.
    clock: Clock,
    /// The id of the newest core row a test has already read with `take`.
    #[cfg(test)]
    taken: Option<u64>,
}

impl Deref for State {
    type Target = Core;
    fn deref(&self) -> &Core {
        &self.core
    }
}
impl DerefMut for State {
    fn deref_mut(&mut self) -> &mut Core {
        &mut self.core
    }
}

/// How soon a second press of a key must come to act as `twice`, in
/// milliseconds of the session's clock.
/// Each OSC 777 in `raw` wrapped for tmux, with every escape doubled; the
/// bell that precedes it goes as it is.
fn wrap(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("\x1b]777;") {
        out.push_str(&rest[..start]);
        let body = &rest[start..];
        let end = body.find('\x07').map_or(body.len(), |end| end + 1);
        out.push_str("\x1bPtmux;");
        out.push_str(&body[..end].replace('\x1b', "\x1b\x1b"));
        out.push_str("\x1b\\");
        rest = &body[end..];
    }
    out.push_str(rest);
    out
}
const TWICE: u64 = 1000;
/// Rows one notch of the wheel moves the transcript.
const WHEEL: usize = 3;
use lh_front::state::SPIN;

/// What the program calls itself, taken from the crate's own constants: the
/// name has the title and the version in it already, so none is written twice.
const PROGRAM: Program = Program {
    name: lh_host::NAME,
    title: lh_host::TITLE,
    version: lh_host::VERSION,
};

impl State {
    pub fn new(meta: Meta, host: Host, clock: Clock) -> Self {
        let mut core = Core::default();
        core.meta = meta;
        Self {
            core,
            local: Local {
                width: 80,
                height: 24,
                ..Local::default()
            },
            host,
            clock,
            #[cfg(test)]
            taken: None,
        }
    }
    /// What `/help` shows, from the one core both front ends print.
    pub fn help(&mut self) {
        self.core.help(self.local.width);
    }
    /// The rows the transcript gained since the last call, as lines: a test's
    /// window into what a turn wrote, now that the window itself is the
    /// core's.
    #[cfg(test)]
    pub fn take(&mut self) -> Vec<Line> {
        // A fold takes rows back and puts a newly numbered header in their
        // place, so read what is newer than the last row seen, not by index.
        let from = self.taken.map_or(0, |last| {
            self.core
                .body
                .iter()
                .position(|row| row.id > last)
                .unwrap_or(self.core.body.len())
        });
        let rows: Vec<Line> = (self.core.body[from..])
            .iter()
            .map(|row| row.line.clone())
            .collect();
        self.taken = self.core.body.last().map(|row| row.id).or(self.taken);
        rows
    }
    /// The running turn's time on this view's clock.
    fn turn_time(&self) -> Option<Duration> {
        self.since.map(|since| self.clock.elapsed(since))
    }
    /// The turn's phase, timed on this view's clock.
    #[cfg(test)]
    pub fn phase(&self) -> Option<String> {
        self.core.phase(self.turn_time())
    }
    /// Streamed text: the core keeps the logical row, and the grid wraps it.
    #[cfg(test)]
    fn stream(&mut self, style: Style, text: &str) {
        self.core.stream(style, text);
    }
    /// End the open block.
    #[cfg(test)]
    fn flush(&mut self) {
        self.core.flush();
    }
    /// The rows that open a session, at this view's width and height: the
    /// banner, and the blank row that sets the transcript apart.
    pub(super) fn banner(&mut self) {
        self.core.banner(&mut self.local, &PROGRAM)
    }
    /// The whole frame, at this view's width, height, and clock. The core
    /// holds the window; this view holds only the wrap cache.
    pub fn frame(&mut self, width: usize, height: usize) -> Frame {
        let now = self.clock.moment();
        self.local.width = width;
        self.local.height = height;
        self.core.frame(&mut self.local, now, &PROGRAM)
    }
    /// Pasted text, or `None` for a paste too long to keep.
    pub fn paste(&mut self, text: Option<&str>) {
        if self.local.confirm.is_some() {
            return;
        }
        self.local.armed = None;
        let inserted = text.map_or(Err(Error::new("InputLimit")), |text| {
            self.prompt.insert(text)
        });
        if let Err(error) = inserted {
            self.fail(&error);
        }
        if self.local.pick.is_some() {
            self.refilter();
        }
    }
    /// The session dropped `count` prompts; the first of them returns to the
    /// prompt. A draft there moves to prompt history.
    pub fn rewound(&mut self, count: usize, prompt: String) {
        self.prompt.replace(prompt);
        self.usage.last = None;
        let prompts = plural(count, "prompt");
        self.note(&format!("rewound {prompts}; the model no longer sees them"));
    }
    /// `text` in place of the `$` word from `start` to the cursor, or why
    /// there is none.
    pub fn insert(&mut self, start: usize, text: Result<String>) {
        self.message.clear();
        let cursor = self.prompt.cursor;
        if let Err(error) = text.and_then(|text| self.prompt.splice(start, cursor, &text)) {
            self.fail(&error);
        }
    }
    /// Text back from an external editor. One trailing newline is dropped.
    pub fn key(&mut self, key: Key) -> Action {
        self.message.clear();
        if self.local.confirm.is_some() {
            return self.local.confirm_key(key);
        }
        let armed =
            self.local.armed.take().is_some_and(|(pressed, at)| {
                pressed == key && self.clock.moment().since(at) <= TWICE
            });
        for entry in self.keys.chain(key).to_vec() {
            if entry.twice && !armed {
                continue;
            }
            if let Some(action) = self.apply(entry.bound) {
                return action;
            }
        }
        // Only a successful no-op arms a second press. Edits and history
        // navigation update lists; an ignored key must not reopen one.
        match self.prompt.key(key) {
            Ok(false) => self.local.armed = Some((key, self.clock.moment())),
            Ok(true) if self.local.pick.is_some() => self.refilter(),
            Ok(true) => self.open_commands(),
            Err(error) => self.fail(&error),
        }
        Action::None
    }
    /// `bound` acts if its condition holds in this state, else `None`.
    fn apply(&mut self, bound: Bound) -> Option<Action> {
        let listed = self.local.pick.is_some();
        let typed = !self.prompt.text.is_empty();
        let command = self.prompt.text.starts_with('/') && !self.prompt.text.contains('\n');
        let action = match bound {
            Bound::ListClose if listed => {
                self.core.close_pick(&mut self.local);
                Action::None
            }
            Bound::ListUp | Bound::ListDown if listed => {
                let down = bound == Bound::ListDown;
                if let Some(pick) = self.local.pick.as_mut() {
                    pick.step(down);
                }
                Action::None
            }
            Bound::ListPick
                if self
                    .local
                    .pick
                    .as_ref()
                    .is_some_and(|pick| pick.chosen().is_some()) =>
            {
                self.take_pick(true)
            }
            Bound::ListFill if listed => self.take_pick(false),
            Bound::PromptSend => {
                let send_now =
                    !listed && self.prompt.text.trim().is_empty() && !self.pending.is_empty();
                self.local.pick = None;
                if send_now {
                    Action::SendNow
                } else {
                    self.submit()
                }
            }
            Bound::PromptComplete if !listed && command => self.complete(),
            Bound::PromptComplete
                if !listed && snippet::word(&self.prompt.text, self.prompt.cursor).is_some() =>
            {
                self.snippet(true)
            }
            Bound::PromptClear if typed => {
                self.local.pick = None;
                self.prompt.replace(String::new());
                Action::None
            }
            Bound::AppQuit if !typed => Action::Quit,
            Bound::TurnCancel if self.activity.is_some() => {
                self.core.close_pick(&mut self.local);
                Action::Cancel
            }
            Bound::EditorOpen => {
                self.core.close_pick(&mut self.local);
                Action::Edit
            }
            // Every command over what is typed: the palette fills the prompt
            // and never sends it.
            Bound::PaletteOpen => {
                self.palette();
                Action::None
            }
            Bound::ScrollUp => {
                self.local.back(self.local.page());
                Action::None
            }
            Bound::ScrollDown => {
                self.local.forward(self.local.page());
                Action::None
            }
            Bound::ScrollLatest if self.local.scroll > 0 => {
                self.local.scroll = 0;
                Action::None
            }
            // The prompt's hidden rows: the window moves, the cursor stays.
            Bound::InputUp | Bound::InputDown => {
                let back = bound == Bound::InputUp;
                let (rows, ..) = self.core.prompt_rows(self.local.limit(), usize::MAX);
                self.prompt.window(back, rows.len().max(1));
                Action::None
            }
            // The sessions that run, or finished unseen: the host names them.
            Bound::SessionPrevious | Bound::SessionNext => {
                Action::Step(bound == Bound::SessionPrevious)
            }
            _ => return None,
        };
        Some(action)
    }
    /// A `/` line whose command name is being typed opens the list of the
    /// commands that name matches. No match, or a space, leaves it closed.
    fn open_commands(&mut self) {
        self.core.commands(&mut self.local);
    }
    /// The command palette: the fold opens it, so a page and a terminal show
    /// one palette over one draft (D16).
    fn palette(&mut self) {
        self.core.palette(&mut self.local);
    }
    /// Tab on the `$` word before the cursor: one file replaces it; several
    /// open a list when `list`, and no match leaves the word as typed.
    fn snippet(&mut self, list: bool) -> Action {
        let prompt = &self.prompt;
        let Some((start, rest)) = snippet::word(&prompt.text, prompt.cursor) else {
            return Action::None;
        };
        match snippet::complete(rest, &self.host) {
            Ok(None) => {}
            Err(error) => self.fail(&error),
            Ok(Some(Found::One { runs, .. })) => {
                // Room for the replacement: what the prompt has free, plus
                // the word it takes away.
                let free = INPUT_LIMIT.saturating_sub(prompt.text.len());
                return Action::Snippet(
                    start,
                    rest.to_owned(),
                    free + (prompt.cursor - start),
                    runs,
                );
            }
            Ok(Some(Found::Many)) if list => {
                let head = prompt.text[..=start].to_owned();
                let names = snippet::names(&self.host);
                let items = (names.into_iter())
                    .map(|(name, path)| Item {
                        detail: lh_host::error::home(&path),
                        label: name.clone(),
                        value: name,
                        current: false,
                        ..Item::default()
                    })
                    .collect();
                self.local.pick = Some(Pick::new(Kind::Snippet, &head, items, rest));
            }
            Ok(Some(Found::Many)) => {}
        }
        Action::None
    }
    /// Filter the open list by the prompt's word, or close it.
    fn refilter(&mut self) {
        self.core.refilter(&mut self.local);
    }
    /// Close the list and put its choice in place of the word. `run` sends
    /// the line, or expands the snippet; else a command that takes an
    /// argument gets its space.
    fn take_pick(&mut self, run: bool) -> Action {
        // A list whose word the prompt no longer holds closes, taking nothing.
        if self.core.word(&self.local).is_none() {
            self.local.pick = None;
            return Action::None;
        }
        let Some(item) = (self.local.pick.as_ref()).and_then(|pick| pick.chosen().cloned()) else {
            self.local.pick = None;
            return Action::None;
        };
        // Enter on the palette runs the command it names, leaving the draft
        // as it was before the palette opened: a draft in hand is not lost to
        // a command, and the letters that found it leave with the list.
        if (self.local.pick.as_ref()).is_some_and(|pick| pick.kind == Kind::Palette) && run {
            self.core.close_pick(&mut self.local);
            return self.run_choice(&item.value);
        }
        let Some(pick) = self.local.pick.take() else {
            return Action::None;
        };
        let cursor = self.prompt.cursor;
        if let Err(error) = self.prompt.splice(pick.start, cursor, &item.value) {
            self.fail(&error);
            return Action::None;
        }
        match (pick.kind, run) {
            (Kind::Snippet, true) => self.snippet(false),
            (Kind::Snippet, false) => Action::None,
            // Tab on the palette fills the prompt and sends nothing: the
            // words are the user's to change before they run.
            (Kind::Palette, false) => {
                self.space(&item.value);
                Action::None
            }
            (_, true) => self.submit(),
            (Kind::Command, false) => {
                self.space(&item.value);
                Action::None
            }
            (Kind::Argument, false) => Action::None,
        }
    }
    /// A command the palette chose, run by its name while the prompt keeps
    /// whatever its author wrote.
    fn run_choice(&mut self, value: &str) -> Action {
        let name = value.trim_start_matches('/');
        match parse(name, &self.aliases) {
            Ok(command) => Action::Run(command),
            Err(error) => {
                self.fail(&error);
                Action::None
            }
        }
    }
    /// Open a list for `/name`'s argument, with the prompt as `/name TEXT`.
    pub fn offer(&mut self, name: &str, text: &str, items: Vec<Item>) {
        let head = format!("/{name} ");
        self.prompt.set(format!("{head}{text}"));
        self.local.pick = Some(Pick::new(Kind::Argument, &head, items, text));
    }
    /// The open list's rows, the count first, for tests that drive the UI.
    #[cfg(test)]
    pub fn listed(&self) -> Option<Vec<String>> {
        let rows = self.local.pick.as_ref()?.rows(1000, 1000);
        Some(rows.iter().map(Line::text).collect())
    }
    /// The question a costly command waits on.
    #[cfg(test)]
    pub fn question(&self) -> Option<&str> {
        self.local
            .confirm
            .as_ref()
            .map(|confirm| confirm.question.as_str())
    }
    /// Send the prompt, or run it as a `:` command.
    fn submit(&mut self) -> Action {
        let text = self.prompt.text.clone();
        if text.trim().is_empty() {
            return Action::None;
        }
        let parsed = match text.strip_prefix('/') {
            Some(line) => parse(line, &self.aliases).map(Action::Run),
            None => Ok(Action::Send(text.clone())),
        };
        let action = match parsed {
            Ok(action) => action,
            Err(error) => {
                self.fail(&error);
                return Action::None;
            }
        };
        self.prompt.sent();
        self.prompt.remember(&text);
        self.local.scroll = 0;
        action
    }
    /// Tab on a `/` line. A command name with one match completes; several
    /// open a list. A command whose argument has choices asks for them.
    fn complete(&mut self) -> Action {
        match self.core.complete(&mut self.local) {
            Some((name @ ("profile" | "effort" | "session" | "rewind"), argument)) => {
                Action::Pick(name, argument)
            }
            _ => Action::None,
        }
    }

    /// The turn's thread ended; its `done` record already drew the line.
    /// An error's facts follow it.
    /// Show the newest records of a session as they first showed, and offer
    /// its prompts as history.
    /// The rows `records` build on a canvas of their own: what a replay of a
    /// log starting at them would show, so a backfill and a replay cannot
    /// drift apart (D19). The canvas keeps no banner and no counts.
    /// A turn starts: set apart, with its own usage.
    pub fn begin(&mut self) {
        self.core.begin()
    }
    #[cfg(test)]
    /// The prompt as the user sees it once sent, in the user's background.
    pub fn user(&mut self, text: &str) {
        self.core.user(text)
    }
    #[cfg(test)]
    /// The turn took a queued prompt: it enters the conversation here.
    pub fn entered(&mut self, text: &str) {
        self.core.entered(text)
    }
    /// Prompts the turn never took come back to the prompt, above the draft.
    pub fn returned(&mut self, texts: Vec<String>) {
        self.core.returned(texts)
    }
    /// Says when more replies' reasoning is left out of requests than before.
    pub fn unsent(&mut self, count: usize) {
        self.core.unsent(count)
    }
    /// Calls a turn left without a result: it stopped, or another view's
    #[cfg(test)]
    /// turn ended without running them.
    fn unanswered(&mut self) {
        self.core.unanswered()
    }
    /// A stop this view asked for and no runtime it can reach accepted: the
    /// turn it shows running belongs to another lh process, so this view says
    /// which process can stop it instead of claiming to cancel it.
    pub fn cancel_refused(&mut self) {
        self.core.cancel_refused()
    }
    pub fn finished(&mut self, result: &Result<Outcome>) {
        self.core.finished(result)
    }
    /// Show the newest records of a session as they first showed, and offer
    /// its prompts as history.
    pub fn replay(&mut self, history: &History) {
        let now = self.clock.moment();
        let tail: Vec<Record> = history.tail.iter().cloned().collect();
        let followed = started(tail.iter()).map(|at_ms| self.clock.moment_of_wall(at_ms));
        let replay = lh_front::state::Replay {
            messages: &history.messages,
            tail: &tail,
            skipped: history.skipped,
            usage: &history.usage,
            warming: &history.warming,
            warm_requests: history.warm_requests,
            open: history.open,
        };
        self.core
            .replay(&mut self.local, &replay, now, followed, &PROGRAM)
    }
    /// The rows `records` build on a canvas of their own: what a replay of a
    /// log starting at them would show, so a backfill and a replay cannot
    /// drift apart (D19). The canvas keeps no banner and no counts.
    pub fn fold(&self, records: &[Record]) -> Vec<Row> {
        self.core.fold(records, self.clock.moment())
    }
    /// Show records another view of the session appended, as a replay
    /// shows them, and offer their prompts as history.
    /// The status line in `width` columns, from the core's own facts and
    /// what this view has open.
    #[cfg(test)]
    pub fn status(&self, width: usize) -> Line {
        self.core.status(width, self.local.pick.is_some())
    }
    /// The bell and notification to write before the next frame, once. tmux
    /// passes the notification on only wrapped, with `allow-passthrough on`;
    /// the bell goes as it is.
    pub fn take_notification(&mut self) -> String {
        let raw = self.core.take_notification();
        match self.host.tmux {
            false => raw,
            true => wrap(&raw),
        }
    }
    /// How long until the spinner's next step, while a turn shows its time.
    pub fn step(&self) -> Option<Duration> {
        let into = self.turn_time()?.as_millis() % SPIN.as_millis();
        Some(SPIN - Duration::from_millis(into as u64))
    }
    /// What the redraw loop watches of a running turn: its whole seconds and
    /// the spinner's step. The screen is redrawn when either changes.
    pub fn tick(&self) -> Option<(u64, u128)> {
        let elapsed = self.clock.elapsed(self.since?);
        Some((elapsed.as_secs(), elapsed.as_millis() / SPIN.as_millis()))
    }
    /// Switching views drops local presentation only; the authority keeps
    /// accepted and queued input, including its recovery disposition.
    /// Switching views drops local presentation only; the authority keeps
    /// accepted and queued input, including its recovery disposition.
    pub fn select(&mut self) {
        let now = self.clock.moment();
        self.core.select(&mut self.local, now)
    }
    /// The transcript's unfinished rows, after the log, wrapped at this
    /// view's width.
    #[cfg(test)]
    pub fn tail(&self) -> Vec<Line> {
        lh_front::grid::rows(&self.core.tail(self.clock.moment()), self.local.limit())
    }

    /// The row above the input, at this view's width and clock.
    #[cfg(test)]
    pub(super) fn top_rule(&self) -> Line {
        self.core.top_rule(self.local.limit(), self.turn_time())
    }
    /// The row under the input, at this view's width.
    #[cfg(test)]
    pub(super) fn bottom_rule(&self) -> Line {
        self.core.bottom_rule(self.local.limit())
    }
    /// The rows pinned under the transcript, at most `height`, and the
    /// cursor's row and column: the strip, the framed input, the picker, and
    /// the status line as the last row.
    #[cfg(test)]
    pub fn input(&self, height: usize) -> (Vec<Line>, usize, usize) {
        self.core
            .input(&self.local, self.clock.moment(), self.turn_time(), height)
    }
    /// What a key or a paste does. A question that waits takes it first, and
    /// what the question does not take is read as if none waited: the reader
    /// can still scroll, close a list, and write the next prompt.
    pub fn press(&mut self, input: &Input, now: Instant) -> Action {
        if self.asking() {
            let action = self.answer(input, now);
            if action != Action::None {
                return action;
            }
        }
        match input {
            Input::Key(key) => self.key(*key),
            Input::Paste(text) => {
                self.paste(text.as_deref());
                Action::None
            }
            Input::Mouse(_) => Action::None,
        }
    }
    /// What `input`, read at `now`, does to the call waiting: the core's own
    /// answer, with this view's clock mark and the lists it has open.
    pub fn answer(&mut self, input: &Input, now: Instant) -> Action {
        let moment = self.clock.moment_at(now);
        let open = self.local.confirm.is_some() || self.local.pick.is_some();
        self.core.answer(input, moment, open)
    }
    /// A click on screen row `row` of the transcript, as the last frame drew
    /// it: the file a finished call wrote, or a block of calls the row folds
    /// or opens. A row that has neither does nothing.
    pub fn row_click(&mut self, row: usize) -> Action {
        match self.local.row_id(row) {
            Some(id) => self.core.row_click(id),
            None => Action::None,
        }
    }
    /// What a click at `column` of `row`, counted from the screen's top,
    /// does: the pinned rows' own answer.
    pub fn hit(&self, column: usize, row: usize, height: usize) -> Option<Click> {
        self.pinned(height).hit(column, row, height)
    }
    /// A mouse event: the wheel scrolls the transcript, and the primary
    /// button acts on what the row it pressed says a click does. `None` when
    /// the event asked for nothing.
    pub fn mouse(&mut self, mouse: &Mouse, now: Instant) -> Option<Action> {
        // A drag and a release act on no row: they are the selection's, not a
        // press's, and they leave the status line's message alone.
        match mouse.code {
            Code::WheelUp | Code::WheelDown | Code::Click => self.message.clear(),
            _ => return None,
        }
        match mouse.code {
            Code::WheelUp => {
                self.local.back(WHEEL);
                return None;
            }
            Code::WheelDown => {
                self.local.forward(WHEEL);
                return None;
            }
            _ => {}
        }
        // A second press on the same cell, soon after the first, takes the
        // list's choice rather than only marking it.
        let mark = self.clock.moment_at(now);
        let twice = self.local.clicked.take().is_some_and(|(at, column, row)| {
            (column, row) == (mouse.column, mouse.row) && mark.since(at) <= TWICE
        });
        self.local.clicked = Some((mark, mouse.column, mouse.row));
        match self.hit(mouse.column, mouse.row, self.local.height)? {
            Click::Latest => {
                self.local.scroll = 0;
                None
            }
            Click::Session => Some(Action::Run(Command {
                name: "session",
                arg: None,
            })),
            // A running child's row changes the session shown.
            Click::Child(id) => Some(Action::Run(Command {
                name: "session",
                arg: Some(id),
            })),
            // A hint drawn for an approval that is gone answers nothing.
            Click::Answer(_, Some(id))
                if self.core.asking.front().map(|ask| ask.question.id) != Some(id) =>
            {
                None
            }
            Click::Answer(yes, _) => {
                let key = Key::new(Code::Char(match yes {
                    true => 'y',
                    false => 'n',
                }));
                Some(self.answer(&Input::Key(key), now))
            }
            Click::Jump(start) => {
                self.prompt.leap(start);
                self.refilter();
                None
            }
            Click::Cancel => (self.activity.is_some()).then_some(Action::Cancel),
            Click::Pick(index) => {
                self.local.pick.as_mut()?.choose(index);
                twice.then(|| self.take_pick(true))
            }
        }
    }
    /// The rows pinned under the transcript, what a click on each does, and
    /// the cursor's place among them.
    pub fn pinned(&self, height: usize) -> Pinned {
        self.core
            .pinned(&self.local, self.clock.moment(), self.turn_time(), height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::record::Attempt;
    use lh_core::{
        command::{entries, usages},
        conversation::{Call as ToolCall, Function, ToolResult},
        keys::Bindings,
        usage::{Speed, Usage},
    };
    use lh_front::prompt::INPUT_LIMIT;
    use lh_host::executor::ShellCall;
    /// The rule an approval in these tests names.
    const WHY: &str = "no shell rule matches: ask";

    fn state() -> State {
        State::new(
            Meta {
                head: "fast".into(),
                environment: "bash -c".into(),
                cost: true,
                ..Meta::default()
            },
            Host::default(),
            Clock::test(None),
        )
    }
    /// A child agent of the session, as the strip shows it.
    fn child(id: &str, busy: bool) -> lh_front::state::Child {
        lh_front::state::Child {
            id: id.into(),
            name: id.rsplit('/').next().unwrap_or(id).into(),
            busy,
            activity: busy.then_some("generating"),
            since: None,
        }
    }
    fn press(state: &mut State, keys: &str) -> Action {
        let mut last = Action::None;
        for ch in keys.chars() {
            let code = match ch {
                '\r' => Code::Enter,
                '\x1b' => Code::Esc,
                '\t' => Code::Tab,
                '\x08' => Code::Backspace,
                ch => Code::Char(ch),
            };
            last = state.key(Key::new(code));
        }
        last
    }
    fn control(state: &mut State, ch: char) -> Action {
        state.key(Key {
            control: true,
            ..Key::new(Code::Char(ch))
        })
    }
    /// A click on the `nth` screen row, counted from the first, that starts
    /// with `text`, as a frame `width` columns wide drew it.
    fn click_row(ui: &mut State, width: usize, text: &str, nth: usize) -> Action {
        let frame = ui.frame(width, 30);
        let row = (frame.rows.iter().enumerate())
            .filter(|(_, line)| line.text().starts_with(text))
            .map(|(row, _)| row)
            .next()
            .unwrap_or_else(|| panic!("no row starts with {text:?}"));
        ui.row_click(row + nth)
    }
    fn texts(lines: &[Line]) -> Vec<String> {
        lines.iter().map(Line::text).collect()
    }
    fn row_texts(rows: &[Row]) -> Vec<String> {
        rows.iter().map(|row| row.line.text()).collect()
    }
    fn environment(argv: &[&str]) -> lh_core::argv::Argv {
        let argv: Vec<String> = argv.iter().map(|word| word.to_string()).collect();
        argv.try_into().unwrap()
    }
    fn say(ui: &mut State, message: Message) {
        ui.update(Event::Record(Record::Message { message }));
    }
    fn begin(ui: &mut State) {
        ui.update(Event::Record(Record::Started { at_ms: 0 }));
    }
    fn attempt(ui: &mut State, attempt: Attempt) {
        let body_sha256 = "0123456789abcdef".into();
        ui.update(Event::Record(Record::Attempt(Attempt {
            attempt: 1,
            http_status: 200,
            body_sha256,
            ..attempt
        })));
    }
    /// A turn's end, `ms` after it began, as the turn draws it.
    fn finish(ui: &mut State, result: Result<Outcome>, ms: u64) {
        ui.update(Event::Record(Record::done(&result, ms)));
        ui.finished(&result);
    }
    /// A session's messages shown as the terminal opens it: every record,
    /// not a web replay's bounded tail.
    fn replay(ui: &mut State, messages: &[Message]) {
        let mut history = History::default();
        history.messages = messages.to_vec();
        history.tail = messages
            .iter()
            .filter(|m| m.role != Role::System)
            .cloned()
            .map(|message| Record::Message { message })
            .collect();
        ui.replay(&history);
    }

    #[test]
    fn the_native_and_portable_folds_draw_the_same_scene_for_a_seeded_turn() {
        let records = vec![
            Record::Started { at_ms: 0 },
            Record::Message {
                message: Message::text(Role::User, "hello".into()),
            },
            Record::Message {
                message: Message::text(Role::Assistant, "it works 世界".into()),
            },
            Record::done(&Ok(Outcome::Completed), 1500),
        ];
        let meta = Meta {
            head: "fast".into(),
            environment: "bash -c".into(),
            id: "abcd1234".into(),
            ..Meta::default()
        };
        let mut native = State::new(meta.clone(), Host::default(), Clock::test(None));
        native.local.width = 30;
        native.local.height = 12;
        native.banner();
        for record in &records {
            native.update(Event::Record(record.clone()));
        }
        let native = native.frame(30, 12).scene();

        let mut view = lh_front::View::new(
            lh_front::Env { meta, window: None },
            PROGRAM,
            lh_front::Size {
                width: 30,
                height: 12,
            },
        );
        view.tick(0);
        view.apply(lh_core::AuthorityEvent::Snapshot(lh_core::Snapshot {
            incarnation: "inc".into(),
            run: None,
            seen: 0,
            busy: false,
            cursor: lh_core::event::Cursor { log: 0, live: 0 },
            head: lh_core::Head::default(),
        }));
        for (at, record) in records.iter().enumerate() {
            if let Some(record) = lh_core::Recorded::from_record(record) {
                view.apply(lh_core::AuthorityEvent::Recorded {
                    at: at as u64,
                    record,
                });
            }
        }
        let portable = view.scene();
        assert_eq!(
            serde_json::to_value(&native).unwrap(),
            serde_json::to_value(&portable).unwrap(),
            "the two folds must draw identical cells"
        );
    }

    #[test]
    fn a_view_seeded_with_a_snapshot_head_draws_what_a_terminal_replay_does() {
        let turn = |n: usize| {
            vec![
                Record::Started { at_ms: 0 },
                Record::Message {
                    message: Message::text(Role::User, format!("question {n}")),
                },
                Record::Message {
                    message: Message::text(Role::Assistant, format!("answer {n} 世界")),
                },
                Record::done(&Ok(Outcome::Completed), 1500),
            ]
        };
        // A bounded tail of a longer log, and the whole log's totals.
        let mut history = History::default();
        history.tail = (0..3).flat_map(turn).collect();
        history.skipped = 7;
        history.usage = lh_core::usage::UsageTotal {
            prompt: 1_200,
            completion: 30,
            ..lh_core::usage::UsageTotal::default()
        };
        history.warming = lh_core::usage::UsageTotal {
            prompt: 400,
            completion: 4,
            ..lh_core::usage::UsageTotal::default()
        };
        history.warm_requests = 4;
        let later = turn(3);
        let meta = Meta {
            head: "fast".into(),
            environment: "bash -c".into(),
            id: "abcd1234".into(),
            ..Meta::default()
        };
        let mut native = State::new(meta.clone(), Host::default(), Clock::test(None));
        native.local.width = 30;
        native.local.height = 12;
        native.replay(&history);
        for record in &later {
            native.update(Event::Record(record.clone()));
        }

        let mut view = lh_front::View::new(
            lh_front::Env { meta, window: None },
            PROGRAM,
            lh_front::Size {
                width: 30,
                height: 12,
            },
        );
        view.tick(0);
        let end = 100;
        view.apply(lh_core::AuthorityEvent::Snapshot(lh_core::Snapshot {
            incarnation: "inc".into(),
            run: None,
            seen: end,
            busy: false,
            cursor: lh_core::event::Cursor { log: end, live: 0 },
            head: lh_core::Head::of(&history, end),
        }));
        for (at, record) in later.iter().enumerate() {
            if let Some(record) = lh_core::Recorded::from_record(record) {
                view.apply(lh_core::AuthorityEvent::Recorded {
                    at: end + 1 + at as u64,
                    record,
                });
            }
        }
        assert_eq!(view.core.usage, native.core.usage);
        assert_eq!(view.core.warming_usage, native.core.warming_usage);
        assert_eq!(view.core.warm_requests, native.core.warm_requests);
        assert_eq!(view.core.body.len(), native.core.body.len());
        let native = native.frame(30, 12).scene();
        let portable = view.scene();
        assert_eq!(
            serde_json::to_value(&native).unwrap(),
            serde_json::to_value(&portable).unwrap(),
            "the seeded view and the replay must draw identical rows and status"
        );
    }

    #[test]
    fn a_followed_turn_names_the_process_that_can_stop_it() {
        let mut ui = state();
        ui.following = true;
        ui.cancel_refused();
        let rows = texts(&ui.take());
        assert!(
            rows.iter()
                .any(|row| row == "another lh process runs this turn; this view cannot stop it"),
            "{rows:?}"
        );
        // A view that shows no other process's turn says nothing at all.
        let mut ui = state();
        ui.cancel_refused();
        assert!(ui.take().is_empty());
    }

    #[test]
    fn esc_twice_cancels_a_turn_then_twice_clears_the_prompt() {
        let mut ui = state();
        press(&mut ui, "draft");
        ui.activity = Some("working");
        // One press does nothing; the second, soon after, cancels the turn.
        assert_eq!(press(&mut ui, "\x1b"), Action::None);
        assert_eq!(press(&mut ui, "\x1b"), Action::Cancel);
        assert_eq!(ui.prompt.text, "draft", "the text stays with the turn");
        ui.activity = None;
        // A press that acted leaves nothing armed: the next pair starts over.
        assert_eq!(press(&mut ui, "\x1b"), Action::None);
        assert_eq!(ui.prompt.text, "draft");
        assert_eq!(press(&mut ui, "\x1b"), Action::None);
        assert_eq!(ui.prompt.text, "");
    }

    #[test]
    fn esc_twice_on_an_idle_prompt_clears_it_and_a_single_press_keeps_it() {
        let mut ui = state();
        press(&mut ui, "draft");
        assert_eq!(press(&mut ui, "\x1b"), Action::None);
        assert_eq!(ui.prompt.text, "draft");
        assert_eq!(press(&mut ui, "\x1b"), Action::None);
        assert_eq!(ui.prompt.text, "");
    }

    #[test]
    fn no_op_esc_after_closing_commands_keeps_the_list_closed() {
        for busy in [false, true] {
            let mut ui = state();
            press(&mut ui, "/r");
            assert!(!listed_closed(&ui));
            ui.activity = busy.then_some("working");
            assert_eq!(press(&mut ui, "\x1b"), Action::None);
            assert!(listed_closed(&ui));
            assert_eq!(press(&mut ui, "\x1b"), Action::None);
            assert!(listed_closed(&ui), "a no-op must not reopen commands");
            assert_eq!(ui.prompt.text, "/r");
            assert_eq!(
                press(&mut ui, "\x1b"),
                if busy { Action::Cancel } else { Action::None }
            );
            assert_eq!(ui.prompt.text, if busy { "/r" } else { "" });
        }
    }

    #[test]
    fn twice_bindings_do_not_arm_when_fallback_edits_or_moves() {
        let mut ui = state();
        ui.keys = Bindings::parse(&std::collections::BTreeMap::from([
            ("right".to_owned(), vec!["twice:editor.open".to_owned()]),
            ("backspace".to_owned(), vec!["twice:editor.open".to_owned()]),
        ]))
        .unwrap();
        ui.prompt.set("ab".into());
        ui.prompt.cursor = 0;
        assert_eq!(ui.key(Key::new(Code::Right)), Action::None);
        assert_eq!(ui.key(Key::new(Code::Right)), Action::None);
        assert_eq!(ui.prompt.cursor, 2);
        assert_eq!(
            ui.key(Key::new(Code::Right)),
            Action::None,
            "first no-op arms"
        );
        assert_eq!(ui.key(Key::new(Code::Right)), Action::Edit);
        assert_eq!(ui.key(Key::new(Code::Backspace)), Action::None);
        assert_eq!(ui.key(Key::new(Code::Backspace)), Action::None);
        assert_eq!(ui.prompt.text, "");
    }

    #[test]
    fn recalling_same_length_prompts_does_not_arm_a_twice_binding() {
        let mut ui = state();
        ui.keys = Bindings::parse(&std::collections::BTreeMap::from([(
            "up".to_owned(),
            vec!["twice:editor.open".to_owned()],
        )]))
        .unwrap();
        ui.prompt.remember("a");
        ui.prompt.remember("b");
        ui.prompt.set("c".into());
        assert_eq!(ui.key(Key::new(Code::Up)), Action::None);
        assert_eq!(ui.prompt.text, "b");
        assert_eq!(ui.key(Key::new(Code::Up)), Action::None);
        assert_eq!(ui.prompt.text, "a");
    }

    #[test]
    fn editing_keys_can_be_rebound_without_changing_unbound_editing() {
        let mut ui = state();
        ui.keys = Bindings::parse(&std::collections::BTreeMap::from([(
            "shift+enter".to_owned(),
            vec!["editor.open".to_owned()],
        )]))
        .unwrap();
        assert_eq!(ui.key(Key::parse("shift+enter").unwrap()), Action::Edit);
        assert_eq!(ui.key(Key::parse("alt+enter").unwrap()), Action::None);
        assert_eq!(ui.prompt.text, "\n");
    }

    #[test]
    fn a_paste_between_esc_presses_disarms_cancel_and_clear() {
        for busy in [false, true] {
            let mut ui = state();
            press(&mut ui, "draft");
            ui.activity = busy.then_some("working");
            assert_eq!(press(&mut ui, "\x1b"), Action::None);
            ui.paste(Some(" pasted\nsecond line"));
            assert_eq!(press(&mut ui, "\x1b"), Action::None);
            assert_eq!(ui.prompt.text, "draft pasted\nsecond line");
            assert_eq!(
                press(&mut ui, "\x1b"),
                if busy { Action::Cancel } else { Action::None }
            );
            assert_eq!(
                ui.prompt.text,
                if busy {
                    "draft pasted\nsecond line"
                } else {
                    ""
                }
            );
        }
    }

    #[test]
    fn a_second_esc_too_late_or_after_another_key_does_not_act() {
        let mut ui = state();
        press(&mut ui, "draft");
        press(&mut ui, "\x1b");
        ui.clock.advance(std::time::Duration::from_secs(2));
        press(&mut ui, "\x1b");
        assert_eq!(ui.prompt.text, "draft", "too late to count as twice");
        press(&mut ui, "\x1b");
        assert_eq!(ui.prompt.text, "");
        press(&mut ui, "x");
        press(&mut ui, "\x1b");
        assert_eq!(ui.prompt.text, "x", "typing in between disarms it");
    }

    #[test]
    fn ctrl_c_clears_then_quits_and_a_turn_comes_first() {
        let mut ui = state();
        press(&mut ui, "draft");
        assert_eq!(control(&mut ui, 'c'), Action::None);
        assert_eq!(ui.prompt.text, "");
        assert_eq!(control(&mut ui, 'c'), Action::Quit);
        ui.activity = Some("working");
        assert_eq!(control(&mut ui, 'c'), Action::Cancel);
        ui.activity = None;
    }

    #[test]
    fn a_configured_key_runs_its_actions_and_an_unbound_one_types_nothing() {
        let mut ui = state();
        ui.keys = Bindings::parse(&std::collections::BTreeMap::from([
            ("ctrl+e".to_owned(), vec!["editor.open".to_owned()]),
            ("ctrl+g".to_owned(), Vec::new()),
        ]))
        .unwrap();
        assert_eq!(control(&mut ui, 'e'), Action::Edit);
        assert_eq!(control(&mut ui, 'g'), Action::None);
        assert_eq!(ui.prompt.text, "");
    }

    #[test]
    fn an_action_whose_condition_fails_falls_through_to_editing() {
        let mut ui = state();
        ui.keys = Bindings::parse(&std::collections::BTreeMap::from([(
            "up".to_owned(),
            vec!["app.quit".to_owned()],
        )]))
        .unwrap();
        // Quit needs an empty prompt; with text, Up is the prompt's own key.
        ui.prompt.set("a\nb".into());
        assert_eq!(ui.key(Key::new(Code::Up)), Action::None);
        assert_eq!(ui.prompt.text, "a\nb");
        ui.prompt.set(String::new());
        assert_eq!(ui.key(Key::new(Code::Up)), Action::Quit);
    }

    #[test]
    fn keys_edit_send_and_recall() {
        let mut ui = state();
        assert_eq!(press(&mut ui, "hello\r"), Action::Send("hello".into()));
        assert_eq!(ui.prompt.text, "");
        assert_eq!(press(&mut ui, "   \r"), Action::None);
        ui.prompt.set(String::new());
        ui.key(Key::new(Code::Up));
        assert_eq!(ui.prompt.text, "hello");
        ui.key(Key::new(Code::Down));
        assert_eq!(ui.prompt.text, "");
        // A newline, then Up moves within the prompt before reaching history.
        press(&mut ui, "ab");
        ui.key(Key {
            shift: true,
            ..Key::new(Code::Enter)
        });
        press(&mut ui, "c");
        // Outside the kitty protocol, Alt-Enter and Ctrl-J are the newline.
        ui.key(Key {
            alt: true,
            ..Key::new(Code::Enter)
        });
        ui.key(Key {
            control: true,
            ..Key::new(Code::Char('j'))
        });
        assert_eq!(ui.prompt.text, "ab\nc\n\n");
        press(&mut ui, "\x08\x08");
        ui.key(Key::new(Code::Up));
        assert_eq!((ui.prompt.text.as_str(), ui.prompt.cursor), ("ab\nc", 1));
        ui.key(Key {
            alt: true,
            ..Key::new(Code::Char('x'))
        });
        press(&mut ui, "\x08\x08");
        assert_eq!(ui.prompt.text, "b\nc", "alt keys type nothing");
        ui.prompt.set("one two.three  ".into());
        control(&mut ui, 'w');
        assert_eq!(ui.prompt.text, "one ");
        control(&mut ui, 'u');
        assert_eq!(ui.prompt.text, "");
        press(&mut ui, "draft");
        assert_eq!(control(&mut ui, 'g'), Action::Edit);
        ui.edited("from editor\n".into());
        assert_eq!(ui.prompt.text, "from editor");
        ui.activity = Some("working");
        // A prompt sent now is queued by the UI, not refused.
        assert_eq!(press(&mut ui, "\r"), Action::Send("from editor".into()));
        assert_eq!(control(&mut ui, 'c'), Action::Cancel);
        ui.activity = None;
        press(&mut ui, "draft");
        assert_eq!(control(&mut ui, 'c'), Action::None);
        assert_eq!(ui.prompt.text, "");
        assert_eq!(control(&mut ui, 'c'), Action::Quit);
        assert_eq!(control(&mut ui, 'd'), Action::Quit);
    }

    #[test]
    fn empty_send_interrupts_only_when_input_is_queued() {
        let mut ui = state();
        assert_eq!(press(&mut ui, "\r"), Action::None);
        ui.queued("one");
        ui.queued("two");
        assert_eq!(press(&mut ui, "\r"), Action::SendNow);
        assert_eq!(ui.pending, ["one", "two"], "the authority owns delivery");
        ui.prompt.set(" \t".into());
        assert_eq!(press(&mut ui, "\r"), Action::SendNow);
        assert_eq!(ui.prompt.text, " \t", "keep an unsent whitespace draft");
        ui.prompt.set("another".into());
        assert_eq!(press(&mut ui, "\r"), Action::Send("another".into()));
        ui.pending(Vec::new());
        assert_eq!(press(&mut ui, "\r"), Action::None);
    }

    #[test]
    fn empty_send_interrupts_an_approval_without_answering_it() {
        let mut ui = state();
        let now = Instant::now();
        ui.ask(
            &Request::Shell(ShellCall {
                tool_call_id: "one".into(),
                command: "true".into(),
                environment: environment(&["/bin/sh", "-c"]),
                timeout: 1,
                input: None,
                output: None,
                view: false,
            }),
            None,
            WHY,
            now,
        );
        ui.queued("follow-up");
        assert_eq!(
            ui.answer(&Input::Key(Key::new(Code::Enter)), now),
            Action::SendNow
        );
        assert!(
            ui.asking(),
            "only the authority closes the unanswered approval"
        );
        assert_eq!(ui.pending, ["follow-up"]);
        ui.pending(Vec::new());
        assert_eq!(
            ui.answer(&Input::Key(Key::new(Code::Enter)), now),
            Action::None
        );
    }

    /// Where a click with this effect lands, for the tests that press it.
    fn at(ui: &State, click: Click) -> (usize, usize) {
        let pinned = ui.pinned(ui.local.height);
        let top = ui.local.height - pinned.rows.len();
        for (row, hits) in pinned.hits.iter().enumerate() {
            for hit in hits {
                if hit.click == click {
                    return (top + row, hit.start);
                }
            }
        }
        panic!("no {click:?} on the frame");
    }
    fn click(ui: &mut State, at: (usize, usize)) -> Option<Action> {
        let (row, column) = at;
        let now = ui.clock.now();
        ui.mouse(
            &Mouse {
                code: Code::Click,
                column,
                row,
            },
            now,
        )
    }

    #[test]
    fn a_click_does_what_the_row_it_lands_on_says() {
        let mut ui = state();
        // The way back from a scroll: the newest row.
        ui.update(Event::Text {
            content: (0..400).map(|n| format!("row {n}\n")).collect(),
        });
        ui.take();
        ui.local.scroll = 3;
        ui.local.scroll_max = 3;
        let back = at(&ui, Click::Latest);
        assert_eq!(click(&mut ui, back), None);
        assert_eq!(ui.local.scroll, 0, "the way back returns to the newest row");
        // The session's name opens the list of sessions.
        let badge = at(&ui, Click::Session);
        assert_eq!(
            click(&mut ui, badge),
            Some(Action::Run(Command {
                name: "session",
                arg: None
            }))
        );
        // A list's row: one click chooses it, a second takes it.
        ui.offer("profile", "", items(&["one", "two"], "one"));
        let row = at(&ui, Click::Pick(1));
        assert_eq!(click(&mut ui, row), None);
        assert_eq!(
            ui.local.pick.as_ref().unwrap().chosen().unwrap().label,
            "two"
        );
        assert!(matches!(click(&mut ui, row), Some(Action::Run(_))));
        assert!(ui.local.pick.is_none(), "taken, so closed");
        // A question's hints answer it, each with its own key.
        // Asked before the guard began, so the first click answers it.
        let asked = ui.clock.now();
        ui.ask_display(
            lh_core::authority::Question {
                id: 1,
                run: 2,
                tool_call_id: "call".into(),
                call: "true".into(),
                details: "details".into(),
                child: None,
                why: "ask".into(),
            },
            asked,
        );
        ui.clock.advance(Duration::from_millis(GUARD));
        let no = at(&ui, Click::Answer(false, Some(1)));
        assert_eq!(
            click(&mut ui, no),
            Some(Action::Answer {
                run: 2,
                id: 1,
                choice: Approval::Deny,
            })
        );
        ui.ask_display(
            lh_core::authority::Question {
                id: 2,
                run: 3,
                tool_call_id: "call".into(),
                call: "true".into(),
                details: "details".into(),
                child: None,
                why: "ask".into(),
            },
            asked,
        );
        let yes = at(&ui, Click::Answer(true, Some(2)));
        assert_eq!(
            click(&mut ui, yes),
            Some(Action::Answer {
                run: 3,
                id: 2,
                choice: Approval::AllowOnce,
            })
        );
    }

    #[test]
    fn a_finished_calls_row_names_the_file_its_output_went_to() {
        let mut ui = state();
        let call = Call {
            id: "c1".into(),
            command: "pwd".into(),
            input: None,
            output: Some("c1.out".into()),
            view: false,
            tool: "shell",
            since: ui.clock.moment(),
            why: None,
        };
        let message = Message {
            tool_call_id: Some("c1".into()),
            result: Some(ToolResult {
                elapsed_ms: Some(1_200),
                ..ToolResult::new(lh_core::conversation::Status::Exited)
            }),
            ..Message::text(Role::Tool, "output".into())
        };
        ui.result(&call, &message);
        let row = texts(&ui.take()).remove(0);
        assert!(row.starts_with("$ pwd"), "{row:?}");
        // The row a click lands on opens the file, never the output's text.
        assert_eq!(
            click_row(&mut ui, 80, "$ pwd", 0),
            Action::View("c1.out".into())
        );
    }

    #[test]
    fn a_wrapped_calls_second_row_opens_its_file() {
        let mut ui = state();
        let call = Call {
            id: "c1".into(),
            command: format!("echo {}", "x".repeat(115)),
            input: None,
            output: Some("c1.out".into()),
            view: false,
            tool: "shell",
            since: ui.clock.moment(),
            why: None,
        };
        let message = Message {
            tool_call_id: Some("c1".into()),
            result: Some(ToolResult::new(lh_core::conversation::Status::Exited)),
            ..Message::text(Role::Tool, "output".into())
        };
        ui.result(&call, &message);
        assert_eq!(
            click_row(&mut ui, 40, "$ echo", 1),
            Action::View("c1.out".into())
        );
    }

    #[test]
    fn a_denied_calls_row_names_the_rule_that_denied_it() {
        let mut ui = state();
        ui.local.width = 120;
        let mut reply = Message::text(Role::Assistant, String::new());
        reply.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"git push"}"#.into(),
        ));
        say(&mut ui, reply);
        let why = r#"shell rule 3 "git push.*": deny"#;
        ui.update(Event::Record(Record::Policy(
            lh_core::record::PolicyRecord {
                tool_call_id: "one".into(),
                command: Some("git push".into()),
                mcp: None,
                agent: None,
                decision: Some(lh_core::policy::Action::Deny),
                rule: Some(3),
                why: Some(why.into()),
                approval: None,
            },
        )));
        let skipped = ToolResult::skipped(lh_core::conversation::Skip::Denied);
        say(&mut ui, Message::tool("one".into(), skipped, String::new()));
        let rows = texts(&ui.take());
        assert!(
            rows.iter()
                .any(|row| row.starts_with("$ git push") && row.contains(why)),
            "{rows:?}"
        );
    }

    #[test]
    fn the_turns_phase_cancels_it() {
        let mut ui = state();
        ui.activity = Some("working");
        ui.model_activity = Some(ModelActivity::Generating);
        ui.since = Some(ui.clock.moment());
        let phase = at(&ui, Click::Cancel);
        assert_eq!(click(&mut ui, phase), Some(Action::Cancel));
        // Nothing runs, so the phase is gone and the row cannot be clicked.
        ui.activity = None;
        ui.model_activity = None;
        ui.since = None;
        assert!(ui.phase().is_none());
    }

    #[test]
    fn a_prompt_sent_during_a_turn_waits_in_the_chat_and_enters_where_it_can() {
        let mut ui = state();
        ui.local.width = 30;
        ui.user("first");
        ui.take();
        // The UI queues it: it waits at the end of the chat, where the turn
        // will read it, with its first line and an ellipsis for the rest.
        assert_eq!(
            press(&mut ui, "second\nline\r"),
            Action::Send("second\nline".into())
        );
        ui.queued("second\nline");
        assert_eq!(texts(&ui.tail()), ["", "» second …"]);
        // The input frame holds the prompt alone: no queued row sits in it.
        let (live, _, _) = ui.input(10);
        let rule = rule(&ui);
        assert_eq!(texts(&live)[..2], ["", rule.as_str()]);
        assert!(!texts(&live).iter().any(|line| line.starts_with('»')));
        // Two wait as a list, each with its place.
        ui.queued("third");
        assert_eq!(
            texts(&ui.tail()),
            ["", "» 1. second …", "» 2. third"],
            "several read as a list"
        );
        ui.entered("second\nline");
        ui.entered("third");
        assert_eq!(
            texts(&ui.take()),
            ["", "second", "line", "", "third"],
            "set apart like a sent prompt"
        );
        assert!(ui.tail().is_empty(), "nothing waits");
    }

    #[test]
    fn authoritative_queue_resync_leaves_the_unsent_draft_alone() {
        let mut ui = state();
        ui.queued("already delivered");
        ui.prompt.set("unsent\nwhole draft".into());
        ui.pending(vec!["still queued\nwhole input".into()]);
        assert_eq!(ui.pending, ["still queued\nwhole input"]);
        assert_eq!(ui.prompt.text, "unsent\nwhole draft");
        ui.pending(Vec::new());
        assert!(ui.pending.is_empty());
        assert_eq!(ui.prompt.text, "unsent\nwhole draft");
    }

    #[test]
    fn prompts_the_turn_never_took_return_to_the_prompt() {
        let mut ui = state();
        ui.queued("one");
        ui.queued("two");
        ui.prompt.set("draft".into());
        ui.returned(vec!["one".into(), "two".into()]);
        assert_eq!(ui.prompt.text, "one\n\ntwo\n\ndraft");
        assert_eq!(texts(&ui.take()), ["returned 2 queued prompts"]);
        // Nothing waits anymore.
        let (live, _, _) = ui.input(10);
        assert!(!texts(&live).iter().any(|line| line.starts_with('»')));
    }

    #[test]
    fn returned_prompts_remain_whole_in_history_when_the_display_is_clipped() {
        let mut ui = state();
        let first = format!("first{}", "x".repeat(INPUT_LIMIT - 5));
        let second = format!("second{}", "y".repeat(INPUT_LIMIT - 6));
        ui.returned(vec![first.clone(), second.clone()]);
        assert!(ui.prompt.text.len() <= INPUT_LIMIT);
        ui.prompt.key(Key::new(Code::Up)).unwrap();
        assert_eq!(ui.prompt.text, second);
        ui.prompt.key(Key::new(Code::Up)).unwrap();
        assert_eq!(ui.prompt.text, first);
    }

    #[test]
    fn only_working_children_are_above_input_without_moving_its_cursor() {
        let mut ui = state();
        ui.meta.id = "parent".into();
        ui.agents = vec![child("parent/draft", false), child("parent/review", true)];
        let (rows, row, column) = ui.input(8);
        let rule = rule(&ui);
        let rows = texts(&rows);
        assert_eq!(
            rows[..2],
            ["⠋ review · generating", rule.as_str()],
            "a child's row names it, what it does, and spins with its own frames"
        );
        assert_eq!(rows[2], "", "an empty prompt is blank");
        assert_eq!((row, column), (2, 0));
        for height in 1..8 {
            let (rows, row, _) = ui.input(height);
            assert!(rows.len() <= height);
            assert!(row < rows.len());
        }
        ui.select();
        assert!(ui.agents.is_empty());
    }

    #[test]
    fn idle_children_leave_no_strip_or_overflow() {
        let mut ui = state();
        let (without_agents, _, _) = ui.input(8);
        ui.agents = (0..10)
            .map(|i| child(&format!("parent/{i}"), false))
            .collect();
        let (rows, _, _) = ui.input(8);
        assert_eq!(texts(&rows), texts(&without_agents));
    }

    #[test]
    fn agent_strip_overflow_counts_only_working_children() {
        let mut ui = state();
        ui.agents = (0..10)
            .map(|i| child(&format!("parent/{i}"), i % 2 == 1))
            .collect();
        let (rows, row, column) = ui.input(8);
        let rule = rule(&ui);
        assert_eq!(
            texts(&rows)[..4],
            [
                "⠋ 1 · generating",
                "⠋ 3 · generating",
                "3 more agents",
                rule.as_str(),
            ]
        );
        assert_eq!((row, column), (4, 0), "the caret is on the prompt");
        for agent in &mut ui.agents {
            agent.busy = false;
        }
        let (rows, _, _) = ui.input(8);
        assert!(!texts(&rows).iter().any(|line| line.contains("agents")));
    }

    #[test]
    fn returned_prompts_are_cut_to_the_prompt_limit_keeping_the_draft() {
        let mut ui = state();
        let long = "x".repeat(INPUT_LIMIT);
        ui.queued(&long);
        ui.prompt.set("draft".into());
        ui.returned(vec![long]);
        assert!(ui.prompt.text.len() <= INPUT_LIMIT);
        assert!(ui.prompt.text.ends_with("\n\ndraft"));
        assert_eq!(ui.message, "InputLimit");
    }

    #[test]
    fn ctrl_c_clears_the_prompt_and_up_brings_it_back() {
        let mut ui = state();
        press(&mut ui, "one two");
        control(&mut ui, 'c');
        assert_eq!(ui.prompt.text, "");
        ui.key(Key::new(Code::Up));
        assert_eq!(ui.prompt.text, "one two");
        // Ctrl-Z is no key of the prompt's.
        control(&mut ui, 'z');
        assert_eq!(ui.prompt.text, "one two");
    }

    #[test]
    fn paste_is_bounded() {
        let mut ui = state();
        let long = "z".repeat(INPUT_LIMIT);
        ui.paste(Some(&long));
        ui.paste(Some("more"));
        assert_eq!(ui.message, "InputLimit");
        assert_eq!(ui.prompt.text.len(), INPUT_LIMIT);
        let mut ui = state();
        ui.paste(None);
        assert_eq!(
            (ui.message.as_str(), ui.prompt.text.as_str()),
            ("InputLimit", "")
        );
    }

    fn tab(state: &mut State) -> Action {
        state.key(Key::new(Code::Tab))
    }
    fn arrow(state: &mut State, code: Code) {
        state.key(Key::new(code));
    }
    /// The open list's rows under the prompt, the count last.
    fn listed(state: &State) -> Vec<String> {
        state.listed().unwrap()
    }
    fn rule(state: &State) -> String {
        state.top_rule().text()
    }
    fn items(names: &[&str], current: &str) -> Vec<Item> {
        (names.iter())
            .map(|name| Item {
                value: name.to_string(),
                label: name.to_string(),
                detail: String::new(),
                current: *name == current,
                ..Item::default()
            })
            .collect()
    }

    #[test]
    fn typing_slash_opens_the_commands_and_each_letter_filters_them() {
        let mut ui = state();
        press(&mut ui, "/");
        let rows = listed(&ui);
        assert_eq!(rows.last().unwrap(), &format!("{0}/{0}", usages().count()));
        press(&mut ui, "r");
        let rows = listed(&ui);
        assert!(rows[0].starts_with("›   rewind"), "{rows:?}");
        press(&mut ui, "x");
        assert!(listed_closed(&ui), "no match closes the list");
        press(&mut ui, "\x08");
        assert_eq!(ui.prompt.text, "/r");
        assert!(!listed_closed(&ui), "a backspace that matches reopens it");
        press(&mut ui, " ");
        assert!(listed_closed(&ui), "a space ends the name");
        // Text set without typing does not open the list; the next key does.
        ui.prompt.set("/r".into());
        assert!(listed_closed(&ui));
        press(&mut ui, "\x08");
        assert_eq!(ui.prompt.text, "/");
        assert!(!listed_closed(&ui));
    }

    #[test]
    fn tab_completes_one_command_and_lists_several() {
        let mut ui = state();
        press(&mut ui, "/pr");
        assert_eq!(tab(&mut ui), Action::None);
        assert_eq!(ui.prompt.text, "/profile ");
        ui.prompt.set("/he".into());
        tab(&mut ui);
        assert_eq!(ui.prompt.text, "/help", "a bare command takes no space");
        // A bare `/` lists every command; typing filters, prefixes first.
        ui.prompt.set("/".into());
        tab(&mut ui);
        let rows = listed(&ui);
        assert_eq!(rows.last().unwrap(), &format!("{0}/{0}", usages().count()));
        assert!(rows[0].starts_with("›   new [TEXT]      start a new session"));
        press(&mut ui, "n");
        let rows = listed(&ui);
        assert!(rows[0].starts_with("›   new [TEXT]"), "{rows:?}");
        assert!(rows[1].starts_with("    name [TEXT]"), "{rows:?}");
        arrow(&mut ui, Code::Down);
        // Tab fills in the choice and its space, without running it.
        assert_eq!(tab(&mut ui), Action::None);
        assert_eq!(ui.prompt.text, "/name ");
        assert!(listed_closed(&ui));
        // Enter runs the choice.
        ui.prompt.set("/".into());
        tab(&mut ui);
        press(&mut ui, "hel");
        assert_eq!(
            press(&mut ui, "\r"),
            Action::Run(Command {
                name: "help",
                arg: None
            })
        );
        // Esc closes the list and keeps the text; it does not open the editor.
        ui.prompt.set("/".into());
        tab(&mut ui);
        press(&mut ui, "re");
        assert_eq!(press(&mut ui, "\x1b"), Action::None);
        assert_eq!(ui.prompt.text, "/re");
        assert!(listed_closed(&ui));
        // A space ends the command name, and the list.
        ui.prompt.set("/".into());
        tab(&mut ui);
        press(&mut ui, "new ");
        assert!(listed_closed(&ui));
        // An argument with choices asks the UI for them.
        ui.prompt.set("/profile fa".into());
        assert_eq!(tab(&mut ui), Action::Pick("profile", "fa".into()));
        ui.prompt.set("/rewind ".into());
        assert_eq!(tab(&mut ui), Action::Pick("rewind", String::new()));
        ui.prompt.set("/new plan".into());
        assert_eq!(tab(&mut ui), Action::None);
        ui.prompt.set("/bogus".into());
        tab(&mut ui);
        assert_eq!(ui.prompt.text, "/bogus", "no match leaves the word");
        press(&mut ui, "\r");
        assert_eq!(ui.message, "UnknownCommand");
        assert_eq!(ui.prompt.text, "/bogus", "a failed command stays to fix");
        ui.prompt.set(String::new());
        assert_eq!(
            press(&mut ui, " :not a command\r"),
            Action::Send(" :not a command".into())
        );
    }
    fn listed_closed(state: &State) -> bool {
        state.local.pick.is_none()
    }

    #[test]
    fn an_argument_list_filters_by_the_prompt_and_runs_the_choice() {
        let mut ui = state();
        let names = [
            "GLM 5.3 Flash",
            "MiMo V2.6 Flash",
            "MiMo V2.6 Pro [EXPENSIVE]",
        ];
        ui.offer("profile", "", items(&names, "MiMo V2.6 Flash"));
        assert_eq!(ui.prompt.text, "/profile ");
        assert_eq!(
            listed(&ui),
            [
                "    GLM 5.3 Flash",
                "› * MiMo V2.6 Flash",
                "    MiMo V2.6 Pro [EXPENSIVE]",
                "3/3"
            ],
            "the current one is chosen first"
        );
        // Spaces belong to the argument; up and down stop at the ends.
        press(&mut ui, "mimo v");
        arrow(&mut ui, Code::Down);
        arrow(&mut ui, Code::Down);
        control(&mut ui, 'p');
        control(&mut ui, 'n');
        assert_eq!(
            press(&mut ui, "\r"),
            Action::Run(Command {
                name: "profile",
                arg: Some("MiMo V2.6 Pro [EXPENSIVE]".into())
            })
        );
        assert_eq!(ui.prompt.text, "");
        // Backspacing into the command closes it; Ctrl-C closes it too.
        ui.offer("effort", "", items(&["low", "high"], "high"));
        press(&mut ui, "\x08");
        assert!(listed_closed(&ui));
        ui.offer("effort", "h", items(&["low", "high"], ""));
        assert_eq!(control(&mut ui, 'c'), Action::None);
        assert!(listed_closed(&ui));
        assert_eq!(ui.prompt.text, "/effort h");
        // A paste filters as typing does; with no match, Enter sends what
        // was typed, as the command it is.
        ui.offer("effort", "", items(&["low", "high"], ""));
        ui.paste(Some("zz"));
        assert_eq!(listed(&ui), ["0/2"]);
        assert!(matches!(press(&mut ui, "\r"), Action::Run(_)));
        assert!(listed_closed(&ui));
        // The list fits a short terminal and leaves the prompt in view.
        ui.offer("effort", "", items(&["low", "high"], ""));
        let (live, row, _) = ui.input(4);
        assert!(live.len() <= 4);
        assert!(texts(&live)[row].starts_with("/effort"));
    }

    #[test]
    fn a_costly_command_waits_for_yes() {
        let mut ui = state();
        let command = Command {
            name: "profile",
            arg: Some("far".into()),
        };
        ui.offer("profile", "", items(&["far"], ""));
        ui.local
            .confirm("profile far: re-reads ~1000 tokens".into(), command);
        assert!(listed_closed(&ui), "the question replaces the list");
        let (live, _, _) = ui.input(10);
        let shown = texts(&live);
        // The question takes the strip above the input, which keeps its rows.
        assert_eq!(
            shown[..2],
            [
                "? profile far: re-reads ~1000 tokens",
                "y goes ahead · n or esc keeps things as they are"
            ]
        );
        assert_eq!(shown[2], rule(&ui), "the input stays, its rule below");
        // Other keys and pastes do nothing; n, Esc, or Ctrl-C drop it.
        assert_eq!(press(&mut ui, "x"), Action::None);
        ui.paste(Some("y"));
        assert_eq!(ui.prompt.text, "/profile ");
        assert_eq!(press(&mut ui, "n"), Action::None);
        assert_eq!(ui.local.confirm, None);
        assert_eq!(press(&mut ui, "n"), Action::None, "the prompt again");
        for no in ["\x1b", "n"] {
            let command = Command {
                name: "profile",
                arg: Some("far".into()),
            };
            ui.local.confirm("costs".into(), command);
            press(&mut ui, no);
            assert_eq!(ui.local.confirm, None);
        }
        let command = Command {
            name: "profile",
            arg: Some("far".into()),
        };
        ui.local.confirm("costs".into(), command);
        let Action::Confirmed(command) = press(&mut ui, "y") else {
            panic!("y goes ahead");
        };
        assert_eq!(command.arg.as_deref(), Some("far"));
    }

    #[test]
    fn tab_on_a_snippet_word_replaces_it_and_leaves_other_tabs_alone() {
        let tmp = lh_testkit::tempdir();
        std::fs::write(tmp.path().join("review.md"), "review it\n").unwrap();
        std::fs::write(tmp.path().join("review.txt"), "text").unwrap();
        let mut ui = state();
        ui.host.snippets = vec![tmp.path().to_path_buf()];
        ui.host.cwd = tmp.path().to_path_buf();
        // One match expands, the words around it stay.
        let tab = |ui: &mut State, keys: &str| {
            let Action::Snippet(start, word, room, runs) = press(ui, keys) else {
                panic!("expected one snippet");
            };
            let Some(Found::One { path, .. }) = snippet::complete(&word, &ui.host).unwrap() else {
                panic!("the word names one file");
            };
            let text = snippet::text(&path, room, runs, || panic!("not executable"));
            ui.insert(start, text);
        };
        tab(&mut ui, "please $review.m\t");
        assert_eq!(ui.prompt.text, "please review it");
        assert_eq!(ui.prompt.cursor, "please review it".len());
        // Several open a list, filtered by the word; Enter expands the
        // choice, Tab only fills in its name.
        ui.prompt.set(String::new());
        press(&mut ui, "see $review\t");
        let rows = listed(&ui);
        assert_eq!(rows.last().unwrap(), "2/2");
        assert!(
            rows[0].starts_with("›   review.md  "),
            "the file's path follows"
        );
        press(&mut ui, ".t");
        assert!(listed(&ui)[0].starts_with("›   review.txt"));
        super::tests::tab(&mut ui);
        assert_eq!(ui.prompt.text, "see $review.txt");
        ui.prompt.set("$".into());
        super::tests::tab(&mut ui);
        assert_eq!(
            listed(&ui).last().unwrap(),
            "2/2",
            "a bare `$` lists them all"
        );
        let Action::Snippet(start, word, _, _) = press(&mut ui, "\r") else {
            panic!("Enter expands the choice");
        };
        assert_eq!((start, word.as_str()), (0, "review.md"));
        // No match leaves the word, and that Tab takes no tab with it,
        // as a `/` line with no match does; a Tab outside a `$` word is
        // still a tab.
        ui.prompt.set(String::new());
        press(&mut ui, "$gone\t");
        assert_eq!(ui.prompt.text, "$gone");
        assert_eq!(ui.message, "");
        ui.prompt.set(String::new());
        press(&mut ui, "plain\t");
        assert_eq!(ui.prompt.text, "plain\t");
        // An unreadable path names its error in the message.
        ui.prompt.set(String::new());
        tab(&mut ui, "$./gone\t");
        assert_eq!(ui.prompt.text, "$./gone");
        assert_eq!(ui.message, "FileNotFound");
        ui.prompt.set(String::new());
    }

    #[test]
    fn reply_markdown_loses_its_markers_and_keeps_its_text() {
        let mut ui = state();
        ui.update(Event::Text {
            content: "**bold** and `code`\n# Heading\n```\nraw **x**\n```\n".into(),
        });
        let lines = ui.take();
        assert_eq!(
            texts(&lines),
            ["bold and code", "# Heading", "```", "raw **x**", "```"]
        );
        assert_eq!(
            lines[0].0,
            [
                (Style::Bold, "bold".into()),
                (Style::Plain, " and ".into()),
                (Style::Code, "code".into()),
            ]
        );
        // A heading keeps its `#`s, so its level is still there to read, and
        // the whole row carries the accent.
        assert_eq!(lines[1].0, [(Style::Accent, "# Heading".into())]);
        // The fence's own rows keep their backticks in the secondary color,
        // and its content is as the model wrote it, in the foreground one.
        assert_eq!(lines[2].0, [(Style::Secondary, "```".into())]);
        assert_eq!(lines[3].0, [(Style::Plain, "raw **x**".into())]);
        assert_eq!(lines[4].0, [(Style::Secondary, "```".into())]);
        // A fence left open ends with the message that opened it: the next
        // reply is plain text again.
        ui.update(Event::Text {
            content: "```\nstill code".into(),
        });
        say(
            &mut ui,
            Message::text(Role::Assistant, "```\nstill code".into()),
        );
        let open = ui.take();
        // The closing row never came, so the only rows are the opening one
        // and the code under it.
        assert_eq!(texts(&open), ["```", "still code"]);
        assert_eq!(open[1].0, [(Style::Plain, "still code".into())]);
        ui.update(Event::Text {
            content: "plain\n".into(),
        });
        let next = ui.tail();
        assert_eq!(texts(&next), ["plain"]);
        assert_eq!(next[0].0, [(Style::Plain, "plain".into())]);
    }

    #[test]
    fn a_reply_keeps_its_fence_rows_and_their_tag_one_to_one() {
        let mut ui = state();
        ui.update(Event::Text {
            content: "```json\n{\"a\": 1}\n```\n".into(),
        });
        let rows = ui.take();
        assert_eq!(texts(&rows), ["```json", "{\"a\": 1}", "```"]);
        assert_eq!(
            rows[0].0,
            [
                (Style::Secondary, "```".into()),
                (Style::Plain, "json".into()),
            ],
            "the fence's backticks are secondary, its tag foreground"
        );
        assert_eq!(rows[1].0, [(Style::Plain, "{\"a\": 1}".into())]);
        assert_eq!(rows[2].0, [(Style::Secondary, "```".into())]);
        assert!(ui.tail().is_empty(), "the fence left nothing live");
    }

    #[test]
    fn streamed_text_commits_full_rows_and_keeps_one_live() {
        let mut ui = state();
        ui.local.width = 11;
        ui.update(Event::Text {
            content: "hello wor".into(),
        });
        assert!(ui.take().is_empty());
        ui.update(Event::Text {
            content: "ld and more\nnext is a ".into(),
        });
        // The row is complete but still held: the row under it could underline
        // it into a heading, so it is drawn as the live row it is.
        assert!(ui.take().is_empty());
        assert_eq!(
            texts(&ui.tail()),
            ["hello", "world and", "more", "next is a "],
            "the row that fills is held, as the row under it may underline it"
        );
        ui.update(Event::Text {
            content: "longer row".into(),
        });
        let live = ui.tail();
        assert_eq!(
            texts(&live[..5]),
            ["hello", "world and", "more", "next is a", "longer row"],
            "the row breaks at the space it filled, which it does not keep"
        );
        let mut message = Message::text(Role::Assistant, "hello world and more\nnext".into());
        message.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"print 1..4"}"#.into(),
        ));
        say(&mut ui, message);
        assert_eq!(
            texts(&ui.take()),
            ["hello world and more", "next is a longer row"],
            "streamed text is not printed twice"
        );
        ui.local.width = 40;
        assert_eq!(
            texts(&ui.tail()),
            ["", "⢄ print 1..4  0s"],
            "a running call is a block of its own, set apart from the text"
        );
        assert_eq!(
            texts(&ui.input(10).0)[..2],
            ["", rule(&ui).as_str()],
            "the rule sets the prompt apart"
        );
        let result = ToolResult {
            exit_code: Some(0),
            artifact: Some("tool-3.bin".into()),
            ..ToolResult::new(lh_core::conversation::Status::Exited)
        };
        let text = "exit 0\n\na\nb\nc\nd\n".into();
        say(&mut ui, Message::tool("one".into(), result, text));
        let lines = ui.take();
        assert_eq!(
            texts(&lines),
            ["", "$ print 1..4"],
            "`$` leads, then the command; no output is printed"
        );
        assert!(
            lines[1]
                .0
                .iter()
                .all(|(style, _)| *style == Style::Secondary),
            "success is quiet: all of it in secondary"
        );
        say(&mut ui, Message::text(Role::Assistant, String::new()));
        let mut call = Message::text(Role::Assistant, String::new());
        call.tool_calls.push(ToolCall::shell(
            "two".into(),
            format!(r#"{{"command":"{}"}}"#, "x".repeat(80)),
        ));
        say(&mut ui, call);
        let failed = ToolResult {
            exit_code: Some(1),
            ..ToolResult::new(lh_core::conversation::Status::Exited)
        };
        ui.local.width = 30;
        say(
            &mut ui,
            Message::tool("two".into(), failed, "exit 1".into()),
        );
        let lines = ui.take();
        let shown = texts(&lines);
        assert_eq!(shown, [format!("$ {}  exit 1", "x".repeat(80))]);
        assert_eq!(
            lines.last().unwrap().0.last().unwrap(),
            &(Style::Accent, "exit 1".into())
        );
        // Thinking is never shown; the turn's end line follows directly.
        ui.update(Event::Reasoning {
            content: "hmm".into(),
            elapsed_ms: 123_400,
        });
        assert_eq!(ui.activity, Some("thinking"));
        assert!(ui.take().is_empty());
        ui.local.width = 34;
        finish(&mut ui, Err(Error::new(Error::CANCELLED)), 0);
        let lines = ui.take();
        // The end of the turn is a row the user reads: the calls above it
        // fold into one row, and the end line follows it.
        assert_eq!(lines.len(), 2, "{:?}", texts(&lines));
        assert!(
            texts(&lines)[0].starts_with("▸ 2 calls · x"),
            "{:?}",
            texts(&lines)[0]
        );
        assert_eq!(texts(&lines)[1], "cancelled · 0.0s");
        assert!(
            (lines[1].0.iter()).all(|(style, _)| *style == Style::Secondary),
            "a record, so all of it is secondary"
        );
        assert_eq!(ui.activity, None);
    }

    #[test]
    fn a_running_call_keeps_the_row_and_names_its_tool() {
        let mut ui = state();
        ui.local.width = 60;
        begin(&mut ui);
        ui.since = Some(ui.clock.moment());
        ui.update(Event::Requested);
        ui.update(Event::Generating);
        // The attempt record ends the model's phase before its calls arrive.
        attempt(&mut ui, Attempt::default());
        let mut reply = Message::text(Role::Assistant, String::new());
        reply.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"list"}"#.into(),
        ));
        say(&mut ui, reply);
        let rows = texts(&ui.tail());
        assert!(rows.iter().any(|row| row == "⢄ list  0s"), "{rows:?}");
        assert!(!rows.iter().any(|row| row.contains("thinking")), "{rows:?}");
        assert!(ui.phase().unwrap().contains("tooling"), "{:?}", ui.phase());
        say(
            &mut ui,
            Message::tool(
                "one".into(),
                ToolResult::new(lh_core::conversation::Status::Exited),
                String::new(),
            ),
        );
        assert!(ui.phase().is_none(), "the batch's last result ends the row");
    }

    #[test]
    fn a_child_call_reads_agenting_over_any_other_call() {
        let mut ui = state();
        ui.local.width = 60;
        begin(&mut ui);
        ui.since = Some(ui.clock.moment());
        ui.update(Event::Requested);
        ui.update(Event::Generating);
        let mut reply = Message::text(Role::Assistant, String::new());
        reply.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"list"}"#.into(),
        ));
        reply.tool_calls.push(ToolCall {
            id: "two".into(),
            function: Function {
                name: "agent".into(),
                arguments: r#"{"wait":["kid"]}"#.into(),
            },
            ..ToolCall::default()
        });
        say(&mut ui, reply);
        assert!(ui.phase().unwrap().contains("agenting"), "{:?}", ui.phase());
        // The child's result leaves the shell call, which names itself.
        say(
            &mut ui,
            Message::tool(
                "two".into(),
                ToolResult::new(lh_core::conversation::Status::Exited),
                String::new(),
            ),
        );
        assert!(ui.phase().unwrap().contains("tooling"), "{:?}", ui.phase());
    }

    #[test]
    fn one_blank_line_separates_turns_prompts_and_activity() {
        let mut ui = state();
        ui.local.width = 60;
        ui.activity = Some("working");
        ui.since = Some(ui.clock.moment());
        ui.update(Event::Requested);
        assert!(ui.top_rule().text().contains("⢄ requested 0s"));
        ui.user("go");
        for (event, label) in [
            (Event::Requested, "requested"),
            (Event::Generating, "generating"),
        ] {
            ui.update(event);
            // The phase is the top rule's, never a row of its own above it.
            assert!(ui.top_rule().text().contains(&format!("⢄ {label} 0s")));
            let (below, _, _) = ui.input(20);
            assert_eq!(below[1], ui.top_rule());
            assert_eq!(below[2].text(), "");
        }
        assert_eq!(texts(&ui.take()), ["go"]);
        assert!(ui.top_rule().text().contains("⢄ generating 0s"));
        ui.activity = None;
        ui.model_stopped();
        say(&mut ui, Message::text(Role::Assistant, "done".into()));
        assert_eq!(texts(&ui.take()), ["", "done"]);
        let rule = rule(&ui);
        assert_eq!(texts(&ui.input(20).0)[..2], ["", rule.as_str()]);
        ui.user("again");
        assert_eq!(texts(&ui.take()), ["", "again"]);
    }

    #[test]
    fn the_spinner_turns_as_the_turns_time_runs() {
        let mut ui = state();
        ui.local.width = 60;
        ui.activity = Some("working");
        ui.since = Some(ui.clock.moment());
        ui.update(Event::Requested);
        // The spinner stands four cells into the top rule: one past the rule
        // cells and the space that sets it off from them.
        let row = |ui: &State| ui.top_rule().text();
        let mut frames = Vec::new();
        for _ in 0..9 {
            frames.push(row(&ui).chars().nth(4).unwrap());
            ui.clock.advance(Duration::from_millis(80));
        }
        assert_eq!(frames, ['⢄', '⢂', '⢁', '⡁', '⡈', '⡐', '⡠', '⢄', '⢂']);
        // The redraw key moves with the spinner, and with the seconds.
        assert_eq!(ui.tick(), Some((0, 9)));
        ui.clock.advance(Duration::from_millis(300));
        assert_eq!(ui.tick(), Some((1, 12)));
        ui.clock.advance(Duration::from_millis(10));
        assert_eq!(ui.tick(), Some((1, 12)), "no redraw between steps");
        ui.clock.advance(Duration::from_millis(60));
        assert_eq!(ui.tick(), Some((1, 13)));
        assert!(row(&ui).starts_with("─── ⡠ requested 1s "), "{}", row(&ui));
    }

    #[test]
    fn a_narrow_rule_gives_up_the_word_before_the_clock() {
        let mut ui = state();
        ui.local.width = 60;
        ui.activity = Some("working");
        ui.since = Some(ui.clock.moment());
        ui.update(Event::Requested);
        ui.clock.advance(Duration::from_secs(75));
        // The row holds the spinner, the word, and the clock.
        assert!(ui.top_rule().text().contains("⡠ requested 1m15s"));
        // The word goes first, and the clock stays.
        ui.local.width = 21;
        let rule = ui.top_rule().text();
        assert!(rule.contains("⡠ 1m15s"), "{rule:?}");
        assert!(!rule.contains("requested"), "{rule:?}");
        assert_eq!(columns(&rule), ui.local.limit(), "the row is still filled");
        // Then the clock: the spinner is what is left.
        ui.local.width = 12;
        let rule = ui.top_rule().text();
        assert!(rule.contains('⡠'), "{rule:?}");
        assert!(!rule.contains("1m15s"), "{rule:?}");
        assert_eq!(columns(&rule), ui.local.limit(), "the row is still filled");
    }

    #[test]
    fn requested_changes_to_generating_and_stays_visible_through_text() {
        let mut ui = state();
        ui.local.width = 60;
        begin(&mut ui);
        ui.since = Some(ui.clock.moment());
        assert!(ui.phase().is_none(), "a busy turn is not a model request");
        ui.update(Event::Requested);
        assert_eq!(ui.phase().unwrap(), "⢄ requested 0s");
        ui.clock.advance(Duration::from_secs(1));
        ui.update(Event::Generating);
        ui.update(Event::Reasoning {
            content: "hidden thought".into(),
            elapsed_ms: 1000,
        });
        assert_eq!(ui.phase().unwrap(), "⡐ generating 1s");
        assert!(
            ui.take().is_empty(),
            "reasoning never enters the transcript"
        );
        ui.update(Event::Text {
            content: "the answer".into(),
        });
        let rows = texts(&ui.tail());
        assert!(rows.iter().any(|row| row == "the answer"));
        assert!(ui.top_rule().text().contains("⡐ generating 1s"));
        attempt(&mut ui, Attempt::default());
        assert!(ui.phase().is_none());
        say(&mut ui, Message::text(Role::Assistant, "the answer".into()));
        assert_eq!(texts(&ui.take()), ["the answer"]);
        // Replay never reconstructs a request from reasoning or a busy turn.
        let mut ui = state();
        let mut message = Message::text(Role::Assistant, "answer".into());
        message.reasoning = Some("hidden thought".into());
        replay(&mut ui, &[message]);
        assert_eq!(texts(&ui.take()), ["answer"]);
        assert!(ui.phase().is_none());
    }

    #[test]
    fn tool_only_generation_turns_into_tooling_and_never_survives_a_retry() {
        let mut ui = state();
        begin(&mut ui);
        ui.update(Event::Requested);
        ui.update(Event::Generating); // Tool arguments, without any text/reasoning.
        assert!(ui.phase().unwrap().contains("generating"));
        attempt(&mut ui, Attempt::default());
        assert!(ui.phase().is_none());
        let mut reply = Message::text(Role::Assistant, String::new());
        reply.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"list"}"#.into(),
        ));
        say(&mut ui, reply);
        assert!(ui.phase().unwrap().contains("tooling"));
        assert!(texts(&ui.tail()).iter().any(|row| row == "⢄ list  0s"));
        say(
            &mut ui,
            Message::tool(
                "one".into(),
                ToolResult::new(lh_core::conversation::Status::Exited),
                String::new(),
            ),
        );
        assert!(ui.phase().is_none(), "the batch's last result ends the row");
        ui.update(Event::Requested);
        assert!(ui.phase().unwrap().contains("requested"));
        attempt(
            &mut ui,
            Attempt {
                retry_ms: Some(500),
                ..Attempt::default()
            },
        );
        ui.clock.advance(Duration::from_millis(500));
        assert!(ui.phase().is_none(), "retry delay is not generation");
        ui.update(Event::Requested);
        assert!(ui.phase().unwrap().contains("requested"));
    }

    #[test]
    fn request_activity_does_not_survive_cancellation_completion_or_reset() {
        for end in 0..5 {
            let mut ui = state();
            begin(&mut ui);
            ui.update(Event::Requested);
            ui.update(Event::Generating);
            match end {
                0 => {
                    ui.activity = Some("cancelling");
                    ui.model_stopped();
                }
                1 => {
                    ui.activity = Some("interrupting");
                    ui.model_stopped();
                }
                2 => finish(&mut ui, Ok(Outcome::Completed), 0),
                3 => ui.update(Event::Reset),
                4 => ui.select(),
                _ => unreachable!(),
            }
            assert!(ui.phase().is_none());
            ui.update(Event::Generating);
            assert!(
                ui.phase().is_none(),
                "late output cannot revive a stopped request"
            );
        }
    }

    #[test]
    fn one_blank_line_sets_a_call_block_apart_from_the_reply_text() {
        let mut ui = state();
        ui.local.width = 60;
        let mut reply = Message::text(Role::Assistant, "looking".into());
        for id in ["one", "two"] {
            reply
                .tool_calls
                .push(ToolCall::shell(id.into(), r#"{"command":"run"}"#.into()));
        }
        let result = || ToolResult {
            exit_code: Some(0),
            elapsed_ms: Some(600),
            ..ToolResult::new(lh_core::conversation::Status::Exited)
        };
        let messages = [
            Message::text(Role::User, "go".into()),
            reply,
            Message::tool("one".into(), result(), "exit 0".into()),
            Message::tool("two".into(), result(), "exit 0".into()),
            Message::text(Role::Assistant, "done".into()),
        ];
        replay(&mut ui, &messages);
        assert_eq!(
            texts(&ui.take()),
            [
                "go",
                "",
                "looking",
                "",
                "▸ 2 calls · 1.2s · run",
                "",
                "done"
            ],
            "a block of calls is set apart from the text on either side"
        );
        // A call block still ends the turn with nothing after it.
        let mut ui = state();
        ui.local.width = 60;
        let mut reply = Message::text(Role::Assistant, String::new());
        reply.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"true"}"#.into(),
        ));
        replay(&mut ui, &[Message::text(Role::User, "go".into()), reply]);
        assert_eq!(
            texts(&ui.take()),
            ["go", "", "$ true  no result: it may have run"],
            "a call is separated from the user message"
        );
    }

    #[test]
    fn a_block_of_calls_folds_into_one_row_and_a_click_opens_it() {
        let mut ui = state();
        ui.local.width = 60;
        let mut reply = Message::text(Role::Assistant, String::new());
        for id in ["one", "two"] {
            reply
                .tool_calls
                .push(ToolCall::shell(id.into(), r#"{"command":"run"}"#.into()));
        }
        let result = || ToolResult {
            exit_code: Some(0),
            elapsed_ms: Some(600),
            ..ToolResult::new(lh_core::conversation::Status::Exited)
        };
        let messages = [
            Message::text(Role::User, "go".into()),
            reply,
            Message::tool("one".into(), result(), "exit 0".into()),
            Message::tool("two".into(), result(), "exit 0".into()),
            Message::text(Role::Assistant, "done".into()),
        ];
        let records: Vec<Record> = (messages.iter().cloned())
            .map(|message| Record::Message { message })
            .collect();
        // A session opens with the transcript read once, as the view reads
        // it: the row a folded block folds into is the one a click acts on.
        replay(&mut ui, &messages);
        let folded = "▸ 2 calls · 1.2s · run";
        assert_eq!(texts(&ui.take()), ["go", "", folded, "", "done"]);
        assert_eq!(
            row_texts(&ui.fold(&records)),
            ["go", "", folded, "", "done"]
        );
        // The row a click lands on opens the block again: the rows it showed
        // come back under it, and its arrow turns over.
        assert_eq!(click_row(&mut ui, 80, folded, 0), Action::Relay);
        let opened = "▾ 2 calls · 1.2s · run";
        assert_eq!(
            row_texts(&ui.fold(&records)),
            ["go", "", opened, "$ run  0.6s", "$ run  0.6s", "", "done"],
            "opening it shows the rows it folded"
        );
        // A row that folds nothing does what a row of the transcript does,
        // and the opened row folds it again.
        assert_eq!(click_row(&mut ui, 80, "$ run", 0), Action::None);
        assert_eq!(click_row(&mut ui, 80, opened, 0), Action::Relay);
        assert_eq!(
            row_texts(&ui.fold(&records)),
            ["go", "", folded, "", "done"]
        );
    }

    #[test]
    fn a_wrapped_fold_header_opens_on_a_click() {
        let mut ui = state();
        let label = "l".repeat(60);
        let mut reply = Message::text(Role::Assistant, String::new());
        for id in ["one", "two"] {
            reply.tool_calls.push(ToolCall::shell(
                id.into(),
                format!(r#"{{"command":"{label}"}}"#),
            ));
        }
        let result = || ToolResult::new(lh_core::conversation::Status::Exited);
        let messages = [
            Message::text(Role::User, "go".into()),
            reply,
            Message::tool("one".into(), result(), "exit 0".into()),
            Message::tool("two".into(), result(), "exit 0".into()),
            Message::text(Role::Assistant, "done".into()),
        ];
        replay(&mut ui, &messages);
        assert_eq!(click_row(&mut ui, 40, "▸ 2 calls", 1), Action::Relay);
        let frame = ui.frame(40, 30);
        assert!(
            frame
                .rows
                .iter()
                .any(|line| line.text().starts_with("▾ 2 calls")),
            "the block opened"
        );
    }

    #[test]
    fn a_folding_block_takes_back_the_rows_the_screen_shows() {
        let mut ui = state();
        ui.local.width = 60;
        let mut reply = Message::text(Role::Assistant, String::new());
        for id in ["one", "two"] {
            reply
                .tool_calls
                .push(ToolCall::shell(id.into(), r#"{"command":"run"}"#.into()));
        }
        say(&mut ui, Message::text(Role::User, "go".into()));
        say(&mut ui, reply);
        let result = || ToolResult {
            exit_code: Some(0),
            elapsed_ms: Some(600),
            ..ToolResult::new(lh_core::conversation::Status::Exited)
        };
        for id in ["one", "two"] {
            say(&mut ui, Message::tool(id.into(), result(), "exit 0".into()));
        }
        // No row the user reads follows the calls yet: they stand, and the
        // view has nothing to take back.
        assert_eq!(
            texts(&ui.take()),
            ["go", "", "$ run  0.6s", "$ run  0.6s"],
            "the rows stand while nothing the user reads follows them"
        );
        say(&mut ui, Message::text(Role::Assistant, "done".into()));
        // The reply folds them: the rows the screen shows go back, and the one
        // row that counts them takes their place.
        assert_eq!(texts(&ui.take()), ["▸ 2 calls · 1.2s · run", "", "done"]);
    }

    #[test]
    fn thinking_between_calls_reads_in_their_block() {
        let mut ui = state();
        ui.local.width = 60;
        let reasoning = |output_ms, answer_ms| Attempt {
            usage: Some(Usage {
                prompt_tokens: 900,
                completion_tokens: 40,
                cached_tokens: None,
                cache_write_tokens: None,
                cache_write_1h_tokens: None,
                reasoning_tokens: Some(30),
                cost_usd: None,
            }),
            output_ms: Some(output_ms),
            answer_ms: Some(answer_ms),
            ..Attempt::default()
        };
        say(&mut ui, Message::text(Role::User, "go".into()));
        attempt(&mut ui, reasoning([120, 5_000], [4_120, 5_000]));
        assert_eq!(texts(&ui.take()), ["go", "", "Thinking 4s"]);
        // Reasoning that took under a second is a burst, not a section.
        attempt(&mut ui, reasoning([100, 900], [600, 900]));
        assert!(ui.take().is_empty(), "a burst of thinking says nothing");
        // Thinking between calls is part of their block, and folds with it.
        let mut reply = Message::text(Role::Assistant, String::new());
        reply
            .tool_calls
            .push(ToolCall::shell("one".into(), r#"{"command":"run"}"#.into()));
        say(&mut ui, reply);
        let result = ToolResult {
            exit_code: Some(0),
            elapsed_ms: Some(100),
            ..ToolResult::new(lh_core::conversation::Status::Exited)
        };
        say(
            &mut ui,
            Message::tool("one".into(), result, "exit 0".into()),
        );
        assert_eq!(texts(&ui.take()), ["$ run  0.1s"]);
        say(&mut ui, Message::text(Role::Assistant, "done".into()));
        assert_eq!(texts(&ui.take()), ["▸ 1 call · 0.1s · run", "", "done"]);
    }

    #[test]
    fn only_running_calls_have_an_animated_spinner() {
        let mut ui = state();
        ui.local.width = 60;
        ui.since = Some(ui.clock.moment());
        let since = ui.clock.moment();
        for (id, tool) in [("one", "shell"), ("two", "mcp"), ("three", "agent")] {
            ui.calls.push(Call {
                id: id.into(),
                command: "run".into(),
                input: None,
                output: None,
                view: false,
                tool,
                since,
                why: None,
            });
        }
        assert_eq!(
            texts(&ui.tail())[..3],
            // An agent turns as an agent does: a second set of frames.
            ["⢄ run  0s", "⢄ mcp run  0s", "⠋ agent run  0s"]
        );
        for width in 2..=24 {
            ui.local.width = width;
            for prefix in ["⢄ ", "$ "] {
                assert_eq!(
                    ui.call(&ui.calls[0], None, prefix).text(),
                    format!("{prefix}run")
                );
            }
        }
        ui.local.width = 60;
        ui.clock.advance(Duration::from_millis(125));
        assert_eq!(ui.tick(), Some((0, 1)));
        assert_eq!(
            texts(&ui.tail())[..3],
            ["⢂ run  0s", "⢂ mcp run  0s", "⠙ agent run  0s"]
        );
        let result = ToolResult {
            exit_code: Some(0),
            ..ToolResult::new(lh_core::conversation::Status::Exited)
        };
        say(
            &mut ui,
            Message::tool("one".into(), result, "exit 0".into()),
        );
        assert_eq!(texts(&ui.take()), ["$ run"]);
        assert_eq!(texts(&ui.tail())[..2], ["⢂ mcp run  0s", "⠙ agent run  0s"]);
        ui.unanswered();
        assert_eq!(
            texts(&ui.take()),
            [
                "$ mcp run  no result: it may have run",
                "$ agent run  no result: it may have run"
            ]
        );
    }

    #[test]
    fn call_lines_keep_tabs_wide_text_and_controls_safe_without_width_dependent_spacing() {
        let mut ui = state();
        let mut message = Message::text(Role::Assistant, String::new());
        message.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"true"}"#.into(),
        ));
        say(&mut ui, message);
        for text in ["a\tb", "a中b", "a\x1bb", "a\u{202e}b"] {
            ui.calls[0].command = text.into();
            for width in 2..=24 {
                ui.local.width = width;
                for prefix in ["⢄ ", "$ "] {
                    let line = ui.call(&ui.calls[0], None, prefix);
                    assert_eq!(line.text(), format!("{prefix}{}", safe(text)));
                    assert!(!line.text().contains(lh_core::text::moves));
                }
            }
        }
        ui.local.width = 60;
        ui.calls[0].command = "a\x1bb".into();
        assert_eq!(ui.call(&ui.calls[0], None, "⢄ ").text(), "⢄ a\\u{1b}b");
    }

    #[test]
    fn a_command_shows_its_first_line() {
        let mut ui = state();
        ui.local.width = 40;
        let mut message = Message::text(Role::Assistant, String::new());
        message.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"for w in top\ndo echo w\ndone"}"#.into(),
        ));
        say(&mut ui, message);
        let live = ui.tail();
        assert_eq!(
            texts(&live)[0],
            "⢄ for w in top …  0s",
            "a command shows its first line"
        );
        let result = ToolResult {
            exit_code: Some(0),
            artifact: Some("tool-1.bin".into()),
            ..ToolResult::new(lh_core::conversation::Status::Exited)
        };
        say(
            &mut ui,
            Message::tool("one".into(), result, "exit 0\n\nw\n".into()),
        );
        assert_eq!(texts(&ui.take()), ["$ for w in top …"]);
    }

    #[test]
    fn a_call_wider_than_the_terminal_wraps_instead_of_being_cut() {
        let mut ui = state();
        ui.local.width = 20;
        let mut message = Message::text(Role::Assistant, String::new());
        message.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"git commit -m 'fix the long thing'"}"#.into(),
        ));
        say(&mut ui, message);
        let live = ui.tail();
        assert_eq!(
            texts(&live)[..3],
            ["⢄ git commit -m", "'fix the long", "thing'  0s"],
            "live screen rows break between words, with no injected indentation"
        );
    }

    #[test]
    fn finished_tool_logs_are_single_lines_at_every_screen_width() {
        for width in [1, 2, 20, 40, 80] {
            for tool in ["shell", "mcp", "agent"] {
                let mut ui = state();
                ui.local.width = width;
                let call = Call {
                    id: "one".into(),
                    tool,
                    command: "Check phase-event transport compatibility and tool-output detection."
                        .into(),
                    input: None,
                    output: None,
                    view: false,
                    since: ui.clock.moment(),
                    why: None,
                };
                let result = ToolResult {
                    exit_code: Some(0),
                    elapsed_ms: Some(100),
                    ..ToolResult::new(lh_core::conversation::Status::Exited)
                };
                ui.result(&call, &Message::tool("one".into(), result, String::new()));
                let label = if tool == "shell" {
                    String::new()
                } else {
                    format!("{tool} ")
                };
                assert_eq!(
                    texts(&ui.take()),
                    [format!("$ {label}{}  0.1s", call.command)]
                );
                ui.calls.push(call);
                ui.unanswered();
                assert_eq!(
                    texts(&ui.take()),
                    [format!(
                        "$ {label}Check phase-event transport compatibility and tool-output detection.  no result: it may have run"
                    )]
                );
            }
        }
    }

    fn shell(command: &str) -> Request {
        Request::Shell(ShellCall {
            tool_call_id: "one".into(),
            command: command.into(),
            environment: environment(&["/bin/sh", "-c"]),
            timeout: 1,
            input: None,
            output: None,
            view: false,
        })
    }

    #[test]
    fn input_a_question_does_not_take_works_as_it_would_without_one() {
        let mut ui = state();
        let now = ui.clock.now();
        ui.ask(&shell("true"), None, WHY, now);
        let key = |code| Input::Key(Key::new(code));
        let ctrl_p = Input::Key(Key {
            control: true,
            ..Key::new(Code::Char('p'))
        });
        assert_eq!(ui.press(&ctrl_p, now), Action::None);
        assert!(
            ui.local.pick.is_some(),
            "the palette opens over the question"
        );
        assert_eq!(ui.press(&key(Code::Esc), now), Action::None);
        assert!(ui.local.pick.is_none(), "esc closes the list first");
        assert!(ui.asking(), "and leaves the question waiting");
        ui.local.scroll_max = 40;
        assert_eq!(ui.press(&key(Code::PageUp), now), Action::None);
        assert!(ui.local.scroll > 0, "page up scrolls the transcript");
        assert_eq!(ui.press(&key(Code::Esc), now), Action::Cancel);
    }

    #[test]
    fn a_tall_call_says_what_its_question_hides_and_v_shows_it() {
        let mut ui = state();
        let now = ui.clock.now();
        let command: Vec<String> = (0..30).map(|n| format!("echo {n}")).collect();
        ui.ask(&shell(&command.join("\n")), None, WHY, now);
        let rows = texts(&ui.core.approval(80, 5, None));
        assert_eq!(rows.len(), 5, "{rows:?}");
        assert!(
            rows[3].contains("more rows") && rows[3].ends_with("v shows the whole call"),
            "{rows:?}"
        );
        match ui.press(&Input::Key(Key::new(Code::Char('v'))), now) {
            Action::Page(text) => assert!(text.contains("echo 29"), "{text}"),
            other => panic!("v pages the call: {other:?}"),
        }
        assert!(ui.asking(), "paging answers nothing");
    }

    #[test]
    fn an_approval_key_counts_only_after_a_quiet_guard() {
        let mut ui = state();
        let start = ui.clock.now();
        let at = |ms| start + Duration::from_millis(ms);
        let key = |ch| Input::Key(Key::new(Code::Char(ch)));
        let call = Request::Shell(ShellCall {
            tool_call_id: "one".into(),
            command: "true".into(),
            environment: environment(&["/bin/sh", "-c"]),
            timeout: 1,
            input: None,
            output: None,
            view: false,
        });
        ui.ask(&call, None, WHY, at(0));
        let answer = |ui: &mut State, input: &Input, ms| match ui.answer(input, at(ms)) {
            Action::Answer {
                run: 0,
                id: 0,
                choice,
            } => Some(choice),
            Action::None => None,
            other => panic!("unexpected action: {other:?}"),
        };
        // Too soon: typing meant for the prompt does not answer.
        assert_eq!(answer(&mut ui, &key('y'), 399), None);
        // Each input restarts the guard, a paste too; a modifier never
        // answers, nor do other keys.
        assert_eq!(answer(&mut ui, &key('n'), 700), None);
        let paste = Input::Paste(Some("y".into()));
        assert_eq!(answer(&mut ui, &paste, 1100), None);
        assert_eq!(answer(&mut ui, &key('x'), 5000), None);
        let alt = Input::Key(Key {
            alt: true,
            ..Key::new(Code::Char('y'))
        });
        assert_eq!(answer(&mut ui, &alt, 9000), None);
        assert_eq!(answer(&mut ui, &key('y'), 9399), None);
        assert!(ui.asking());
        assert_eq!(answer(&mut ui, &key('n'), 9799), Some(Approval::Deny));
        assert!(!ui.asking(), "answered once");
        ui.ask(&call, None, WHY, at(0));
        assert!(matches!(
            ui.answer(&key('y'), at(400)),
            Action::Answer {
                choice: Approval::AllowOnce,
                ..
            }
        ));
        // Cancel and quit need no wait.
        let control = |ch| {
            Input::Key(Key {
                control: true,
                ..Key::new(Code::Char(ch))
            })
        };
        ui.ask(&call, None, WHY, at(0));
        let esc = Input::Key(Key::new(Code::Esc));
        assert!(matches!(ui.answer(&esc, at(1)), Action::Cancel));
        assert!(matches!(ui.answer(&control('c'), at(1)), Action::Cancel));
        assert!(matches!(ui.answer(&control('d'), at(1)), Action::Quit));
        // Pure display returns the original target; only the authority can
        // decide whether it remains answerable.
        assert!(matches!(
            ui.answer(&key('y'), at(400)),
            Action::Answer { run: 0, id: 0, .. }
        ));
    }

    /// A call whose command holds a secret, for the notification tests.
    fn secret_call() -> Request {
        Request::Shell(ShellCall {
            tool_call_id: "one".into(),
            command: "curl -H 'token: synthetic-secret'".into(),
            environment: environment(&["/bin/sh", "-c"]),
            timeout: 1,
            input: None,
            output: None,
            view: false,
        })
    }

    #[test]
    fn each_approval_notifies_once_and_never_names_the_command() {
        let call = secret_call();
        let asked = |(meta, host): (Meta, Host), times: usize| {
            let mut ui = State::new(meta, host, Clock::test(None));
            let mut written = Vec::new();
            for _ in 0..times {
                ui.ask(&call, None, WHY, Instant::now());
                written.push(ui.take_notification());
                ui.answered();
            }
            assert_eq!(ui.take_notification(), "", "written once");
            written
        };
        let meta = |name: Option<&str>, tmux| {
            (
                Meta {
                    notify: true,
                    id: "abcd1234".into(),
                    name: name.map(Into::into),
                    ..Meta::default()
                },
                Host {
                    tmux,
                    ..Host::default()
                },
            )
        };
        let osc = "\x1b]777;notify;lh;approval waiting (abcd1234)\x07";
        assert_eq!(asked(meta(None, false), 2), vec![format!("\x07{osc}"); 2]);
        // A named session is named; tmux passes the notification on only
        // wrapped, with each escape doubled.
        assert_eq!(
            asked(meta(Some("parser"), false), 1),
            ["\x07\x1b]777;notify;lh;approval waiting (parser)\x07"]
        );
        // A name cannot end the body early: no extra `;`, and ESC and BEL
        // come out as escapes, so the sequence has one BEL, its own.
        assert_eq!(
            asked(meta(Some("a;b\x1b\x07c"), false), 1),
            ["\x07\x1b]777;notify;lh;approval waiting (a,b\\u{1b}\\u{7}c)\x07"]
        );
        assert_eq!(
            asked(meta(None, true), 1),
            ["\x07\x1bPtmux;\x1b\x1b]777;notify;lh;approval waiting (abcd1234)\x07\x1b\\"]
        );
        let all = asked(meta(None, true), 1).concat() + &asked(meta(None, false), 1).concat();
        assert!(!all.contains("curl") && !all.contains("secret"));
        // Off: nothing at all, not even the bell.
        let off = (
            Meta {
                notify: false,
                ..meta(None, true).0
            },
            meta(None, true).1,
        );
        assert_eq!(asked(off, 2), ["", ""]);
    }

    #[test]
    fn the_end_of_a_turn_notifies_once_unless_an_approval_waits() {
        let meta = |name: Option<&str>, tmux, notify| {
            (
                Meta {
                    notify,
                    id: "abcd1234".into(),
                    name: name.map(Into::into),
                    ..Meta::default()
                },
                Host {
                    tmux,
                    ..Host::default()
                },
            )
        };
        let (portable, host) = meta(Some("parser"), false, true);
        let mut ui = State::new(portable, host, Clock::test(None));
        finish(&mut ui, Ok(Outcome::Completed), 1_000);
        assert_eq!(
            ui.take_notification(),
            "\x07\x1b]777;notify;lh;turn ended (parser)\x07"
        );
        assert_eq!(ui.take_notification(), "", "written once");
        // tmux passes the notification on only wrapped.
        let (portable, host) = meta(None, true, true);
        let mut ui = State::new(portable, host, Clock::test(None));
        finish(&mut ui, Err(Error::new("WorkerFailed")), 1_000);
        assert_eq!(
            ui.take_notification(),
            "\x07\x1bPtmux;\x1b\x1b]777;notify;lh;turn ended (abcd1234)\x07\x1b\\"
        );
        // An approval announced itself already: its turn ends without a
        // second notification, and one answer later the next end does ring.
        let (portable, host) = meta(Some("parser"), false, true);
        let mut ui = State::new(portable, host, Clock::test(None));
        ui.ask(&secret_call(), None, WHY, Instant::now());
        assert!(ui.take_notification().contains("approval waiting"));
        finish(&mut ui, Ok(Outcome::ApprovalRequired), 1_000);
        assert_eq!(ui.take_notification(), "");
        finish(&mut ui, Ok(Outcome::Completed), 1_000);
        assert!(ui.take_notification().contains("turn ended"));
        // Off: nothing at all, not even the bell.
        let (portable, host) = meta(Some("parser"), false, false);
        let mut ui = State::new(portable, host, Clock::test(None));
        finish(&mut ui, Ok(Outcome::Completed), 1_000);
        assert_eq!(ui.take_notification(), "");
    }

    #[test]
    fn a_long_approval_wraps_under_its_own_rows_and_keeps_its_text() {
        let mut ui = state();
        ui.local.width = 20;
        ui.ask(
            &Request::Shell(ShellCall {
                tool_call_id: "one".into(),
                // Plain text with a wide letter: kept as it is, never as
                // escape bytes; a newline starts a row that hangs under `? `.
                command: "echo \u{4e16}\u{754c}\nsecond line that is long".into(),
                environment: environment(&["/bin/sh", "-c"]),
                timeout: 1,
                input: None,
                output: None,
                view: false,
            }),
            None,
            WHY,
            Instant::now(),
        );
        let (live, _, _) = ui.input(40);
        let rows = texts(&live);
        let at = rows.iter().position(|row| row.starts_with("? ")).unwrap();
        // The command's rows: the newline's row hangs, and a row longer than
        // the width wraps, still hanging.
        assert_eq!(
            rows[at..at + 3],
            ["? echo \u{4e16}\u{754c}", "  second line that", "  is long"]
        );
        // Every row of the question, before the screen's height decides how
        // many the strip shows: nothing is lost but the width's breaks, and
        // the keys are the last row of it.
        let all = texts(&ui.question_rows(19, None));
        assert_eq!(all[0], "? echo \u{4e16}\u{754c}");
        assert!(all.last().unwrap().starts_with("y runs it once"));
        let rebuilt: String = all[..(all.len() - 1)]
            .iter()
            .map(|row| {
                row.strip_prefix("? ")
                    .or_else(|| row.strip_prefix("  "))
                    .unwrap_or(row)
            })
            .collect::<Vec<_>>()
            .join("");
        // The rows are the command's, but for the spaces the width broke at.
        let text = |text: &str| -> String { text.split_whitespace().collect() };
        assert!(text(&rebuilt).starts_with(&text("echo \u{4e16}\u{754c}second line that is long")));
        assert!(rebuilt.contains("timeout 1s"));
        assert!(rebuilt.ends_with("no shell rule matches: ask"));
    }

    #[test]
    fn approvals_queue_in_order_and_name_the_child_that_asks() {
        let start = Instant::now();
        let mut ui = state();
        let call = |command: &str| {
            Request::Shell(ShellCall {
                tool_call_id: "one".into(),
                command: command.into(),
                environment: environment(&["/bin/sh", "-c"]),
                timeout: 1,
                input: None,
                output: None,
                view: false,
            })
        };
        ui.ask(&call("first"), None, WHY, start);
        ui.ask(&call("second"), Some("w"), WHY, start);
        // The question and its details.
        let shown = |ui: &State| {
            let rows = texts(&ui.input(10).0);
            let at = rows.iter().position(|row| row.starts_with("? ")).unwrap();
            rows[at..at + 2].to_vec()
        };
        assert_eq!(shown(&ui)[0], "? first");
        let yes = Input::Key(Key::new(Code::Char('y')));
        let later = start + Duration::from_secs(1);
        assert!(matches!(
            ui.answer(&yes, later),
            Action::Answer {
                choice: Approval::AllowOnce,
                ..
            }
        ));
        // Present the next only after the authority call returns.
        ui.show(later);
        // The next waits its own guard, and says which child asks.
        assert_eq!(shown(&ui), ["? second", "  child w · timeout 1s"]);
        assert!(matches!(ui.answer(&yes, later), Action::None));
        let after = later + Duration::from_secs(1);
        assert!(matches!(
            ui.answer(&yes, after),
            Action::Answer {
                choice: Approval::AllowOnce,
                ..
            }
        ));
        assert!(!ui.asking());
    }

    #[test]
    fn output_is_escaped_and_approval_shows_exact_bytes() {
        let mut ui = state();
        ui.update(Event::Text {
            content: "a\x1b[2J\u{202e}b\tc\n".into(),
        });
        assert!(ui.take().is_empty(), "a text row waits for its next one");
        ui.flush();
        assert_eq!(texts(&ui.take()), ["a\\u{1b}[2J\\u{202e}b    c"]);
        ui.ask(
            &Request::Shell(ShellCall {
                tool_call_id: "one".into(),
                command: "echo \x1b[2J\u{200b}\n\t".into(),
                environment: environment(&["/bin/sh", "-c"]),
                timeout: 1,
                input: None,
                output: None,
                view: false,
            }),
            None,
            WHY,
            Instant::now(),
        );
        assert!(
            ui.take().is_empty(),
            "the question stays out of the transcript"
        );
        let (live, row, _) = ui.input(10);
        // The command keeps its own newlines, escapes only what must be,
        // and its later rows hang under the `? `.
        assert_eq!(
            texts(&live[..5]),
            [
                "? echo \\u{1b}[2J\u{200b}",
                "      ",
                "  timeout 1s",
                "  no shell rule matches: ask",
                "y runs it once · n declines · esc cancels the turn",
            ]
        );
        assert_eq!(row, 6, "the caret stays on the prompt");
        ui.answered();
        assert!(ui.take().is_empty());
        let (live, _, _) = ui.input(10);
        let rule = rule(&ui);
        assert_eq!(
            texts(&live[..2]),
            ["", rule.as_str()],
            "no hint while the turn runs"
        );
        // Too tall for half the terminal: the strip keeps its first row and
        // its keys, and the transcript is left as it was.
        ui.answered();
        ui.local.height = 6;
        ui.ask(
            &Request::Shell(ShellCall {
                tool_call_id: "two".into(),
                command: "cat".into(),
                environment: environment(&["ssh", "-T", "box 1"]),
                timeout: 1,
                input: Some(lh_host::executor::Input {
                    name: "list".into(),
                    bytes: 4,
                    file: std::sync::Arc::new(std::fs::File::open("/dev/null").unwrap()),
                }),
                output: None,
                view: false,
            }),
            None,
            WHY,
            Instant::now(),
        );
        assert!(
            ui.take().is_empty(),
            "a question never joins the transcript"
        );
        let (live, row, _) = ui.input(6);
        let shown = texts(&live);
        // The command, then the keys: the details between them are what a
        // screen this short gives up, and the command's row says so.
        assert!(shown[0].starts_with("? cat"), "{shown:?}");
        assert!(
            shown[0].ends_with("2 more rows · v shows the whole call"),
            "{shown:?}"
        );
        assert_eq!(
            shown[1], "y runs it once · n declines · esc cancels the turn",
            "{shown:?}"
        );
        assert_eq!(live[row].text(), "", "and the prompt keeps its row");
    }

    #[test]
    fn the_banner_is_the_first_rows_of_the_log() {
        // A screen with room opens on the logo, three rows tall, with the
        // program, the session and its launcher on the rows beside it.
        let mut ui = state();
        ui.meta.name = Some("parser".into());
        ui.meta.id = "k7m2x9qd".into();
        replay(&mut ui, &[Message::text(Role::User, "go".into())]);
        assert_eq!(
            texts(&ui.local.head),
            [
                "",
                "      \u{2584}\u{2588}    \u{2584}\u{2588}  lever harness v0.0.0",
                "    \u{2584}\u{2588}\u{2588}\u{2588}  \u{2584}\u{2588}\u{2588}\u{2588}  session parser \u{b7} k7m2x9qd",
                "  \u{2584}\u{2588}\u{2588}\u{2588}\u{2588}\u{2588}\u{2584}\u{2588}\u{2588}\u{2588}\u{2588}\u{2588}  environment bash -c",
                "",
            ]
        );
        assert_eq!(texts(&ui.take()), ["go"]);
        // An unnamed session shows its id alone, and the transcript's first
        // row is flush under the blank row the head carries.
        let mut ui = state();
        ui.meta.id = "k7m2x9qd".into();
        replay(&mut ui, &[]);
        assert_eq!(
            texts(&ui.local.head)[2],
            "    \u{2584}\u{2588}\u{2588}\u{2588}  \u{2584}\u{2588}\u{2588}\u{2588}  session k7m2x9qd"
        );
        ui.user("again");
        assert_eq!(texts(&ui.take()), ["again"], "one blank row, not two");
    }
    #[test]
    fn a_small_screen_keeps_the_banner_on_one_row() {
        // The facts are the same; the name's glyphs are the logo, and one
        // row holds the program, the session and its launcher.
        let mut ui = state();
        ui.meta.name = Some("parser".into());
        ui.meta.id = "k7m2x9qd".into();
        // The name and launcher need 43 cells with the logo, the gap and the
        // two cells at each side; 42 keeps them on one row at the left edge.
        ui.local.width = 42;
        replay(&mut ui, &[]);
        assert_eq!(
            texts(&ui.local.head),
            [
                format!(
                    "{} \u{b7} parser \u{b7} k7m2x9qd \u{b7} environment bash -c",
                    lh_host::NAME
                ),
                String::new(),
            ]
        );
        // A screen too short shows it too, however wide it is.
        ui.local.width = 80;
        ui.local.height = 11;
        ui.banner();
        assert_eq!(
            texts(&ui.local.head),
            [
                format!(
                    "{} \u{b7} parser \u{b7} k7m2x9qd \u{b7} environment bash -c",
                    lh_host::NAME
                ),
                String::new(),
            ]
        );
    }

    /// Each row the frame draws fits the width it is drawn at, at the widths
    /// a terminal is used at: the rules are never shorter than what they
    /// carry, and no row runs past the edge.
    #[test]
    fn every_row_fits_the_width_it_is_drawn_at() {
        use lh_core::usage::Usage;
        let long = "a prompt long enough to wrap several times at forty columns, \
                    ending in one word that is far too long for any of them: \
                    supercalifragilisticexpialidocious-supercalifragilisticexpialidocious";
        for width in [40, 80, 120] {
            let mut ui = state();
            ui.local.width = width;
            ui.local.height = 24;
            ui.meta.name = Some("a session name long enough to ask for the badge's room".into());
            ui.meta.http = true;
            ui.meta.compact_at = Some(200_000);
            ui.message = "a status message that runs on, because an error's does".into();
            ui.usage.last = Some(Usage {
                prompt_tokens: 120_000,
                completion_tokens: 3_000,
                cached_tokens: None,
                cache_write_tokens: None,
                cache_write_1h_tokens: None,
                reasoning_tokens: None,
                cost_usd: None,
            });
            ui.agents = vec![child(
                "explore-the-repository-for-the-flag-never-read",
                true,
            )];
            ui.local.scroll = 3;
            ui.prompt.text = long.into();
            ui.prompt.cursor = long.len();
            ui.user(long);
            ui.note("a note that is also long enough to need more than forty columns of room");
            ui.begin();
            ui.stream(Style::Plain, long);
            ui.stream(
                Style::Plain,
                "\n\n- a list row that runs on and on and on and on\n",
            );
            let fit = |rows: &[Line], what: &str| {
                for row in rows {
                    let text = row.text();
                    assert!(
                        columns(&text) <= width,
                        "{what} row {:?} is {} cells at {width}",
                        text,
                        columns(&text)
                    );
                }
            };
            fit(&ui.local.head, "head");
            fit(&ui.tail(), "tail");
            // A row stops one cell short of the edge, so the terminal never
            // wraps one by itself; a rule reaches exactly that far.
            assert_eq!(columns(&ui.top_rule().text()), ui.local.limit(), "top rule");
            assert_eq!(
                columns(&ui.bottom_rule().text()),
                ui.local.limit(),
                "bottom rule"
            );
            let (rows, row, column) = ui.input(24);
            fit(&rows, "input");
            assert!(row < rows.len(), "the cursor's row is drawn");
            assert!(column < width, "the cursor is inside the frame");
            // The picker takes the same width, whatever it lists.
            let mut listed = state();
            listed.local.width = width;
            listed.local.height = 24;
            press(&mut listed, "/");
            let (rows, _, _) = listed.input(24);
            fit(&rows, "picker");
        }
    }

    #[test]
    fn live_area_fits_the_terminal_and_status_reports_usage() {
        let mut ui = state();
        ui.local.width = 20;
        ui.prompt.set("line\n".repeat(30));
        let (live, row, column) = ui.input(8);
        assert_eq!(live.len(), 8, "the cap, the rules, and the status line");
        assert_eq!((row, column), (5, 0), "the cursor's row is inside the cap");
        assert!(live.iter().all(|line| columns(&line.text()) < 20));
        ui.meta.compact_at = Some(10_000);
        ui.usage.add(
            Some(Usage {
                prompt_tokens: 1000,
                completion_tokens: 100,
                cached_tokens: None,
                cache_write_tokens: None,
                cache_write_1h_tokens: None,
                reasoning_tokens: None,
                cost_usd: None,
            }),
            Some(0.0012),
        );
        assert_eq!(ui.status(80).text(), "fast · 1.1k/10k ctx · $0.002");
        // The name leaves the status line for the end of the bottom rule.
        ui.meta.name = Some("parser".into());
        assert_eq!(ui.status(80).text(), "fast · 1.1k/10k ctx · $0.002");
        let bottom = ui.bottom_rule().text();
        assert!(bottom.contains(" parser "), "{bottom}");
        assert!(
            bottom.ends_with("───") && bottom.starts_with('─'),
            "{bottom}"
        );
        assert_eq!(ui.status(9).text(), "1.1k/10k ", "no name on the line");
        ui.meta.name = None;
        ui.meta.head = "work high".into();
        ui.activity = Some("working");
        ui.meta.http = true;
        assert_eq!(
            ui.status(41).text(),
            "1.1k/10k ctx · $0.002 · HTTP allowed",
            "a narrow line drops the cost before the facts"
        );
        let status = ui.status(30);
        assert_eq!(status.text(), "1.1k/10k ctx · HTTP allowed");
        assert_eq!(status.0[1], (Style::Secondary, " · ".into()));
        assert_eq!(status.0[2], (Style::Accent, "HTTP allowed".into()));
        assert_eq!(ui.status(4).text(), "HTTP");

        ui.local.width = 80;
        ui.user("hi");
        let rate = |tokens, ms, measured| Rate {
            tokens,
            ms,
            measured,
        };
        let usage = |prompt_tokens, completion_tokens| Usage {
            prompt_tokens,
            completion_tokens,
            cached_tokens: None,
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
            reasoning_tokens: None,
            cost_usd: None,
        };
        begin(&mut ui);
        // One decode rate measured over the stream, one the server's own.
        attempt(
            &mut ui,
            Attempt {
                usage: Some(usage(850, 5)),
                cost_usd_estimate: Some(0.00085),
                output_ms: Some([0, 1000]),
                timings: Some(Speed {
                    encode: Some(rate(800, 1000, false)),
                    decode: None,
                }),
                ..Attempt::default()
            },
        );
        attempt(
            &mut ui,
            Attempt {
                usage: Some(usage(0, 2495)),
                cost_usd_estimate: Some(0.005),
                timings: Some(Speed {
                    encode: None,
                    decode: Some(rate(4, 500, false)),
                }),
                ..Attempt::default()
            },
        );
        say(&mut ui, Message::text(Role::Assistant, "ok".into()));
        finish(&mut ui, Ok(Outcome::Completed), 3240);
        // No reply reported a cache read, so the part is left out entirely.
        let end = "3.2s · 850 in, 2.5k out · 800/s enc, ~5.3/s dec · $0.01";
        assert_eq!(texts(&ui.take()), ["hi", "", "ok", end]);
        // Only turns are set apart.
        ui.user("again");
        begin(&mut ui);
        finish(&mut ui, Err(Error::new("Timeout")), 75_000);
        let end = "failed: Timeout · 1m15s";
        assert_eq!(texts(&ui.take()), ["", "again", end]);
        // A reply's outer blank lines go; runs of them inside become one.
        ui.update(Event::Text {
            content: "\n\na\n\n\n\nb\n\n".into(),
        });
        // It reported no usage: context and cost are unknown.
        attempt(&mut ui, Attempt::default());
        say(&mut ui, Message::text(Role::Assistant, String::new()));
        assert_eq!(texts(&ui.take()), ["a", "", "b"]);
        ui.activity = Some("working");
        ui.since = Some(ui.clock.moment());
        ui.update(Event::Requested);
        // A turn runs: the top rule's phase is the only hint, and the line
        // holds no key of its own.
        assert_eq!(ui.status(80).text(), "work high · HTTP allowed");
        ui.clock.advance(Duration::from_secs(75));
        ui.prompt.set(String::new());
        assert!(
            ui.tail().is_empty(),
            "the phase is the top rule's, not a row"
        );
        assert!(ui.top_rule().text().contains("⡠ requested 1m15s"));
        let (below, _, _) = ui.input(10);
        assert_eq!(below[2].text(), "", "the busy prompt is blank");
    }

    #[test]
    fn a_reported_cache_read_shows_in_the_end_of_turn_line() {
        let mut ui = state();
        let usage = Usage {
            prompt_tokens: 1000,
            completion_tokens: 100,
            cached_tokens: Some(700),
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
            reasoning_tokens: None,
            cost_usd: None,
        };
        let usage = Some(usage);
        attempt(
            &mut ui,
            Attempt {
                usage,
                ..Attempt::default()
            },
        );
        say(&mut ui, Message::text(Role::Assistant, "ok".into()));
        finish(&mut ui, Ok(Outcome::Completed), 1200);
        assert_eq!(
            texts(&ui.take()),
            ["ok", "1.2s · 1k in, 100 out, 70% cached"],
            "the cached part sits with the prompt it breaks down"
        );
    }

    #[test]
    fn alt_up_and_alt_down_scroll_the_prompt_and_keep_the_cursor() {
        let mut ui = state();
        ui.local.width = 20;
        ui.prompt.set("one\ntwo\nthree\nfour\nfive\nsix".into());
        // The prompt holds more rows than the three it is given: the window
        // follows the cursor, which sits at the end.
        let at = ui.prompt.text.len();
        let (rows, _, _, above, total) = ui.core.prompt_rows(ui.local.limit(), 3);
        assert_eq!(texts(&rows), ["four", "five", "six"]);
        assert_eq!((above, total), (3, 6));
        // Alt-Up walks it back a row at a time, and the cursor stays put.
        ui.key(Key {
            alt: true,
            ..Key::new(Code::Up)
        });
        let (rows, _, _, above, _) = ui.core.prompt_rows(ui.local.limit(), 3);
        assert_eq!(texts(&rows), ["three", "four", "five"]);
        assert_eq!(above, 2);
        assert_eq!(ui.prompt.cursor, at, "the cursor stays");
        // Alt-Down comes back, and never past the rows that fit.
        for _ in 0..8 {
            ui.key(Key {
                alt: true,
                ..Key::new(Code::Down)
            });
        }
        let (rows, _, _, above, _) = ui.core.prompt_rows(ui.local.limit(), 3);
        assert_eq!(texts(&rows), ["four", "five", "six"]);
        assert_eq!(above, 3);
    }

    #[test]
    fn ctrl_p_opens_the_commands_over_the_typed_text() {
        let mut ui = state();
        ui.prompt.set("look at this session".into());
        assert_eq!(control(&mut ui, 'p'), Action::None);
        // The text stays, and every command is listed: what is typed after
        // the key is what filters it, and nothing is typed yet.
        assert_eq!(ui.prompt.text, "look at this session");
        let rows = ui.listed().unwrap();
        // The count closes the list and says every command matches, and the
        // rows above it hold the ones its window fits.
        assert_eq!(
            rows.last().unwrap(),
            &format!("{}/{}", entries().count(), entries().count())
        );
        assert!(
            rows.iter().any(|row| row.contains("session [TEXT]")),
            "{rows:?}"
        );
    }

    #[test]
    fn tab_on_the_palette_fills_the_prompt_and_enter_runs_the_command() {
        let mut ui = state();
        ui.prompt.set("look at ".into());
        control(&mut ui, 'p');
        // Typing after the key filters the list.
        ui.key(Key::new(Code::Char('h')));
        let rows = ui.listed().unwrap();
        assert!(rows.iter().any(|row| row.contains("help")), "{rows:?}");
        // Tab fills the prompt where the cursor is and runs nothing: the
        // words are the user's to change before they run.
        assert_eq!(ui.key(Key::new(Code::Tab)), Action::None);
        assert_eq!(ui.prompt.text, "look at /help");
        assert!(ui.local.pick.is_none());
        // Enter runs the command it names; the letters that filtered the
        // list leave with it.
        ui.prompt.set("look at ".into());
        control(&mut ui, 'p');
        ui.key(Key::new(Code::Char('h')));
        assert_eq!(
            ui.key(Key::new(Code::Enter)),
            Action::Run(Command {
                name: "help",
                arg: None
            })
        );
        assert_eq!(
            ui.prompt.text, "look at ",
            "the draft is as it was before the palette opened"
        );
    }

    #[test]
    fn an_alias_runs_the_command_it_names_and_shows_in_the_palette() {
        let aliases = || {
            lh_core::command::Aliases::new(&std::collections::BTreeMap::from([(
                "s".to_owned(),
                "session".to_owned(),
            )]))
            .unwrap()
        };
        // Typed, an alias runs the command it stands for.
        let mut ui = state();
        ui.core.aliases = aliases();
        ui.prompt.set("/s plan".into());
        assert_eq!(
            ui.key(Key::new(Code::Enter)),
            Action::Run(Command {
                name: "session",
                arg: Some("plan".into())
            })
        );
        // The list names it, and says which command it runs.
        let mut ui = state();
        ui.core.aliases = aliases();
        ui.key(Key::new(Code::Char('/')));
        ui.key(Key::new(Code::Char('s')));
        let rows = ui.listed().unwrap();
        assert!(
            rows.iter()
                .any(|row| row.contains("s [TEXT]") && row.contains("/session:")),
            "{rows:?}"
        );
        // Tab completes the alias, and gives it the space its argument takes.
        let mut ui = state();
        ui.core.aliases = aliases();
        ui.prompt.set("/s".into());
        assert_eq!(ui.key(Key::new(Code::Tab)), Action::None);
        assert_eq!(ui.prompt.text, "/s ");
    }

    #[test]
    fn ctrl_p_still_steps_a_list_that_is_open() {
        let mut ui = state();
        ui.prompt.set("/".into());
        ui.key(Key::new(Code::Char('n')));
        assert!(ui.local.pick.is_some(), "typing the slash opens the list");
        let chosen = |ui: &State| {
            (ui.listed().unwrap().iter())
                .position(|row| row.starts_with("\u{203a} "))
                .unwrap()
        };
        control(&mut ui, 'n');
        control(&mut ui, 'n');
        let low = chosen(&ui);
        // ctrl+p moves the choice up while a list is open, and does not
        // replace that list with the palette.
        assert_eq!(control(&mut ui, 'p'), Action::None);
        assert!(chosen(&ui) < low, "ctrl+p steps the list up");
        assert_eq!(ui.local.pick.as_ref().unwrap().kind, Kind::Command);
    }

    #[test]
    fn help_shows_the_keys_and_the_commands_in_two_columns() {
        let mut ui = state();
        ui.local.width = 100;
        ui.help();
        let rows = texts(&ui.take());
        // A heading, then the name and what it does on one row each.
        assert_eq!(rows[0], "keys");
        assert!(rows.contains(&"commands".to_string()));
        assert!(
            rows.iter()
                .any(|row| row.starts_with("enter ") && row.ends_with("queue for its next pause")),
            "{rows:?}"
        );
        assert!(
            rows.iter()
                .any(|row| row.starts_with("/remove ") && row.ends_with("their files stay")),
            "{rows:?}"
        );
        assert!(rows.iter().all(|row| columns(row) < 100), "{rows:?}");
        // A narrow screen puts what a key does under it, losing nothing.
        ui.local.width = 24;
        ui.help();
        let narrow = texts(&ui.take());
        assert!(narrow.iter().any(|row| row == "/remove"), "{narrow:?}");
        assert!(
            narrow
                .iter()
                .any(|row| row.starts_with("  hide this session")),
            "{narrow:?}"
        );
        let joined = (narrow.join(" ").split_whitespace())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            joined.contains("and its child sessions, then start a new one; their files stay"),
            "{narrow:?}"
        );
    }

    #[test]
    fn a_switch_clears_the_old_views_status_and_list() {
        let mut ui = state();
        ui.message = "FileNotFound".into();
        ui.compacting = true;
        ui.local.pick = Some(Pick::new(Kind::Command, "/he", items(&["/help"], ""), "he"));
        ui.local.confirm(
            "run it?".into(),
            parse("help", &lh_core::command::Aliases::default()).unwrap(),
        );
        ui.prompt.remember("a prompt of the old session");
        ui.prompt.set("a draft".into());
        ui.select();
        // Nothing of the old session's view: its error, its compaction, its
        // list, and its question.
        assert_eq!(ui.message, "");
        assert!(!ui.compacting);
        assert!(ui.local.pick.is_none());
        assert!(ui.local.confirm.is_none());
        // The draft stays, and the old session's prompt is not history here.
        assert_eq!(ui.prompt.text, "a draft");
        ui.key(Key::new(Code::Up));
        assert_eq!(ui.prompt.text, "a draft");
    }

    #[test]
    fn a_turn_another_view_runs_shows_as_running_until_it_ends() {
        let mut ui = state();
        ui.local.width = 60;
        // A followed `Started` with no `Done` is a turn another view runs,
        // timed from the clock the record carries.
        let started = |at_ms| Event::Record(Record::Started { at_ms });
        let done = || Event::Record(Record::done(&Ok(Outcome::Completed), 1000));
        ui.followed(started(ui.clock.wall_ms()));
        assert_eq!(ui.activity, Some("working"));
        assert!(ui.following);
        ui.clock.advance(Duration::from_secs(75));
        // The turn shows as work in the top rule, timed from its own record:
        // this view never saw the request it made.
        assert_eq!(ui.phase().unwrap(), "⡠ working 1m15s");
        ui.update(Event::Requested);
        assert_eq!(ui.phase().unwrap(), "⡠ requested 1m15s");
        // A record that does not end it leaves it running.
        say(&mut ui, Message::text(Role::Assistant, "hi".into()));
        assert!(ui.following);
        // Its own `Done` ends it, and so does a writer that died.
        ui.followed(done());
        assert_eq!(ui.activity, None);
        assert!(!ui.following);
        ui.followed(started(ui.clock.wall_ms()));
        assert!(ui.following);
        ui.unfollowed();
        assert_eq!(ui.activity, None);
        // A turn that ends in the same read never shows as running.
        ui.followed(started(ui.clock.wall_ms()));
        ui.followed(done());
        assert_eq!(ui.activity, None);
        assert!(!ui.following);
        // A log that ends in a `Started` shows it as running here too.
        let mut history = History::default();
        history.tail = [Record::Started {
            at_ms: ui.clock.wall_ms(),
        }]
        .into();
        ui.replay(&history);
        assert!(ui.following);
        assert_eq!(ui.activity, Some("working"));
        // A log that does not ends whatever was running.
        ui.replay(&History::default());
        assert!(!ui.following);
    }

    #[test]
    fn durations_cut_to_their_unit() {
        let at = |ms| Duration::from_millis(ms);
        assert_eq!(duration(at(59_960), true), "59.9s");
        assert_eq!(duration(at(59_960), false), "59s");
        assert_eq!(duration(at(75_000), true), "1m15s");
        assert_eq!(duration(at(3_725_000), false), "1h02m05s");
    }

    #[test]
    fn a_dropped_reply_says_so_and_its_retry_shows_whole() {
        let mut ui = state();
        ui.local.width = 40;
        ui.update(Event::Text {
            content: "half\n".into(),
        });
        ui.update(Event::Dropped);
        ui.update(Event::Text {
            content: "whole\n".into(),
        });
        say(&mut ui, Message::text(Role::Assistant, "whole".into()));
        assert_eq!(
            texts(&ui.take()),
            ["half", "dropped: the retry starts over", "whole"]
        );
    }
    #[test]
    fn thinking_left_out_is_noted_once_per_change() {
        let mut ui = state();
        for (unsent, live) in [(0, true), (1, true), (1, true), (2, false), (3, true)] {
            let attempt = Attempt {
                unsent_thinking: unsent,
                ..Attempt::default()
            };
            let body_sha256 = "0123456789abcdef".into();
            let record = Record::Attempt(Attempt {
                attempt: 1,
                http_status: 200,
                body_sha256,
                ..attempt
            });
            // A replayed record sets the count without a note.
            ui.replaying = !live;
            ui.update(Event::Record(record));
            ui.replaying = false;
        }
        let notes: Vec<_> = (texts(&ui.take()).into_iter())
            .filter(|line| line.starts_with("thinking"))
            .collect();
        assert_eq!(
            notes,
            [
                "thinking from 1 reply is no longer sent",
                "thinking from 3 replies is no longer sent",
            ]
        );
    }
    #[test]
    fn a_compaction_is_a_turn_with_its_own_activity() {
        let mut ui = state();
        ui.user("hi");
        ui.take();
        ui.begin();
        ui.update(Event::Compacting);
        ui.update(Event::Text {
            content: "summary\n".into(),
        });
        assert_eq!(ui.activity, Some("compacting"), "text keeps the activity");
        ui.update(Event::Compacted {
            removed: 1,
            failure: Default::default(),
        });
        assert_eq!(ui.activity, Some("working"));
        assert_eq!(
            texts(&ui.take()),
            ["", COMPACTING, "summary", "compacted: 1 message removed"]
        );
    }

    #[test]
    fn failed_compaction_ends_activity_without_promising_rollback() {
        let mut ui = state();
        ui.begin();
        ui.update(Event::Compacting);
        ui.update(Event::Compacted {
            removed: 0,
            failure: crate::record::Failure {
                error: Some("IoError".into()),
                detail: Some("File too large".into()),
                at: None,
            },
        });
        assert!(!ui.compacting);
        assert_eq!(ui.activity, Some("working"));
        let rows = texts(&ui.take());
        assert!(rows.iter().any(|row| row == "compaction failed: IoError"));
        assert!(rows.iter().any(|row| row == "File too large"));
        assert!(!rows.iter().any(|row| row.contains("nothing changed")));
    }

    #[test]
    fn the_top_rule_counts_the_prompt_rows_out_of_sight() {
        let mut ui = state();
        ui.local.width = 60;
        ui.prompt.set("a\nb\nc\nd\ne\nf\ng\nh".into());
        let (rows, _, _) = ui.input(10);
        let rule = rows[1].text();
        assert_eq!(columns(&rule), ui.local.limit());
        assert!(
            rule.contains("─ \u{2191} 3 more ─"),
            "three rows above: {rule}"
        );
        assert!(rule.ends_with('─'), "the rule still ends the row: {rule}");
        // No prompt row stands for another: only text and the cursor's row.
        assert!(
            rows[2..5]
                .iter()
                .all(|row| !row.text().contains('\u{2191}'))
        );
        // A phase keeps a rule cell between it and the counts.
        ui.activity = Some("working");
        ui.since = Some(ui.clock.moment());
        ui.update(Event::Requested);
        let (rows, _, _) = ui.input(10);
        let rule = rows[1].text();
        let phase = ui.phase().expect("the turn's phase");
        assert!(
            rule.contains(&format!("─── {phase} ─")),
            "a rule cell stands between the phase and the count: {rule:?}"
        );
        assert!(rule.contains("↑ 3"), "{rule}");
    }

    #[test]
    fn a_count_keeps_the_middle_and_gives_up_its_word_on_a_tight_row() {
        /// The two rules of a frame whose prompt hides rows above and under
        /// the cursor, with the counts on them.
        fn counts(ui: &mut State) -> (String, String) {
            ui.activity = Some("working");
            ui.since = Some(ui.clock.moment());
            ui.update(Event::Requested);
            ui.prompt
                .set((1..=12).map(|n| format!("line {n}\n")).collect());
            // A cursor in the middle of the prompt hides rows on both sides.
            ui.prompt.cursor = ui.prompt.text.len() / 2;
            let rows = texts(&ui.input(9).0);
            let find = |glyph: char| {
                rows.iter()
                    .find(|row| row.contains(glyph))
                    .cloned()
                    .unwrap_or_else(|| panic!("no count {glyph}: {rows:?}"))
            };
            (find('\u{2191}'), find('\u{2193}'))
        }
        let glyph = |row: &str, glyph: char| row.chars().position(|cell| cell == glyph);
        // A roomy row: the word stays, and both counts stand on the middle.
        let mut ui = state();
        ui.local.width = 80;
        ui.meta.name = Some("parser".into());
        let (above, below) = counts(&mut ui);
        assert!(above.contains("\u{2191} 3 more"), "{above:?}");
        let (x, y) = (
            glyph(&above, '\u{2191}').unwrap(),
            glyph(&below, '\u{2193}').unwrap(),
        );
        assert_eq!(x, y, "one column: {above:?} {below:?}");
        // The glyph is one cell into ` ↑ N more `, whose middle is the row's.
        assert_eq!(x - 1 + 5, ui.local.limit() / 2, "on the middle: {above:?}");
        // A name that needs the cells the word would take: both counts drop
        // it, give the name every one of its cells, and stay in one column.
        let mut ui = state();
        ui.local.width = 60;
        ui.meta.name = Some("interface-vs8keh-abc".into());
        let (above, below) = counts(&mut ui);
        assert!(!above.contains("more"), "{above:?}");
        assert!(!below.contains("more"), "{below:?}");
        assert!(below.contains("interface-vs8keh-abc"), "{below:?}");
        assert_eq!(
            glyph(&above, '\u{2191}'),
            glyph(&below, '\u{2193}'),
            "one column: {above:?} {below:?}"
        );
    }

    #[test]
    fn a_press_on_a_row_with_no_target_holds_what_the_drag_crosses() {
        let mut ui = state();
        ui.local.width = 40;
        ui.local.height = 10;
        ui.update(Event::Text {
            content: (0..4).map(|n| format!("row {n}\n")).collect(),
        });
        ui.take();
        // Nothing on a transcript row acts, so a drag there is the reader's;
        // the session's name does act, so a drag there is not.
        assert_eq!(ui.hit(2, 0, ui.local.height), None);
        // `at` gives the row first, then the column.
        let (row, column) = at(&ui, Click::Session);
        assert_eq!(
            ui.hit(column, row, ui.local.height),
            Some(Click::Session),
            "the name acts"
        );
        let press = Mouse {
            code: Code::Click,
            column: 0,
            row: 0,
        };
        let drag = Mouse {
            code: Code::Drag,
            column: 6,
            row: 2,
        };
        let release = Mouse {
            code: Code::Release,
            column: 6,
            row: 2,
        };
        // A drag and a release act on no row of the frame.
        assert_eq!(ui.mouse(&drag, ui.clock.now()), None);
        assert_eq!(ui.mouse(&release, ui.clock.now()), None);
        assert!(ui.local.selection.is_none(), "a drag alone holds nothing");
        ui.local.hold(&press);
        ui.local.drag(&drag);
        assert_eq!(
            ui.local.selection,
            Some(Selection {
                start: (0, 0),
                end: (2, 6)
            })
        );
        // A release ends it, and the frame draws none of it again.
        assert_eq!(ui.mouse(&release, ui.clock.now()), None);
        let taken = ui.local.released();
        assert_eq!(
            taken,
            Some(Selection {
                start: (0, 0),
                end: (2, 6)
            })
        );
        assert!(ui.local.selection.is_none());
        assert_eq!(ui.local.released(), None, "the release is taken once");
    }

    #[test]
    fn a_count_moves_the_cursor_in_the_prompt_and_never_the_transcript() {
        let mut ui = state();
        ui.local.width = 60;
        ui.local.height = 10;
        ui.prompt
            .set((1..=12).map(|n| format!("line {n}\n")).collect::<String>());
        // The transcript is scrolled back, which the counts must leave alone.
        ui.local.scroll = 2;
        ui.local.scroll_max = 2;
        // The cursor at the end hides the rows above it: the top count is the
        // prompt's start.
        let top = at(&ui, Click::Jump(true));
        assert_eq!(click(&mut ui, top), None);
        assert_eq!(ui.prompt.cursor, 0, "the top count leaps to the start");
        assert_eq!(ui.local.scroll, 2, "the transcript stays where it was");
        // And the bottom count is the prompt's end.
        let bottom = at(&ui, Click::Jump(false));
        assert_eq!(click(&mut ui, bottom), None);
        assert_eq!(
            ui.prompt.cursor,
            ui.prompt.text.len(),
            "the bottom count leaps to the end"
        );
        assert_eq!(ui.local.scroll, 2, "the transcript stays where it was");
    }

    #[test]
    fn the_empty_prompt_shows_no_placeholder() {
        let mut ui = state();
        let (live, row, column) = ui.input(10);
        assert_eq!(live[2].text(), "", "an empty prompt is blank");
        assert_eq!((row, column), (2, 0));
        press(&mut ui, "hi");
        let (live, _, _) = ui.input(10);
        assert_eq!(live[2].text(), "hi");
        press(&mut ui, "\x08\x08");
        let (live, _, _) = ui.input(10);
        assert_eq!(live[2].text(), "", "erasing brings the blank prompt back");
        press(&mut ui, "hi\r");
        let (live, _, _) = ui.input(10);
        assert_eq!(live[2].text(), "", "a sent prompt is blank again");
        ui.note("a note");
        assert_eq!(texts(&ui.take()), ["a note"]);
        let (live, _, _) = ui.input(10);
        let rule = rule(&ui);
        // The bottom rule sets the status off from the input, and carries the
        // session's name.
        let bottom = texts(&live)[3].clone();
        assert!(
            bottom.ends_with("───") && bottom.starts_with('─'),
            "{bottom}"
        );
        assert_eq!(texts(&live)[..4], ["", rule.as_str(), "", bottom.as_str()]);
        assert!(texts(&live)[4].starts_with("fast"), "{}", texts(&live)[4]);
    }

    #[test]
    fn a_newline_row_has_no_indent() {
        let mut ui = state();
        ui.prompt.set("ab\ncd".into());
        let (live, row, column) = ui.input(10);
        assert_eq!(
            (live[2].text().as_str(), live[3].text().as_str()),
            ("ab", "cd")
        );
        assert_eq!((row, column), (3, 2), "the cursor is on the unindented row");
        ui.user("ab\ncd");
        assert_eq!(
            texts(&ui.take()),
            ["ab", "cd"],
            "the sent rows match the live rows"
        );
    }

    #[test]
    fn rewind_returns_the_prompt_and_keeps_the_draft() {
        let mut ui = state();
        press(&mut ui, "draft");
        ui.rewound(2, "earlier".into());
        assert_eq!(ui.prompt.text, "earlier");
        assert_eq!(
            texts(&ui.take()),
            ["rewound 2 prompts; the model no longer sees them"]
        );
        ui.key(Key::new(Code::Up));
        assert_eq!(ui.prompt.text, "draft");
    }

    #[test]
    fn replay_shows_every_message_and_fills_history() {
        let mut ui = state();
        let mut messages = vec![Message::text(Role::System, "sys".into())];
        for n in 0..100 {
            messages.push(Message::text(Role::User, format!("q{n}")));
            messages.push(Message::text(Role::Assistant, format!("a{n}")));
        }
        replay(&mut ui, &messages);
        let lines = ui.take();
        assert_eq!(lines[0].text(), "q0");
        assert_eq!(lines.last().unwrap().text(), "a99");
        assert!(!lines.iter().any(|line| line.text().contains("not shown")));
        let up = Key::new(Code::Up);
        ui.key(up);
        assert_eq!(ui.prompt.text, "q99");
        for _ in 0..100 {
            ui.key(up);
        }
        assert_eq!(ui.prompt.text, "q0");
    }

    #[test]
    fn replay_replaces_what_the_screen_showed_and_asks_for_a_repaint() {
        let mut ui = state();
        let mut messages = vec![Message::text(Role::System, "sys".into())];
        for n in 0..3 {
            messages.push(Message::text(Role::User, format!("q{n}")));
            messages.push(Message::text(Role::Assistant, format!("a{n}")));
        }
        replay(&mut ui, &messages);
        assert!(ui.local.take_repaint());
        assert_eq!(ui.take().last().unwrap().text(), "a2");
        // The two last prompts were dropped: their rows are not added to the
        // old transcript, and the draw is told to replace the screen.
        messages.truncate(3);
        replay(&mut ui, &messages);
        assert!(ui.local.take_repaint());
        let lines = ui.take();
        assert_eq!(lines.last().unwrap().text(), "a0");
        assert!(!lines.iter().any(|line| line.text().contains("q1")));
    }
    #[test]
    fn replay_shows_calls_without_a_result() {
        let mut ui = state();
        let mut reply = Message::text(Role::Assistant, String::new());
        for (id, command) in [("a", "pwd"), ("b", "ls")] {
            let arguments = format!(r#"{{"command":"{command}"}}"#);
            reply.tool_calls.push(ToolCall::shell(id.into(), arguments));
        }
        let mut result = Message::text(Role::Tool, "exit 0".into());
        result.tool_call_id = Some("a".into());
        let messages = [Message::text(Role::User, "q".into()), reply, result];
        replay(&mut ui, &messages);
        let lines = ui.take();
        let pending = |text: &str| {
            let line = lines.iter().find(|line| line.text().starts_with(text));
            line.unwrap().text().contains("  no result")
        };
        assert!(pending("$ ls") && !pending("$ pwd"));
        assert!(lines.last().unwrap().text().starts_with("$ ls  no result"));
    }
    #[test]
    fn a_view_call_shows_its_file_or_why_it_has_none() {
        let mut ui = state();
        let mut reply = Message::text(Role::Assistant, String::new());
        for id in ["a", "b", "c"] {
            let arguments = format!(r#"{{"command":"{id}","view":true}}"#);
            reply.tool_calls.push(ToolCall::shell(id.into(), arguments));
        }
        let result = |id: &str, error: Option<&str>| {
            let result = ToolResult {
                exit_code: Some(0),
                error: error.map(Into::into),
                ..ToolResult::new(conversation::Status::Exited)
            };
            Message::tool(id.into(), result, "exit 0".into())
        };
        let mut viewed = result("a", None);
        viewed.files = vec![lh_core::media::Media {
            kind: lh_core::media::Kind::Png,
            bytes: 10,
            width: 1,
            height: 1,
            sha256: "a".repeat(64),
            name: None,
        }];
        // The last lost its file to the user: it shows no reason.
        let messages = [
            Message::text(Role::User, "q".into()),
            reply,
            viewed,
            result("b", Some("stdout was empty")),
            result("c", None),
        ];
        replay(&mut ui, &messages);
        let lines: Vec<String> = ui.take().iter().map(Line::text).collect();
        let line = |command: &str| lines.iter().find(|l| l.starts_with(command)).unwrap();
        assert!(line("$ a").contains("image/png 1x1, 10 bytes"), "{lines:?}");
        assert!(line("$ b").contains("no file: stdout was empty"));
        assert!(!line("$ c").contains("no file"));
        // A refusal in a conversation that holds files says how to fix it.
        let refused = Error::new("HttpStatus").with(Fact::Status(400));
        finish(&mut ui, Err(refused.clone()), 0);
        let hint = "the conversation holds files: ctrl-g removes them";
        assert!(!ui.take().iter().any(|l| l.text() == hint));
        let files = refused.with(Fact::Files("/s".into()));
        finish(&mut ui, Err(files), 0);
        assert!(ui.take().iter().any(|l| l.text() == hint));
    }

    /// The input's frame is the accent: both rules, the phase in the top one,
    /// and the session's name in its own style at the bottom rule's end.
    #[test]
    fn every_input_frame_row_is_accent() {
        let mut ui = state();
        ui.local.width = 60;
        ui.meta.name = Some("parser".into());
        begin(&mut ui);
        ui.since = Some(ui.clock.moment());
        ui.update(Event::Requested);
        ui.prompt.set("typed".into());
        let (rows, _, _) = ui.input(24);
        let shown = texts(&rows);
        let top = shown
            .iter()
            .position(|row| row.starts_with('\u{2500}'))
            .expect("the top rule");
        let bottom = shown
            .iter()
            .rposition(|row| row.ends_with("\u{2500}\u{2500}\u{2500}"))
            .expect("the bottom rule");
        // One blank row sets the block off, then the frame: rule, prompt,
        // rule, status line.
        assert_eq!((top, bottom), (1, 3), "{shown:?}");
        assert_eq!(rows[top].0, [(Style::Accent, shown[top].clone())]);
        let phase = ui.phase().expect("the turn's phase");
        assert!(shown[top].contains(&phase), "the phase is the rule's");
        // The bottom rule's badge keeps the name's own style; the cells
        // around it are the frame's.
        assert_eq!(rows[bottom].0[0].0, Style::Accent);
        assert_eq!(rows[bottom].0[1], (Style::Name, " parser ".into()));
        assert_eq!(rows[bottom].0[2].0, Style::Accent);
        // The accent stops at the frame: the status line is not part of it.
        assert_ne!(rows[bottom + 1].0[0].0, Style::Accent);
    }

    /// The words between the rules keep the foreground color, however loud
    /// the frame around them is.
    #[test]
    fn the_typed_text_keeps_the_foreground_color() {
        let mut ui = state();
        ui.local.width = 40;
        ui.meta.name = Some("parser".into());
        begin(&mut ui);
        ui.since = Some(ui.clock.moment());
        ui.update(Event::Requested);
        ui.prompt.set("two\nlines".into());
        let (rows, _, _) = ui.input(24);
        let shown = texts(&rows);
        for row in ["two", "lines"] {
            let at = shown
                .iter()
                .position(|text| text == row)
                .unwrap_or_else(|| panic!("no {row:?} row: {shown:?}"));
            assert_eq!(
                rows[at].0,
                [(Style::Plain, row.into())],
                "the prompt is not the frame's: {shown:?}"
            );
        }
    }

    /// Only the prompt's own rows stand between the two rules: the question,
    /// the children and the way back from a scroll are the strip above them.
    #[test]
    fn only_input_is_between_the_rules() {
        let mut ui = state();
        ui.local.width = 60;
        ui.local.height = 24;
        ui.agents = vec![child("parent/review", true)];
        ui.local.scroll = 2;
        ui.local.scroll_max = 2;
        begin(&mut ui);
        ui.since = Some(ui.clock.moment());
        ui.update(Event::Requested);
        ui.prompt.set("two\nlines".into());
        let (rows, _, _) = ui.input(24);
        let shown = texts(&rows);
        let top = shown
            .iter()
            .position(|row| row.starts_with('\u{2500}'))
            .expect("the top rule");
        let bottom = shown
            .iter()
            .rposition(|row| row.ends_with("\u{2500}\u{2500}\u{2500}"))
            .expect("the bottom rule");
        assert_eq!(shown[top + 1..bottom], ["two", "lines"], "{shown:?}");
        assert!(
            (top + 1..bottom).all(|at| rows[at].0.iter().all(|(style, _)| *style == Style::Plain)),
            "the rows between the rules are the prompt's: {shown:?}"
        );
        // The strip sits above the top rule, the status line under the bottom.
        assert_eq!(top, 2, "{shown:?}");
        assert_eq!(
            shown[0], "\u{280b} review \u{b7} generating",
            "the child's row"
        );
        assert_eq!(
            shown[top - 1],
            "\u{2193} latest message \u{b7} ctrl+down",
            "the way back is a piece of its own, not a row of the frame"
        );
        assert!(
            (rows[top - 1].0.iter()).all(|(style, _)| *style == Style::Badge),
            "the piece fills its own background behind the foreground's words"
        );
        assert_eq!(bottom + 1, shown.len() - 1, "the status line is last");
        assert!(shown[bottom + 1].starts_with("fast"), "{shown:?}");
    }

    /// The picker opens under the bottom rule, and the status line stays the
    /// last row.
    #[test]
    fn the_picker_renders_under_the_bottom_rule() {
        let mut ui = state();
        ui.local.width = 60;
        ui.local.height = 24;
        press(&mut ui, "/");
        let (rows, _, _) = ui.input(24);
        let shown = texts(&rows);
        let bottom = shown
            .iter()
            .rposition(|row| row.ends_with("\u{2500}\u{2500}\u{2500}"))
            .expect("the bottom rule");
        assert!(
            shown[bottom + 1].starts_with('\u{203a}'),
            "the list opens under the rule: {shown:?}"
        );
        let last = shown.len() - 1;
        assert!(bottom + 1 < last, "the picker has rows: {shown:?}");
        assert!(shown[last].starts_with("fast"), "the status line is last");
        // The count that closes the list is the row above the status line.
        let count = &shown[last - 1];
        assert!(
            count.split_once('/').is_some_and(|(shown, all)| {
                shown.chars().all(|ch| ch.is_ascii_digit())
                    && all.chars().all(|ch| ch.is_ascii_digit())
            }),
            "the list ends with its count: {shown:?}"
        );
    }

    /// A running turn says so in the top rule's phase: the status line keeps
    /// the facts and no key hint of its own.
    #[test]
    fn the_status_line_names_no_key_and_no_price_without_rates() {
        let mut ui = state();
        ui.meta.http = true;
        assert_eq!(ui.status(80).text(), "fast \u{b7} HTTP allowed");
        begin(&mut ui);
        ui.since = Some(ui.clock.moment());
        assert_eq!(ui.status(80).text(), "fast \u{b7} HTTP allowed");
        assert!(!ui.status(80).text().contains("ctrl-c"));
        finish(&mut ui, Ok(Outcome::Completed), 10);
        assert_eq!(ui.status(80).text(), "fast \u{b7} HTTP allowed");
        // A profile with no rates shows no price, even when the provider
        // reported one.
        ui.meta.cost = false;
        ui.usage.add(
            Some(Usage {
                prompt_tokens: 1000,
                completion_tokens: 100,
                cached_tokens: None,
                cache_write_tokens: None,
                cache_write_1h_tokens: None,
                reasoning_tokens: None,
                cost_usd: Some(0.42),
            }),
            None,
        );
        assert_eq!(
            ui.status(80).text(),
            "fast \u{b7} 1.1k ctx \u{b7} HTTP allowed",
            "no price line without the profile's rates"
        );
        ui.meta.cost = true;
        assert_eq!(
            ui.status(80).text(),
            "fast \u{b7} 1.1k ctx \u{b7} $0.42 \u{b7} HTTP allowed"
        );
    }

    /// The M2 budget probe: fold a 10 MB log, wrap it, assemble the frame, and
    /// project the portable scene. Run explicitly:
    /// `cargo test --release --lib ui::state::tests::ten_megabytes -- --ignored --nocapture`.
    #[test]
    #[ignore = "measurement, not a gate"]
    fn ten_megabytes_fold_and_scene() {
        let text = "word ".repeat(200);
        let records: Vec<Record> = (0..5_000)
            .flat_map(|_| {
                [
                    Record::Message {
                        message: Message::text(Role::User, text.clone()),
                    },
                    Record::Message {
                        message: Message::text(Role::Assistant, text.clone()),
                    },
                ]
            })
            .collect();
        assert!(
            records
                .iter()
                .map(|record| match record {
                    Record::Message { message } => message.content.as_deref().unwrap_or("").len(),
                    _ => 0,
                })
                .sum::<usize>()
                >= 10_000_000
        );
        let mut folded = state();
        folded.local.width = 160;
        let start = std::time::Instant::now();
        let rows = folded.fold(&records);
        let fold = start.elapsed();
        let wrapped = lh_front::grid::rows(&rows, 160);
        let mut view = state();
        view.local.width = 160;
        let start = std::time::Instant::now();
        let frame = view.frame(160, 50);
        let scene = frame.scene();
        std::hint::black_box(&scene);
        let frame = start.elapsed();
        eprintln!(
            "10 MB log: fold {fold:?}, frame+scene {frame:?}, {} rows, {} wrapped rows",
            rows.len(),
            wrapped.len()
        );
        // The fold is outside the frame budget; the frame and scene are not.
        assert!(frame < std::time::Duration::from_millis(16));
    }
}
