//! Pure UI state: the prompt, `:` commands, and the lines a turn adds to the
//! scrollback. Nothing here touches the terminal.
mod ask;
mod transcript;

use super::{
    command::{Command, entries, parse, usages},
    input::{Code, Input, Key},
    line::{Line, Style, layout, plural, safe, tokens},
    markdown,
    pick::{Item, Kind, Pick},
    prompt::{INPUT_LIMIT, Prompt, clean},
    snippet::{self, Found},
    width::columns,
};
#[cfg(test)]
use crate::turn::Request;
use crate::{
    clock::Clock,
    conversation::{self, Message, Role, Tool},
    error::{Error, Fact, Result},
    keys::{Bindings, Bound},
    policy::Approval,
    session::{History, Outcome, Record},
    turn::Event,
    usage::{Rate, UsageTotal},
};
use std::{
    collections::VecDeque,
    path::PathBuf,
    time::{Duration, Instant},
};

/// Shown where a compaction prompt went; the summary follows.
const COMPACTING: &str = "compaction: the reply is the summary";
/// Shown where a resume prompt went, after a compaction cut a turn.
const RESUMING: &str = "resumed after the compaction";

/// What the terminal side must do after a key.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Send(String),
    /// Interrupt this run and immediately send its queued prompts.
    SendNow,
    Run(Command),
    /// List the choices for `:NAME`'s argument, filtered by the text.
    Pick(&'static str, String),
    /// The user said yes to the command's cost.
    Confirmed(Command),
    /// Edit the prompt in `$VISUAL` or `$EDITOR`.
    Edit,
    /// Replace the `$` word from this start to the cursor with the snippet
    /// at this path, in at most this many bytes.
    Snippet(usize, PathBuf, usize, bool),
    /// Answer only the displayed authority question; stale answers never retry.
    Answer {
        run: u64,
        id: u64,
        choice: Approval,
    },
    Cancel,
    Quit,
}

/// Only observed model requests get an activity row; a busy turn alone does not.
#[derive(Clone, Copy)]
enum ModelActivity {
    Requested,
    Generating,
}

/// Profile facts shown; set from the configuration.
#[derive(Default)]
pub struct Meta {
    /// The session's own name, shown first in the status line.
    pub name: Option<String>,
    /// Profile, model, and effort.
    pub head: String,
    /// The tokens that trigger compaction: the last response's tokens
    /// are shown against this, not against the model's window.
    pub compact_at: Option<u64>,
    pub http: bool,
    /// `$name` snippet dirs and files, in order; empty lists no names.
    pub snippets: Vec<PathBuf>,
    /// The working directory: where `$./` paths start.
    pub cwd: PathBuf,
    /// `$HOME`, for `$~/` paths; `None` leaves them unset.
    pub home: Option<PathBuf>,
    /// Whether each call's line shows the model's description instead of
    /// the command.
    pub described: bool,
    /// An approval rings the bell and posts a notification.
    pub notify: bool,
    /// The session's id as the startup line shows it, for a notification
    /// when it has no name.
    pub id: String,
    /// The UI runs inside tmux, so a notification goes through it.
    pub tmux: bool,
}

/// An approval key counts only after this long without other input, so
/// typing that was meant for the prompt cannot answer.
const GUARD: Duration = Duration::from_millis(400);

/// An authority target with escaped display text, layout and input guard.
/// `live` keeps it above the prompt; otherwise it stays in scrollback.
/// Closing the display neither answers nor cancels accepted work.
struct Ask {
    question: crate::runtime::Question,
    live: bool,
    ready: Instant,
}

/// A command that costs something, asked about before it runs.
#[derive(Debug, PartialEq, Eq)]
pub struct Confirm {
    pub question: String,
    pub command: Command,
}
/// A tool call waiting for its result, since it was asked for.
struct Call {
    id: String,
    /// The model's one sentence, shown in place of the command when
    /// descriptions are on; empty when the model gave none.
    description: String,
    command: String,
    /// The saved output it reads as stdin, and the name its own gets.
    input: Option<String>,
    output: Option<String>,
    /// Stdout is a file for the model.
    view: bool,
    /// The tool: `shell`; `mcp`, whose `command` is its server, tool, and
    /// arguments; or `agent`, whose `command` is the call in a line.
    tool: &'static str,
    since: Instant,
}

/// The `/` commands, each as a choice in their list.
fn command_items() -> Vec<Item> {
    entries()
        .map(|(name, usage, what)| Item {
            value: name.into(),
            label: usage.into(),
            detail: what.into(),
            current: false,
        })
        .collect()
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

/// The kind of the last row added to the transcript: a user message and
/// the reply text or calls after it are set apart by one blank line.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Row {
    User,
    Text,
}

#[derive(Default)]
pub struct State {
    pub width: usize,
    pub height: usize,
    pub prompt: Prompt,
    pub message: String,
    /// Set while a turn runs, since `since`.
    pub activity: Option<&'static str>,
    model_activity: Option<ModelActivity>,
    pub since: Option<Instant>,
    /// A turn another view of the session started and did not end: it shows
    /// as running here until a `Done`, or `busy`, says it is not.
    pub following: bool,
    /// The calls waiting for an answer, the session's own and its
    /// children's, in the order they came; the first is shown.
    asking: VecDeque<Ask>,
    /// The list open under the prompt, if any.
    pick: Option<Pick>,
    /// The question a costly command waits on, if any.
    confirm: Option<Confirm>,
    /// What each key does, from config.
    pub keys: Bindings,
    /// The last key press, which did nothing, and when: a second press of
    /// the same key soon after acts as `twice` entries say.
    armed: Option<(Key, Instant)>,
    pub usage: UsageTotal,
    /// What the session's children spent, and theirs, as last read.
    pub children: UsageTotal,
    /// Live/idle descendants of the selected session, not historical parents.
    pub agents: Vec<(String, bool)>,
    /// What the running or last turn used.
    turn: UsageTotal,
    pub meta: Meta,
    /// Prompts sent while the turn runs, waiting for its next pause.
    pending: Vec<String>,
    out: Vec<Line>,
    /// The next draw replaces the screen: the transcript was replayed after
    /// an edit or a session switch, so rows it dropped must leave the screen.
    repaint: bool,
    /// Lines went to the scrollback; the next turn is set apart from them.
    printed: bool,
    /// The kind of the last row, kept as rows print, so a call block and
    /// the reply text around it never touch.
    last: Option<Row>,
    stream: String,
    /// The streamed block has text, and a blank line waits for more.
    begun: bool,
    blank: bool,
    stream_style: Style,
    /// A code fence the streamed text left open.
    fence: markdown::Open,
    streamed: bool,
    /// Stored messages are being shown again; the whole trace goes out once.
    replaying: bool,
    calls: Vec<Call>,
    /// A compaction runs inside the turn.
    compacting: bool,
    /// Replies whose thinking the last request left out.
    unsent: usize,
    /// Times the turn and its calls.
    clock: Clock,
    /// Bytes for the terminal itself, written before the next frame.
    notification: String,
}

/// `45/s`, tokens per second, when known; `~` when measured.
fn rate(rate: Rate) -> Option<String> {
    let speed = rate.per_second()?;
    let about = if rate.measured { "~" } else { "" };
    Some(match speed {
        ..10.0 => format!("{about}{speed:.1}/s"),
        _ => format!("{about}{}/s", tokens(speed.round() as u64)),
    })
}
/// `12s`, or `12.3s` with `tenths`; `1m15s` from a minute; `1h02m` from an
/// hour. Cut, not rounded, so a running clock never shows `60.0s`.
pub(super) fn duration(elapsed: Duration, tenths: bool) -> String {
    let secs = elapsed.as_secs();
    match secs {
        0..60 if tenths => format!("{secs}.{}s", elapsed.subsec_millis() / 100),
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m{:02}s", secs / 60, secs % 60),
        _ => format!("{}h{:02}m", secs / 3600, secs / 60 % 60),
    }
}

/// How soon a second press of a key must come to act as `twice`.
const TWICE: std::time::Duration = std::time::Duration::from_millis(1000);
/// The spinner's frames (cli-spinners `dots10`). Each one stands for `SPIN` of a turn's time.
const FRAMES: [char; 7] = ['⢄', '⢂', '⢁', '⡁', '⡈', '⡐', '⡠'];
const SPIN: Duration = Duration::from_millis(80);

/// The spinner's frame once a turn has run `elapsed`.
fn frame(elapsed: Duration) -> char {
    let step = elapsed.as_millis() / SPIN.as_millis();
    FRAMES[step as usize % FRAMES.len()]
}

impl State {
    pub fn new(meta: Meta, clock: Clock) -> Self {
        Self {
            width: 80,
            height: 24,
            meta,
            clock,
            ..Self::default()
        }
    }
    /// The bell and notification to write before the next frame, once.
    pub fn take_notification(&mut self) -> String {
        std::mem::take(&mut self.notification)
    }
    /// Lines to print above the live area, once.
    pub fn take(&mut self) -> Vec<Line> {
        self.printed |= !self.out.is_empty();
        std::mem::take(&mut self.out)
    }
    /// Whether the next draw replaces the screen, once.
    pub(super) fn take_repaint(&mut self) -> bool {
        std::mem::take(&mut self.repaint)
    }
    /// Ask the next draw to replace the screen, keeping what is in `out`.
    pub(super) fn repaint(&mut self) {
        self.repaint = true;
    }
    /// Start a transcript again: no old rows, no spacing carried from the
    /// turn they showed.
    fn reset_transcript(&mut self) {
        self.out.clear();
        self.printed = false;
        self.last = None;
        self.stream.clear();
        self.stream_style = Style::Plain;
        self.fence = markdown::Open::default();
        self.begun = false;
        self.blank = false;
        self.streamed = false;
    }
    /// One blank line before a turn, unless it is the first thing shown.
    fn gap(&mut self) {
        if self.printed || !self.out.is_empty() {
            self.row(Line(Vec::new()));
        }
    }
    /// The startup line took the screen: whether rows already show under it,
    /// which it sets apart with one blank line, or, when nothing shows yet,
    /// the first row to show is set apart from it as from rows above.
    pub fn startup(&mut self) -> bool {
        let rows = !self.out.is_empty()
            || !self.stream.is_empty()
            || !self.calls.is_empty()
            || self.doing().is_some();
        if !rows {
            self.printed = true;
        }
        rows
    }
    pub fn note(&mut self, text: &str) {
        for line in text.split('\n') {
            self.row(Line::new(Style::Secondary, line));
        }
    }
    /// A row that is neither call nor text: a note, a prompt, a turn's end.
    /// The next call row is not set apart from it.
    fn row(&mut self, line: Line) {
        self.last = None;
        self.out.push(line);
    }
    /// A transcript block. One blank line separates unlike blocks; rows in
    /// one block stay together.
    fn block_row(&mut self, kind: Row, line: Line) {
        if self.last.replace(kind).is_some_and(|last| last != kind) {
            self.out.push(Line(Vec::new()));
        }
        self.out.push(line);
    }
    /// A failure: its name on the status line and, when facts locate its
    /// cause, the whole of it in a note.
    pub fn fail(&mut self, error: &Error) {
        self.message = error.name().into();
        if !error.facts().is_empty() {
            self.note(&error.to_string());
        }
    }
    /// A line that needs attention.
    fn alert(&mut self, text: &str) {
        self.row(Line::new(Style::Accent, text));
    }
    fn limit(&self) -> usize {
        self.width.saturating_sub(1).max(2)
    }
    /// One row of the input's frame.
    fn rule(&self) -> Line {
        Line::raw(Style::Secondary, "─".repeat(self.limit()))
    }

    /// Pasted text, or `None` for a paste too long to keep.
    pub fn paste(&mut self, text: Option<&str>) {
        if self.confirm.is_some() {
            return;
        }
        self.armed = None;
        let inserted = text.map_or(Err(Error::new("InputLimit")), |text| {
            self.prompt.insert(text)
        });
        if let Err(error) = inserted {
            self.fail(&error);
        }
        if self.pick.is_some() {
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
    pub fn edited(&mut self, text: String) {
        let text = clean(&text);
        let text = text.strip_suffix('\n').unwrap_or(&text);
        self.prompt.set(text.into());
    }

    pub fn key(&mut self, key: Key) -> Action {
        self.message.clear();
        if self.confirm.is_some() {
            return self.confirm_key(key);
        }
        let armed = self
            .armed
            .take()
            .is_some_and(|(pressed, at)| pressed == key && self.clock.since(at) <= TWICE);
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
            Ok(false) => self.armed = Some((key, self.clock.now())),
            Ok(true) if self.pick.is_some() => self.refilter(),
            Ok(true) => self.open_commands(),
            Err(error) => self.fail(&error),
        }
        Action::None
    }
    /// `bound` acts if its condition holds in this state, else `None`.
    fn apply(&mut self, bound: Bound) -> Option<Action> {
        let listed = self.pick.is_some();
        let typed = !self.prompt.text.is_empty();
        let command = self.prompt.text.starts_with('/') && !self.prompt.text.contains('\n');
        let action = match bound {
            Bound::ListClose if listed => {
                self.pick = None;
                Action::None
            }
            Bound::ListUp | Bound::ListDown if listed => {
                let down = bound == Bound::ListDown;
                if let Some(pick) = self.pick.as_mut() {
                    pick.step(down);
                }
                Action::None
            }
            Bound::ListPick
                if self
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
                self.pick = None;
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
                self.pick = None;
                self.prompt.replace(String::new());
                Action::None
            }
            Bound::AppQuit if !typed => Action::Quit,
            Bound::TurnCancel if self.activity.is_some() => {
                self.pick = None;
                Action::Cancel
            }
            Bound::EditorOpen => {
                self.pick = None;
                Action::Edit
            }
            _ => return None,
        };
        Some(action)
    }
    /// A `/` line whose command name is being typed opens the list of the
    /// commands that name matches. No match, or a space, leaves it closed.
    fn open_commands(&mut self) {
        if self.pick.is_some() {
            return;
        }
        let (text, cursor) = (&self.prompt.text, self.prompt.cursor);
        let word = (text.strip_prefix('/'))
            .filter(|_| !text.contains('\n'))
            .and_then(|_| text.get(1..cursor));
        let Some(word) = word.filter(|word| !word.contains(char::is_whitespace)) else {
            return;
        };
        let pick = Pick::new(Kind::Command, "/", command_items(), word);
        if !pick.matches().is_empty() {
            self.pick = Some(pick);
        }
    }
    /// Tab on the `$` word before the cursor: one file replaces it; several
    /// open a list when `list`, and no match leaves the word as typed.
    fn snippet(&mut self, list: bool) -> Action {
        let prompt = &self.prompt;
        let Some((start, rest)) = snippet::word(&prompt.text, prompt.cursor) else {
            return Action::None;
        };
        match snippet::complete(rest, &self.meta) {
            Ok(None) => {}
            Err(error) => self.fail(&error),
            Ok(Some(Found::One { path, runs })) => {
                // Room for the replacement: what the prompt has free, plus
                // the word it takes away.
                let free = INPUT_LIMIT.saturating_sub(prompt.text.len());
                return Action::Snippet(start, path, free + (prompt.cursor - start), runs);
            }
            Ok(Some(Found::Many)) if list => {
                let head = prompt.text[..=start].to_owned();
                let names = snippet::names(&self.meta);
                let items = (names.into_iter())
                    .map(|(name, path)| Item {
                        detail: crate::error::home(&path),
                        label: name.clone(),
                        value: name,
                        current: false,
                    })
                    .collect();
                self.pick = Some(Pick::new(Kind::Snippet, &head, items, rest));
            }
            Ok(Some(Found::Many)) => {}
        }
        Action::None
    }
    /// A key while a costly command waits: y runs it, n or Esc drops it.
    fn confirm_key(&mut self, key: Key) -> Action {
        let plain = !key.control && !key.alt;
        match key.code {
            Code::Char('y') if plain => match self.confirm.take() {
                Some(confirm) => Action::Confirmed(confirm.command),
                None => Action::None,
            },
            Code::Char('n') if plain => {
                self.confirm = None;
                Action::None
            }
            Code::Esc => {
                self.confirm = None;
                Action::None
            }
            Code::Char('c') if key.control => {
                self.confirm = None;
                Action::None
            }
            _ => Action::None,
        }
    }
    /// The word the open list filters by, or `None` once the prompt left it:
    /// the text before it changed, the cursor went before it, or it holds
    /// what its kind cannot.
    fn word(&self) -> Option<&str> {
        let pick = self.pick.as_ref()?;
        let (text, cursor) = (&self.prompt.text, self.prompt.cursor);
        if !text.starts_with(&pick.head) || cursor < pick.start {
            return None;
        }
        let word = &text[pick.start..cursor];
        let spaces = pick.kind == Kind::Argument;
        let bad = |ch: char| ch == '\n' || (!spaces && ch.is_whitespace());
        (!word.contains(bad)).then_some(word)
    }
    /// Filter the open list by the prompt's word, or close it.
    fn refilter(&mut self) {
        match self.word().map(str::to_owned) {
            Some(word) => self.pick.as_mut().unwrap().filter(&word),
            None => self.pick = None,
        }
        if (self.pick.as_ref())
            .is_some_and(|pick| pick.kind == Kind::Command && pick.matches().is_empty())
        {
            self.pick = None;
        }
    }
    /// Close the list and put its choice in place of the word. `run` sends
    /// the line, or expands the snippet; else a command that takes an
    /// argument gets its space.
    fn take_pick(&mut self, run: bool) -> Action {
        let Some(pick) = self.pick.take() else {
            return Action::None;
        };
        let Some(item) = pick.chosen().cloned() else {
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
            (_, true) => self.submit(),
            (Kind::Command, false) => {
                let takes = usages().any(|(name, arg)| name == item.value && arg.is_some());
                if takes {
                    let _ = self.prompt.insert(" ");
                }
                Action::None
            }
            (Kind::Argument, false) => Action::None,
        }
    }
    /// Open a list for `/name`'s argument, with the prompt as `/name TEXT`.
    pub fn offer(&mut self, name: &str, text: &str, items: Vec<Item>) {
        let head = format!("/{name} ");
        self.prompt.set(format!("{head}{text}"));
        self.pick = Some(Pick::new(Kind::Argument, &head, items, text));
    }
    /// The open list's rows, the count first, for tests that drive the UI.
    #[cfg(test)]
    pub fn listed(&self) -> Option<Vec<String>> {
        let rows = self.pick.as_ref()?.rows(1000, 1000);
        Some(rows.iter().map(Line::text).collect())
    }
    /// The question a costly command waits on.
    #[cfg(test)]
    pub fn question(&self) -> Option<&str> {
        self.confirm
            .as_ref()
            .map(|confirm| confirm.question.as_str())
    }
    /// Ask before `command` runs: `question` says what it costs.
    pub fn confirm(&mut self, question: String, command: Command) {
        self.pick = None;
        self.confirm = Some(Confirm { question, command });
    }
    /// Send the prompt, or run it as a `:` command.
    fn submit(&mut self) -> Action {
        let text = self.prompt.text.clone();
        if text.trim().is_empty() {
            return Action::None;
        }
        let parsed = match text.strip_prefix('/') {
            Some(line) => parse(line).map(Action::Run),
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
        action
    }
    /// Tab on a `/` line. A command name with one match completes; several
    /// open a list. A command whose argument has choices asks for them.
    fn complete(&mut self) -> Action {
        let line = self.prompt.text.clone();
        let text = line[1..].trim_start();
        let start = line.len() - text.len();
        let name = text.split_whitespace().next().unwrap_or("");
        let rest = text[name.len()..].trim_start();
        if text.len() > name.len() {
            // The argument of a command that has choices for it.
            return match usages().find(|(n, _)| *n == name) {
                Some((name @ ("profile" | "effort" | "session" | "rewind"), _)) => {
                    Action::Pick(name, rest.to_owned())
                }
                _ => Action::None,
            };
        }
        let found: Vec<_> = entries().filter(|(n, _, _)| n.starts_with(name)).collect();
        match found[..] {
            [] => {}
            [(one, _, _)] => {
                let takes = usages().any(|(n, arg)| n == one && arg.is_some());
                let space = if takes { " " } else { "" };
                self.prompt.set(format!("/{one}{space}"));
            }
            _ => {
                self.pick = Some(Pick::new(
                    Kind::Command,
                    &line[..start],
                    command_items(),
                    name,
                ));
            }
        }
        Action::None
    }

    /// A turn starts: set apart, with its own usage.
    pub fn begin(&mut self) {
        self.turn = UsageTotal::default();
        self.gap();
    }
    /// The prompt as the user sees it once sent, in the user's background.
    pub fn user(&mut self, text: &str) {
        self.begin();
        self.lines(text);
    }
    /// The prompt's own lines, each from the left edge.
    fn lines(&mut self, text: &str) {
        for line in text.split('\n') {
            self.block_row(Row::User, Line::raw(Style::User, safe(line)));
        }
    }
    /// A prompt sent while the turn runs: it waits above the prompt until
    /// the turn takes it at its next pause.
    pub fn queued(&mut self, text: &str) {
        self.pending.push(text.into());
    }
    /// Replace queue presentation with the authority's disposition. Draft and
    /// returned-input history are independent and must not be cleared here.
    pub fn pending(&mut self, texts: Vec<String>) {
        self.pending = texts;
    }
    /// The turn took a queued prompt: it enters the conversation here.
    pub fn entered(&mut self, text: &str) {
        if let Some(index) = self.pending.iter().position(|pending| pending == text) {
            self.pending.remove(index);
        }
        self.flush();
        self.gap();
        self.lines(text);
    }
    /// Prompts the turn never took come back to the prompt, above the draft.
    /// The combined editable display keeps its suffix if it cannot fit;
    /// each original prompt and the draft stay whole in bounded Up history.
    pub fn returned(&mut self, texts: Vec<String>) {
        let initial = self.pending.is_empty() && texts.len() == 1;
        self.pending.clear();
        if texts.is_empty() {
            return;
        }
        // The authority bounds returned bytes below prompt history's cap.
        // Keep each full input there even when the combined editable display
        // cannot fit; never make its clipped presentation the sole copy.
        let draft = self.prompt.text.clone();
        self.prompt.remember(&draft);
        for text in &texts {
            self.prompt.remember(text);
        }
        let mut text = texts.join("\n\n");
        if !self.prompt.text.trim().is_empty() {
            text.push_str("\n\n");
            text.push_str(&self.prompt.text);
        }
        let cut = text.len() > INPUT_LIMIT;
        let text = crate::text::suffix(&text, INPUT_LIMIT).to_owned();
        self.prompt.set(text);
        if initial {
            self.note("the prompt is back");
        } else {
            self.note(&format!(
                "returned {}",
                plural(texts.len(), "queued prompt")
            ));
        }
        if cut {
            self.message = "InputLimit".into();
            self.note("full returned prompts are in Up history");
        }
    }
    /// The line that ends a turn: how long it took, its tokens, speed, and
    /// cost, and how it failed if it did.
    fn end(&mut self, outcome: Option<Outcome>, error: Option<&str>, ms: u64) {
        let mut parts = vec![duration(Duration::from_millis(ms), true)];
        if self.turn.complete && self.turn.last.is_some() {
            // The provider's own counts. Cached input is a breakdown of the
            // prompt, so it shares the part and appears only once a reply
            // reported one: it makes the byte-for-byte prefix promise visible.
            let mut counts = format!(
                "{} in, {} out",
                tokens(self.turn.prompt),
                tokens(self.turn.completion)
            );
            if self.turn.cached > 0 {
                counts += &format!(", {} cached", tokens(self.turn.cached));
            }
            parts.push(counts);
            let speeds: Vec<String> = [(self.turn.encode, "enc"), (self.turn.decode, "dec")]
                .into_iter()
                .filter_map(|(speed, name)| rate(speed).map(|rate| format!("{rate} {name}")))
                .collect();
            if !speeds.is_empty() {
                parts.push(speeds.join(", "));
            }
            parts.extend(self.turn.cost());
        }
        match (outcome, error) {
            (_, Some("Cancelled")) => parts.insert(0, "cancelled".into()),
            (_, Some(name)) => parts.insert(0, format!("failed: {name}")),
            (Some(Outcome::ApprovalRequired), None) => parts.insert(0, "approval required".into()),
            _ => {}
        }
        // In accent, so the end of a turn is easy to find.
        let line = Line::parts(parts.iter().map(|part| (Style::Accent, safe(part))));
        let line = line.clip(self.limit());
        self.row(line);
    }
    /// The turn's thread ended; its `done` record already drew the line.
    /// An error's facts follow it.
    pub fn finished(&mut self, result: &Result<Outcome>) {
        self.flush();
        self.calls.clear();
        self.streamed = false;
        self.compacting = false;
        self.activity = None;
        self.model_stopped();
        self.since = None;
        self.following = false;
        // The model stopped, and the user, who may have walked away, is the
        // one up next. An approval still waiting announced itself already.
        if self.meta.notify && self.asking.is_empty() {
            self.notify("turn ended");
        }
        self.asking.clear();
        // Undelivered text is returned by the authority's receipts, not
        // inferred from which live events this view happened to render.
        if let Err(error) = result
            && !error.facts().is_empty()
        {
            self.note(&error.to_string());
        }
        // A provider's refusal, or a stored file gone or changed.
        if let Err(error) = result
            && (error.facts().iter()).any(|f| matches!(f, Fact::Files(_)))
        {
            self.note("the conversation holds files: ctrl-g removes them");
        }
    }
    /// Says when more replies' reasoning is left out of requests than before.
    pub fn unsent(&mut self, count: usize) {
        if count > self.unsent {
            self.flush();
            let replies = match count {
                1 => "1 reply".into(),
                _ => format!("{count} replies"),
            };
            self.note(&format!("thinking from {replies} is no longer sent"));
        }
        self.unsent = count;
    }
    /// Show the newest records of a session as they first showed, and offer
    /// its prompts as history.
    pub fn replay(&mut self, history: &History) {
        self.reset_transcript();
        self.repaint = true;
        self.model_stopped();
        let running = started(history.tail.iter());
        for message in history.messages.iter().filter(|m| m.typed()) {
            self.prompt
                .remember(message.content.as_deref().unwrap_or(""));
        }
        if history.skipped > 0 {
            let earlier = plural(history.skipped, "earlier message");
            self.note(&format!("{earlier} not shown"));
        }
        self.calls.clear();
        self.replaying = true;
        // A turn cut off at the start has no whole counts.
        self.turn.complete = false;
        for record in &history.tail {
            self.record_event(record.clone());
        }
        self.replaying = false;
        self.unanswered();
        self.usage = history.usage.clone();
        match running {
            Some(at_ms) => self.running(at_ms),
            None => self.unfollowed(),
        }
    }
    /// Show records another view of the session appended, as a replay
    /// shows them, and offer their prompts as history.
    pub fn followed(&mut self, records: Vec<Record>) {
        let running = started(records.iter());
        self.replaying = true;
        for record in records {
            let done = matches!(record, Record::Done { .. });
            if let Record::Message { message } = &record
                && message.typed()
            {
                self.prompt
                    .remember(message.content.as_deref().unwrap_or(""));
            }
            self.record_event(record);
            if done {
                self.unanswered();
                self.unfollowed();
            }
        }
        self.replaying = false;
        if let Some(at_ms) = running {
            self.running(at_ms);
        }
    }
    /// A turn another view of the session runs: shown as running here, timed
    /// from the record's own clock, which the turn wrote.
    fn running(&mut self, at_ms: u64) {
        self.activity = Some(self.working());
        self.since = Some(self.clock.at(at_ms));
        self.following = true;
    }
    /// No turn of another view runs here any more: the `Started` this view
    /// saw left no `Done`, and `busy` says nothing holds the log.
    pub fn unfollowed(&mut self) {
        if !self.following {
            return;
        }
        self.following = false;
        self.activity = None;
        self.model_stopped();
        self.since = None;
    }
    /// Calls a turn left without a result: it stopped, or another view's
    /// turn ended without running them.
    fn unanswered(&mut self) {
        for call in std::mem::take(&mut self.calls) {
            let note = "  no result: it may have run";
            let note = Line::raw(Style::Accent, note.into());
            let line = self.call(&call, Some(note), "$ ");
            self.block_row(Row::Text, line);
        }
    }

    /// The status line in `width` columns. Parts in display order, each with
    /// a rank: when the line is too wide, the highest rank goes first. The
    /// message and HTTP need attention.
    pub fn status(&self, width: usize) -> Line {
        let mut parts: Vec<(u8, Style, String)> = Vec::new();
        if !self.message.is_empty() {
            parts.push((1, Style::Accent, self.message.clone()));
        }
        // The name leads, and goes last: as the most visible part it is the
        // one thing a narrow line keeps. Padded, so its background is a badge.
        parts.extend(
            self.meta
                .name
                .as_deref()
                .map(|name| (0, Style::Name, format!(" {} ", safe(name)))),
        );
        parts.push((4, Style::Secondary, safe(&self.meta.head)));
        let filled = self
            .usage
            .last
            .map(|usage| usage.prompt_tokens + usage.completion_tokens);
        let context = match (filled, self.meta.compact_at) {
            (Some(filled), Some(limit)) => {
                Some(format!("{}/{} ctx", tokens(filled), tokens(limit)))
            }
            (Some(filled), None) => Some(format!("{} ctx", tokens(filled))),
            _ => None,
        };
        parts.extend(context.map(|context| (2, Style::Secondary, context)));
        // No cost before this session or a child reports one: zero is noise.
        if filled.is_some() || self.children.priced || self.children.unpriced {
            let mut total = self.usage.clone();
            total.spent(&self.children);
            parts.extend(total.cost().map(|cost| (3, Style::Secondary, cost)));
        }
        if self.meta.http {
            parts.push((1, Style::Accent, "HTTP allowed".into()));
        }
        if !self.pending.is_empty() && self.prompt.text.trim().is_empty() && self.pick.is_none() {
            parts.push((
                2,
                Style::Secondary,
                "enter interrupts and sends queued".into(),
            ));
        }
        loop {
            let used: usize = parts.iter().map(|(_, _, part)| columns(part) + 3).sum();
            if used - 3 <= width || parts.len() == 1 {
                let parts = parts.into_iter().map(|(_, style, part)| (style, part));
                return Line::parts(parts).clip(width);
            }
            let drop = (0..parts.len()).max_by_key(|&i| parts[i].0).unwrap();
            parts.remove(drop);
        }
    }
    /// A request's observed phase, never a stand-in for tool or turn activity.
    fn doing(&self) -> Option<Line> {
        let activity = match self.model_activity? {
            ModelActivity::Requested => "requested",
            ModelActivity::Generating => "generating",
        };
        if !self.asking.is_empty() {
            return None;
        }
        let elapsed = self.since.map(|since| self.clock.since(since));
        let frame = elapsed.map_or(FRAMES[0], frame);
        let time = match elapsed {
            Some(elapsed) => format!("{frame} {activity} {}", duration(elapsed, false)),
            None => format!("{frame} {activity}"),
        };
        Some(
            Line::parts([
                (Style::Secondary, time),
                (Style::Secondary, "ctrl-c cancels".into()),
            ])
            .clip(self.limit()),
        )
    }
    /// Local cancellation must hide the request before its final events arrive.
    pub fn model_stopped(&mut self) {
        self.model_activity = None;
    }
    /// What the redraw loop watches of a running turn: its whole seconds and
    /// the spinner's step. The screen is redrawn when either changes.
    pub fn tick(&self) -> Option<(u64, u128)> {
        let elapsed = self.clock.since(self.since?);
        Some((elapsed.as_secs(), elapsed.as_millis() / SPIN.as_millis()))
    }
    /// Switching views drops local presentation only; the authority keeps
    /// accepted and queued input, including its recovery disposition.
    pub fn select(&mut self) {
        self.pending.clear();
        self.agents.clear();
        self.update(Event::Reset);
        self.activity = None;
        self.model_stopped();
        self.since = None;
        self.following = false;
    }
    /// The redrawn rows below the scrollback, at most `height`, and the
    /// cursor's row and column.
    pub fn live(&self, height: usize) -> (Vec<Line>, usize, usize) {
        let width = self.limit();
        // The status line's row, unless the picker is open over it.
        let status = usize::from(self.pick.is_none() && height > 1);
        // The input has its own rules; a question or confirmation has one
        // blank row above it and one before the status.
        let framed = self.confirm.is_none() && self.asking.is_empty();
        let gap = usize::from(status == 1 && !framed && height > 2);
        let reserved = status + gap;
        let mut top = Vec::new();
        if !self.stream.is_empty() {
            // The blank line the text's own rows will carry once printed.
            if self.blank {
                top.push(Line(Vec::new()));
            }
            let (stream, _, _) = layout(&self.stream, "", "", width, 0);
            top.extend(
                stream
                    .into_iter()
                    .map(|row| Line::raw(self.stream_style, row)),
            );
        }
        let asked = self
            .asking
            .front()
            .map(|ask| ask.question.tool_call_id.as_str());
        let calls: Vec<Line> = (self.calls.iter())
            .filter(|call| Some(call.id.as_str()) != asked)
            .flat_map(|call| {
                let elapsed = self.clock.since(call.since);
                let note = Line::raw(Style::Secondary, format!("  {}", duration(elapsed, false)));
                // The spinner stands where the `$` of its finished row will.
                let prefix = format!("{} ", frame(elapsed));
                // Live rows still need screen coordinates, without hanging
                // indents. Finished calls bypass this layout entirely.
                let line = self.call(call, Some(note), &prefix);
                layout(&line.text(), "", "", width, 0)
                    .0
                    .into_iter()
                    .map(|text| Line::raw(Style::Secondary, text))
            })
            .collect();
        // Calls and model activity share the last block, set apart from
        // the transcript above. Tool execution alone has no activity row.
        match self.doing() {
            Some(doing) => {
                if self.printed || !self.out.is_empty() {
                    top.push(Line(Vec::new()));
                }
                top.extend(calls);
                top.push(doing);
            }
            None if !calls.is_empty() => {
                if self.last.is_some_and(|last| last != Row::Text) {
                    top.push(Line(Vec::new()));
                }
                top.extend(calls);
            }
            None => {}
        }
        // A question or confirmation is set apart as the turn it starts
        // will be; the prompt is framed by its own rules.
        if !framed && (self.printed || !self.out.is_empty() || !top.is_empty()) {
            top.push(Line(Vec::new()));
        }
        let (mut rows, mut row, column) = if let Some(confirm) = &self.confirm {
            let question = Line::raw(Style::Accent, "? ".into())
                .and(Style::Plain, safe(&confirm.question))
                .clip(width);
            let keys = ["y goes ahead", "n or esc keeps things as they are"];
            let keys = Line::parts(keys.map(|key| (Style::Accent, key.into()))).clip(width);
            let column = columns(&keys.text());
            (vec![question, keys], 1, column)
        } else if let Some(ask) = self.asking.front() {
            let mut rows = Vec::new();
            if ask.live {
                rows.extend(self.request(ask));
            }
            let keys = ["y runs it once", "n declines", "esc cancels the turn"];
            let keys = Line::parts(keys.map(|key| (Style::Accent, key.into()))).clip(width);
            let column = columns(&keys.text());
            rows.push(keys);
            let row = rows.len() - 1;
            (rows, row, column)
        } else {
            // One blank row always sets the input off from what is above it.
            let mut rows = vec![Line(Vec::new()), self.rule()];
            rows.extend(self.pending.iter().map(|text| self.waiting(text)));
            let waiting = rows.len() - 2;
            let prompt = &self.prompt;
            let (prompt, row, column) = layout(&prompt.text, "", "", width, prompt.cursor);
            rows.extend(prompt.into_iter().map(|text| Line::raw(Style::Plain, text)));
            // Only working descendants stay below input; /session ID/NAME
            // still opens either a working or an idle child.
            let agents = self.agents.iter().filter(|(_, busy)| *busy);
            let count = agents.clone().count();
            if self.pick.is_none() && count > 0 {
                // The bottom rule is not in `rows` yet.
                let available = height.saturating_sub(rows.len() + reserved + 1).min(4);
                let show = available.saturating_sub(usize::from(count > available));
                for (name, _) in agents.take(show) {
                    rows.push(
                        Line::raw(
                            Style::Secondary,
                            format!("working · /session {}", safe(name)),
                        )
                        .clip(width),
                    );
                }
                if available > show {
                    rows.push(
                        Line::raw(
                            Style::Secondary,
                            format!("{} more agents · /session", count - show),
                        )
                        .clip(width),
                    );
                }
            }
            // The list sits under the prompt, in what room there is; while
            // it is open the status line is hidden and the list takes its row.
            if let Some(pick) = &self.pick {
                let room = height
                    .saturating_sub(rows.len() + reserved + 1)
                    .min(height / 2);
                rows.extend(pick.rows(width, room.max(2)));
            }
            rows.push(self.rule());
            (rows, row + waiting + 2, column)
        };
        // Keep the cursor row and the status in view; drop from the top.
        let room = height.saturating_sub(reserved).max(1);
        if rows.len() > room {
            let start = row.saturating_sub(room - 1).min(rows.len() - room);
            rows = rows.split_off(start);
            rows.truncate(room);
            row -= start;
        }
        let keep = room.saturating_sub(rows.len());
        let top = top.split_off(top.len().saturating_sub(keep));
        let row = row + top.len();
        let mut lines = top;
        lines.extend(rows);
        if status == 1 {
            lines.extend((gap == 1).then(|| Line(Vec::new())));
            lines.push(self.status(width));
        }
        (lines, row, column)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        conversation::{Call as ToolCall, ToolResult},
        executor::ShellCall,
        session::Attempt,
        ui::prompt::INPUT_LIMIT,
        usage::{Speed, Usage},
    };
    /// The rule an approval in these tests names.
    const WHY: &str = "no shell rule matches: ask";

    fn state() -> State {
        State::new(
            Meta {
                head: "fast".into(),
                described: true,
                ..Meta::default()
            },
            Clock::test(None),
        )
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
    fn texts(lines: &[Line]) -> Vec<String> {
        lines.iter().map(Line::text).collect()
    }
    fn environment(argv: &[&str]) -> crate::executor::Argv {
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
                description: String::new(),
                cwd: "/fixture".into(),
                environment: environment(&["/bin/sh", "-c"]),
                timeout_s: 1,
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

    #[test]
    fn a_prompt_sent_during_a_turn_waits_and_enters_where_it_can() {
        let mut ui = state();
        ui.width = 30;
        ui.user("first");
        ui.take();
        // The UI queues it; it shows above the prompt, not in the scrollback.
        assert_eq!(
            press(&mut ui, "second\nline\r"),
            Action::Send("second\nline".into())
        );
        ui.queued("second\nline");
        let (live, _, _) = ui.live(10);
        let rule = rule(&ui);
        assert_eq!(texts(&live)[..3], ["", rule.as_str(), "» second …"]);
        // The turn takes it: it enters the conversation in order.
        ui.entered("second\nline");
        assert_eq!(
            texts(&ui.take()),
            ["", "second", "line"],
            "set apart like a sent prompt"
        );
        let (live, _, _) = ui.live(10);
        assert!(!texts(&live).iter().any(|line| line.starts_with('»')));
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
        let (live, _, _) = ui.live(10);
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
    fn only_working_children_are_below_input_without_moving_its_cursor() {
        let mut ui = state();
        ui.meta.id = "parent".into();
        ui.agents = vec![
            ("parent/draft".into(), false),
            ("parent/review".into(), true),
        ];
        let (rows, row, column) = ui.live(8);
        let rule = rule(&ui);
        let rows = texts(&rows);
        assert_eq!(rows[..3], ["", rule.as_str(), ""]);
        assert!(rows[3].starts_with("working · /session parent/review"));
        assert_eq!((row, column), (2, 0));
        for height in 1..8 {
            let (rows, row, _) = ui.live(height);
            assert!(rows.len() <= height);
            assert!(row < rows.len());
        }
        ui.select();
        assert!(ui.agents.is_empty());
    }

    #[test]
    fn idle_children_leave_no_footer_or_overflow() {
        let mut ui = state();
        let (without_agents, _, _) = ui.live(8);
        ui.agents = (0..10).map(|i| (format!("parent/{i}"), false)).collect();
        let (rows, _, _) = ui.live(8);
        assert_eq!(texts(&rows), texts(&without_agents));
    }

    #[test]
    fn agent_footer_overflow_counts_only_working_children() {
        let mut ui = state();
        ui.agents = (0..10)
            .map(|i| (format!("parent/{i}"), i % 2 == 1))
            .collect();
        let (rows, row, column) = ui.live(8);
        let rule = rule(&ui);
        assert_eq!(
            texts(&rows)[..5],
            [
                "",
                rule.as_str(),
                "",
                "working · /session parent/1",
                "working · /session parent/3",
            ]
        );
        assert_eq!((row, column), (2, 0));
        for (_, busy) in &mut ui.agents {
            *busy = false;
        }
        let (rows, _, _) = ui.live(8);
        assert!(!texts(&rows).iter().any(|line| line.contains("/session")));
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
    /// The open list's rows under the prompt, the count first.
    fn listed(state: &State) -> Vec<String> {
        state.listed().unwrap()
    }
    fn rule(state: &State) -> String {
        state.rule().text()
    }
    fn items(names: &[&str], current: &str) -> Vec<Item> {
        (names.iter())
            .map(|name| Item {
                value: name.to_string(),
                label: name.to_string(),
                detail: String::new(),
                current: *name == current,
            })
            .collect()
    }

    #[test]
    fn typing_slash_opens_the_commands_and_each_letter_filters_them() {
        let mut ui = state();
        press(&mut ui, "/");
        let rows = listed(&ui);
        assert_eq!(rows[0], format!("{0}/{0}", usages().count()));
        press(&mut ui, "r");
        let rows = listed(&ui);
        assert!(rows[1].starts_with("›   rewind"), "{rows:?}");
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
        assert_eq!(rows[0], format!("{0}/{0}", usages().count()));
        assert!(rows[1].starts_with("›   new [TEXT]      start a new session"));
        press(&mut ui, "n");
        let rows = listed(&ui);
        assert!(rows[1].starts_with("›   new [TEXT]"), "{rows:?}");
        assert!(rows[2].starts_with("    name [TEXT]"), "{rows:?}");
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
        state.pick.is_none()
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
                "3/3",
                "    GLM 5.3 Flash",
                "› * MiMo V2.6 Flash",
                "    MiMo V2.6 Pro [EXPENSIVE]"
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
        let (live, row, _) = ui.live(4);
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
        ui.confirm("profile far: re-reads ~1000 tokens".into(), command);
        assert!(listed_closed(&ui), "the question replaces the list");
        let (live, _, _) = ui.live(10);
        let shown = texts(&live);
        assert_eq!(
            shown[shown.len() - 4..shown.len() - 2],
            [
                "? profile far: re-reads ~1000 tokens",
                "y goes ahead · n or esc keeps things as they are"
            ]
        );
        // Other keys and pastes do nothing; n, Esc, or Ctrl-C drop it.
        assert_eq!(press(&mut ui, "x"), Action::None);
        ui.paste(Some("y"));
        assert_eq!(ui.prompt.text, "/profile ");
        assert_eq!(press(&mut ui, "n"), Action::None);
        assert_eq!(ui.confirm, None);
        assert_eq!(press(&mut ui, "n"), Action::None, "the prompt again");
        for no in ["\x1b", "n"] {
            let command = Command {
                name: "profile",
                arg: Some("far".into()),
            };
            ui.confirm("costs".into(), command);
            press(&mut ui, no);
            assert_eq!(ui.confirm, None);
        }
        let command = Command {
            name: "profile",
            arg: Some("far".into()),
        };
        ui.confirm("costs".into(), command);
        let Action::Confirmed(command) = press(&mut ui, "y") else {
            panic!("y goes ahead");
        };
        assert_eq!(command.arg.as_deref(), Some("far"));
    }

    #[test]
    fn tab_on_a_snippet_word_replaces_it_and_leaves_other_tabs_alone() {
        let tmp = crate::test_support::tempdir();
        std::fs::write(tmp.path().join("review.md"), "review it\n").unwrap();
        std::fs::write(tmp.path().join("review.txt"), "text").unwrap();
        let mut ui = state();
        ui.meta.snippets = vec![tmp.path().to_path_buf()];
        ui.meta.cwd = tmp.path().to_path_buf();
        // One match expands, the words around it stay.
        let tab = |ui: &mut State, keys: &str| {
            let Action::Snippet(start, path, room, runs) = press(ui, keys) else {
                panic!("expected one snippet");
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
        assert_eq!(rows[0], "2/2");
        assert!(
            rows[1].starts_with("›   review.md  "),
            "the file's path follows"
        );
        press(&mut ui, ".t");
        assert!(listed(&ui)[1].starts_with("›   review.txt"));
        super::tests::tab(&mut ui);
        assert_eq!(ui.prompt.text, "see $review.txt");
        ui.prompt.set("$".into());
        super::tests::tab(&mut ui);
        assert_eq!(listed(&ui)[0], "2/2", "a bare `$` lists them all");
        let Action::Snippet(start, path, _, _) = press(&mut ui, "\r") else {
            panic!("Enter expands the choice");
        };
        assert_eq!((start, path), (0, tmp.path().join("review.md")));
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
        assert_eq!(texts(&lines), ["bold and code", "# Heading", "raw **x**"]);
        assert_eq!(
            lines[0].0,
            [
                (Style::Bold, "bold".into()),
                (Style::Plain, " and ".into()),
                (Style::Accent, "code".into()),
            ]
        );
        // A heading keeps its `#`s, so its level is still there to read.
        assert_eq!(lines[1].0, [(Style::Accent, "# Heading".into())]);
        assert_eq!(lines[2].0, [(Style::Accent, "raw **x**".into())]);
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
        assert_eq!(texts(&open), ["still code"]);
        ui.update(Event::Text {
            content: "plain\n".into(),
        });
        let next = ui.take();
        assert_eq!(texts(&next), ["plain"]);
        assert_eq!(next[0].0, [(Style::Plain, "plain".into())]);
    }

    #[test]
    fn streamed_text_commits_full_rows_and_keeps_one_live() {
        let mut ui = state();
        ui.width = 11;
        ui.update(Event::Text {
            content: "hello wor".into(),
        });
        assert!(ui.take().is_empty());
        ui.update(Event::Text {
            content: "ld and more\nnext is a ".into(),
        });
        assert_eq!(texts(&ui.take()), ["hello world and more"]);
        ui.update(Event::Text {
            content: "longer row".into(),
        });
        let (live, _, _) = ui.live(10);
        assert_eq!(texts(&live[..2]), ["next is a ", "longer row"]);
        let mut message = Message::text(Role::Assistant, "hello world and more\nnext".into());
        message.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"seq 4","description":"print 1..4"}"#.into(),
        ));
        say(&mut ui, message);
        assert_eq!(
            texts(&ui.take()),
            ["next is a longer row"],
            "streamed text is not printed twice"
        );
        ui.width = 40;
        let (live, _, _) = ui.live(10);
        assert_eq!(
            texts(&live[..3]),
            ["⢄ print 1..4  0s", "", rule(&ui).as_str()],
            "a running call has no model activity row; one blank line sets \
the prompt apart"
        );
        let result = ToolResult {
            exit_code: Some(0),
            artifact: Some("tool-3.bin".into()),
            ..ToolResult::new(crate::conversation::Status::Exited)
        };
        let text = "exit 0\n\na\nb\nc\nd\n".into();
        say(&mut ui, Message::tool("one".into(), result, text));
        let lines = ui.take();
        assert_eq!(
            texts(&lines),
            ["$ print 1..4"],
            "`$` leads, then the description; no output is printed"
        );
        assert!(
            lines[0]
                .0
                .iter()
                .all(|(style, _)| *style == Style::Secondary),
            "success is quiet: all of it in secondary"
        );
        say(&mut ui, Message::text(Role::Assistant, String::new()));
        let mut call = Message::text(Role::Assistant, String::new());
        call.tool_calls.push(ToolCall::shell(
            "two".into(),
            format!(
                r#"{{"command":"false","description":"{}"}}"#,
                "x".repeat(80)
            ),
        ));
        say(&mut ui, call);
        let failed = ToolResult {
            exit_code: Some(1),
            ..ToolResult::new(crate::conversation::Status::Exited)
        };
        ui.width = 30;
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
        ui.width = 34;
        finish(&mut ui, Err(Error::new("Cancelled")), 0);
        let lines = ui.take();
        assert_eq!(texts(&lines), ["cancelled · 0.0s"]);
        assert_eq!(
            lines[0]
                .0
                .iter()
                .map(|(style, _)| *style)
                .collect::<Vec<_>>(),
            [Style::Accent, Style::Secondary, Style::Accent],
            "accent but for the separators"
        );
        assert_eq!(ui.activity, None);
    }

    #[test]
    fn model_activity_is_hidden_while_only_calls_run() {
        let mut ui = state();
        ui.width = 60;
        begin(&mut ui);
        ui.since = Some(ui.clock.now());
        ui.update(Event::Requested);
        ui.update(Event::Generating);
        ui.update(Event::Reasoning {
            content: "which file?".into(),
            elapsed_ms: 0,
        });
        let mut reply = Message::text(Role::Assistant, String::new());
        reply.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"ls","description":"list"}"#.into(),
        ));
        say(&mut ui, reply);
        let rows = texts(&ui.live(20).0);
        assert!(rows.iter().any(|row| row == "⢄ list  0s"), "{rows:?}");
        assert!(
            !rows.iter().any(|row| row.contains("ctrl-c cancels")),
            "{rows:?}"
        );
        assert!(!rows.iter().any(|row| row.contains("thinking")), "{rows:?}");
    }

    #[test]
    fn one_blank_line_separates_turns_prompts_and_activity() {
        let mut ui = state();
        ui.width = 60;
        ui.activity = Some("working");
        ui.since = Some(ui.clock.now());
        ui.update(Event::Requested);
        assert_eq!(texts(&ui.live(20).0)[0], "⢄ requested 0s · ctrl-c cancels");
        ui.user("go");
        for (event, label) in [
            (Event::Requested, "requested"),
            (Event::Generating, "generating"),
        ] {
            ui.update(event);
            let (live, _, _) = ui.live(20);
            assert_eq!(live[0].text(), "");
            assert!(live[1].text().starts_with(&format!("⢄ {label} 0s")));
            assert_eq!(live[2].text(), "");
            assert_eq!(live[3].text(), rule(&ui));
        }
        assert_eq!(texts(&ui.take()), ["go"]);
        assert_eq!(ui.live(20).0[0].text(), "", "also after printing");
        ui.activity = None;
        ui.model_stopped();
        say(&mut ui, Message::text(Role::Assistant, "done".into()));
        assert_eq!(texts(&ui.take()), ["", "done"]);
        let rule = rule(&ui);
        assert_eq!(texts(&ui.live(20).0)[..2], ["", rule.as_str()]);
        ui.user("again");
        assert_eq!(texts(&ui.take()), ["", "again"]);
    }

    #[test]
    fn the_spinner_turns_as_the_turns_time_runs() {
        let mut ui = state();
        ui.width = 60;
        ui.activity = Some("working");
        ui.since = Some(ui.clock.now());
        ui.update(Event::Requested);
        let row = |ui: &State| texts(&ui.live(20).0)[0].clone();
        let mut frames = Vec::new();
        for _ in 0..9 {
            frames.push(row(&ui).chars().next().unwrap());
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
        assert_eq!(row(&ui), "⡠ requested 1s · ctrl-c cancels");
    }

    #[test]
    fn requested_changes_to_generating_and_stays_visible_through_text() {
        let mut ui = state();
        ui.width = 60;
        begin(&mut ui);
        ui.since = Some(ui.clock.now());
        assert!(ui.doing().is_none(), "a busy turn is not a model request");
        ui.update(Event::Requested);
        assert_eq!(
            ui.doing().unwrap().text(),
            "⢄ requested 0s · ctrl-c cancels"
        );
        ui.clock.advance(Duration::from_secs(1));
        ui.update(Event::Generating);
        ui.update(Event::Reasoning {
            content: "hidden thought".into(),
            elapsed_ms: 1000,
        });
        assert_eq!(
            ui.doing().unwrap().text(),
            "⡐ generating 1s · ctrl-c cancels"
        );
        assert!(
            ui.take().is_empty(),
            "reasoning never enters the transcript"
        );
        ui.update(Event::Text {
            content: "the answer".into(),
        });
        let rows = texts(&ui.live(20).0);
        assert!(rows.iter().any(|row| row == "the answer"));
        assert!(
            rows.iter()
                .any(|row| row == "⡐ generating 1s · ctrl-c cancels")
        );
        attempt(&mut ui, Attempt::default());
        assert!(ui.doing().is_none());
        say(&mut ui, Message::text(Role::Assistant, "the answer".into()));
        assert_eq!(texts(&ui.take()), ["the answer"]);
        // Replay never reconstructs a request from reasoning or a busy turn.
        let mut ui = state();
        let mut message = Message::text(Role::Assistant, "answer".into());
        message.reasoning = Some("hidden thought".into());
        replay(&mut ui, &[message]);
        assert_eq!(texts(&ui.take()), ["answer"]);
        assert!(ui.doing().is_none());
    }

    #[test]
    fn tool_only_generation_ends_before_tools_and_retry_backoff() {
        let mut ui = state();
        begin(&mut ui);
        ui.update(Event::Requested);
        ui.update(Event::Generating); // Tool arguments, without any text/reasoning.
        assert!(ui.doing().unwrap().text().contains("generating"));
        attempt(&mut ui, Attempt::default());
        assert!(ui.doing().is_none());
        let mut reply = Message::text(Role::Assistant, String::new());
        reply.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"ls","description":"list"}"#.into(),
        ));
        say(&mut ui, reply);
        assert!(ui.doing().is_none());
        assert!(texts(&ui.live(20).0).iter().any(|row| row == "⢄ list  0s"));
        say(
            &mut ui,
            Message::tool(
                "one".into(),
                ToolResult::new(crate::conversation::Status::Exited),
                String::new(),
            ),
        );
        assert!(
            ui.doing().is_none(),
            "tool completion is not request submission"
        );
        ui.update(Event::Requested);
        assert!(ui.doing().unwrap().text().contains("requested"));
        attempt(
            &mut ui,
            Attempt {
                retry_ms: Some(500),
                ..Attempt::default()
            },
        );
        ui.clock.advance(Duration::from_millis(500));
        assert!(ui.doing().is_none(), "retry delay is not generation");
        ui.update(Event::Requested);
        assert!(ui.doing().unwrap().text().contains("requested"));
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
            assert!(ui.doing().is_none());
            ui.update(Event::Generating);
            assert!(
                ui.doing().is_none(),
                "late output cannot revive a stopped request"
            );
        }
    }

    #[test]
    fn one_blank_line_sets_a_call_block_apart_from_the_reply_text() {
        let mut ui = state();
        ui.width = 60;
        let mut reply = Message::text(Role::Assistant, "looking".into());
        for id in ["one", "two"] {
            reply.tool_calls.push(ToolCall::shell(
                id.into(),
                r#"{"command":"true","description":"run"}"#.into(),
            ));
        }
        let result = || ToolResult {
            exit_code: Some(0),
            ..ToolResult::new(crate::conversation::Status::Exited)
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
            ["go", "", "looking", "$ run", "$ run", "done"],
            "calls are plain rows like reply text; the user's message is set apart"
        );
        // A call block still ends the turn with nothing after it.
        let mut ui = state();
        ui.width = 60;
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
    fn only_running_calls_have_an_animated_spinner() {
        let mut ui = state();
        ui.width = 60;
        ui.since = Some(ui.clock.now());
        for (id, tool) in [("one", "shell"), ("two", "mcp"), ("three", "agent")] {
            ui.calls.push(Call {
                id: id.into(),
                description: "run".into(),
                command: "true".into(),
                input: None,
                output: None,
                view: false,
                tool,
                since: ui.clock.now(),
            });
        }
        assert_eq!(
            texts(&ui.live(20).0)[..3],
            ["⢄ run  0s", "⢄ mcp run  0s", "⢄ agent run  0s"]
        );
        for width in 2..=24 {
            ui.width = width;
            for prefix in ["⢄ ", "$ "] {
                assert_eq!(
                    ui.call(&ui.calls[0], None, prefix).text(),
                    format!("{prefix}run")
                );
            }
        }
        ui.width = 60;
        ui.clock.advance(Duration::from_millis(125));
        assert_eq!(ui.tick(), Some((0, 1)));
        assert_eq!(
            texts(&ui.live(20).0)[..3],
            ["⢂ run  0s", "⢂ mcp run  0s", "⢂ agent run  0s"]
        );
        let result = ToolResult {
            exit_code: Some(0),
            ..ToolResult::new(crate::conversation::Status::Exited)
        };
        say(
            &mut ui,
            Message::tool("one".into(), result, "exit 0".into()),
        );
        assert_eq!(texts(&ui.take()), ["$ run"]);
        assert_eq!(
            texts(&ui.live(20).0)[..2],
            ["⢂ mcp run  0s", "⢂ agent run  0s"]
        );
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
        ui.meta.described = false;
        let mut message = Message::text(Role::Assistant, String::new());
        message.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"true"}"#.into(),
        ));
        say(&mut ui, message);
        for text in ["a\tb", "a中b", "a\x1bb", "a\u{202e}b"] {
            ui.calls[0].command = text.into();
            for width in 2..=24 {
                ui.width = width;
                for prefix in ["⢄ ", "$ "] {
                    let line = ui.call(&ui.calls[0], None, prefix);
                    assert_eq!(line.text(), format!("{prefix}{}", safe(text)));
                    assert!(!line.text().contains(crate::text::moves));
                }
            }
        }
        ui.width = 60;
        ui.calls[0].command = "a\x1bb".into();
        assert_eq!(ui.call(&ui.calls[0], None, "⢄ ").text(), "⢄ a\\u{1b}b");
    }

    #[test]
    fn literal_commands_are_shown_when_descriptions_are_off() {
        let mut ui = state();
        ui.meta.described = false;
        ui.width = 40;
        let mut message = Message::text(Role::Assistant, String::new());
        message.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"for w in top\ndo echo w\ndone","description":"hidden"}"#.into(),
        ));
        say(&mut ui, message);
        let (live, _, _) = ui.live(10);
        assert_eq!(
            texts(&live)[0],
            "⢄ for w in top …  0s",
            "a literal command shows its first line, never the description"
        );
        let result = ToolResult {
            exit_code: Some(0),
            artifact: Some("tool-1.bin".into()),
            ..ToolResult::new(crate::conversation::Status::Exited)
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
        ui.meta.described = false;
        ui.width = 20;
        let mut message = Message::text(Role::Assistant, String::new());
        message.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"git commit -m 'fix the long thing'","description":"hidden"}"#.into(),
        ));
        say(&mut ui, message);
        let (live, _, _) = ui.live(10);
        assert_eq!(
            texts(&live)[..3],
            ["⢄ git commit -m 'fi", "x the long thing'  ", "0s"],
            "live screen rows have no injected indentation or metadata row"
        );
    }

    #[test]
    fn finished_tool_logs_are_single_lines_at_every_screen_width() {
        for width in [1, 2, 20, 40, 80] {
            for tool in ["shell", "mcp", "agent"] {
                let mut ui = state();
                ui.width = width;
                let call = Call {
                    id: "one".into(),
                    tool,
                    description:
                        "Check phase-event transport compatibility and tool-output detection."
                            .into(),
                    command: "true".into(),
                    input: None,
                    output: None,
                    view: false,
                    since: ui.clock.now(),
                };
                let result = ToolResult {
                    exit_code: Some(0),
                    elapsed_ms: Some(100),
                    ..ToolResult::new(crate::conversation::Status::Exited)
                };
                ui.result(&call, &Message::tool("one".into(), result, String::new()));
                let label = if tool == "shell" {
                    String::new()
                } else {
                    format!("{tool} ")
                };
                assert_eq!(
                    texts(&ui.take()),
                    [format!("$ {label}{}  0.1s", call.description)]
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

    #[test]
    fn an_approval_key_counts_only_after_a_quiet_guard() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let key = |ch| Input::Key(Key::new(Code::Char(ch)));
        let mut ui = state();
        let call = Request::Shell(ShellCall {
            tool_call_id: "one".into(),
            command: "true".into(),
            description: String::new(),
            cwd: "/fixture".into(),
            environment: environment(&["/bin/sh", "-c"]),
            timeout_s: 1,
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
            description: String::new(),
            cwd: "/fixture".into(),
            environment: environment(&["/bin/sh", "-c"]),
            timeout_s: 1,
            input: None,
            output: None,
            view: false,
        })
    }

    #[test]
    fn each_approval_notifies_once_and_never_names_the_command() {
        let call = secret_call();
        let asked = |meta: Meta, times: usize| {
            let mut ui = State::new(meta, Clock::test(None));
            let mut written = Vec::new();
            for _ in 0..times {
                ui.ask(&call, None, WHY, Instant::now());
                written.push(ui.take_notification());
                ui.answered();
            }
            assert_eq!(ui.take_notification(), "", "written once");
            written
        };
        let meta = |name: Option<&str>, tmux| Meta {
            notify: true,
            id: "abcd1234".into(),
            name: name.map(Into::into),
            tmux,
            ..Meta::default()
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
        let off = Meta {
            notify: false,
            ..meta(None, true)
        };
        assert_eq!(asked(off, 2), ["", ""]);
    }

    #[test]
    fn the_end_of_a_turn_notifies_once_unless_an_approval_waits() {
        let meta = |name: Option<&str>, tmux, notify| Meta {
            notify,
            id: "abcd1234".into(),
            name: name.map(Into::into),
            tmux,
            ..Meta::default()
        };
        let mut ui = State::new(meta(Some("parser"), false, true), Clock::test(None));
        finish(&mut ui, Ok(Outcome::Completed), 1_000);
        assert_eq!(
            ui.take_notification(),
            "\x07\x1b]777;notify;lh;turn ended (parser)\x07"
        );
        assert_eq!(ui.take_notification(), "", "written once");
        // tmux passes the notification on only wrapped.
        let mut ui = State::new(meta(None, true, true), Clock::test(None));
        finish(&mut ui, Err(Error::new("WorkerFailed")), 1_000);
        assert_eq!(
            ui.take_notification(),
            "\x07\x1bPtmux;\x1b\x1b]777;notify;lh;turn ended (abcd1234)\x07\x1b\\"
        );
        // An approval announced itself already: its turn ends without a
        // second notification, and one answer later the next end does ring.
        let mut ui = State::new(meta(Some("parser"), false, true), Clock::test(None));
        ui.ask(&secret_call(), None, WHY, Instant::now());
        assert!(ui.take_notification().contains("approval waiting"));
        finish(&mut ui, Ok(Outcome::ApprovalRequired), 1_000);
        assert_eq!(ui.take_notification(), "");
        finish(&mut ui, Ok(Outcome::Completed), 1_000);
        assert!(ui.take_notification().contains("turn ended"));
        // Off: nothing at all, not even the bell.
        let mut ui = State::new(meta(Some("parser"), false, false), Clock::test(None));
        finish(&mut ui, Ok(Outcome::Completed), 1_000);
        assert_eq!(ui.take_notification(), "");
    }

    #[test]
    fn a_long_approval_wraps_under_its_own_rows_and_keeps_its_text() {
        let mut ui = state();
        ui.width = 20;
        ui.ask(
            &Request::Shell(ShellCall {
                tool_call_id: "one".into(),
                // Plain text with a wide letter: kept as it is, never as
                // escape bytes; a newline starts a row that hangs under `? `.
                command: "echo \u{4e16}\u{754c}\nsecond line that is long".into(),
                description: String::new(),
                cwd: "/fixture".into(),
                environment: environment(&["/bin/sh", "-c"]),
                timeout_s: 1,
                input: None,
                output: None,
                view: false,
            }),
            None,
            WHY,
            Instant::now(),
        );
        let (live, _, _) = ui.live(40);
        let rows = texts(&live);
        let at = rows.iter().position(|row| row.starts_with("? ")).unwrap();
        // The command's rows: the newline's row hangs, and a row longer than
        // the width wraps, still hanging.
        assert_eq!(
            rows[at..at + 3],
            [
                "? echo \u{4e16}\u{754c}",
                "  second line that ",
                "  is long"
            ]
        );
        // Nothing is lost: the rows rebuild the text apart from the width.
        let rebuilt: String = rows[at..(at + 8)]
            .iter()
            .map(|row| {
                row.strip_prefix("? ")
                    .or_else(|| row.strip_prefix("  "))
                    .unwrap_or(row)
            })
            .collect::<Vec<_>>()
            .join("");
        assert!(rebuilt.starts_with("echo \u{4e16}\u{754c}second line that is long"));
        assert!(rebuilt.contains("environment /bin/sh -c · cwd /fixture · timeout 1s"));
        assert!(rebuilt.ends_with("no shell rule matches: ask"));
    }

    #[test]
    fn an_approval_shows_the_calls_description_above_its_details() {
        let shown = |described: bool, description: &str| {
            let mut ui = state();
            ui.meta.described = described;
            ui.ask(
                &Request::Shell(ShellCall {
                    tool_call_id: "one".into(),
                    command: "curl -H 'token: synthetic'".into(),
                    description: description.into(),
                    cwd: "/fixture".into(),
                    environment: environment(&["/bin/sh", "-c"]),
                    timeout_s: 1,
                    input: None,
                    output: None,
                    view: false,
                }),
                None,
                WHY,
                Instant::now(),
            );
            let (live, _, _) = ui.live(40);
            texts(&live)
        };
        // The command stays the first row, because an approval is about what
        // runs; the description says what it is for, escaped like any text.
        let rows = shown(true, "fetch the build log\x1b[2J");
        let command = rows.iter().position(|row| row.starts_with("? ")).unwrap();
        assert_eq!(
            rows[command..(command + 3)],
            [
                "? curl -H 'token: synthetic'",
                "  fetch the build log\\u{1b}[2J",
                "  environment /bin/sh -c · cwd /fixture · timeout 1s",
            ]
        );
        // No description, or one the user does not read: no row either way.
        for rows in [shown(true, ""), shown(false, "fetch the build log")] {
            let command = rows.iter().position(|row| row.starts_with("? ")).unwrap();
            assert_eq!(
                rows[command + 1].as_str(),
                "  environment /bin/sh -c · cwd /fixture · timeout 1s"
            );
        }
    }

    #[test]
    fn approvals_queue_in_order_and_name_the_child_that_asks() {
        let start = Instant::now();
        let mut ui = state();
        let call = |command: &str| {
            Request::Shell(ShellCall {
                tool_call_id: "one".into(),
                command: command.into(),
                description: String::new(),
                cwd: "/fixture".into(),
                environment: environment(&["/bin/sh", "-c"]),
                timeout_s: 1,
                input: None,
                output: None,
                view: false,
            })
        };
        ui.ask(&call("first"), None, WHY, start);
        ui.ask(&call("second"), Some("w"), WHY, start);
        // The question and its details.
        let shown = |ui: &State| {
            let rows = texts(&ui.live(10).0);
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
        assert_eq!(
            shown(&ui),
            [
                "? second",
                "  child w · environment /bin/sh -c · cwd /fixture · timeout 1s"
            ]
        );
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
        assert_eq!(texts(&ui.take()), ["a\\u{1b}[2J\\u{202e}b    c"]);
        ui.ask(
            &Request::Shell(ShellCall {
                tool_call_id: "one".into(),
                command: "echo \x1b[2J\u{200b}\n\t".into(),
                description: String::new(),
                cwd: "/fixture".into(),
                environment: environment(&["/bin/sh", "-c"]),
                timeout_s: 1,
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
            "the question stays out of the scrollback"
        );
        let (live, row, _) = ui.live(10);
        // The command keeps its own newlines, escapes only what must be,
        // and its later rows hang under the `? `.
        assert_eq!(
            texts(&live[..6]),
            [
                "",
                "? echo \\u{1b}[2J\u{200b}",
                "      ",
                "  environment /bin/sh -c · cwd /fixture · timeout 1s",
                "  no shell rule matches: ask",
                "y runs it once · n declines · esc cancels the turn",
            ]
        );
        assert_eq!(row, 5);
        ui.answered();
        assert!(ui.take().is_empty());
        let (live, _, _) = ui.live(10);
        let rule = rule(&ui);
        assert_eq!(
            texts(&live[..2]),
            ["", rule.as_str()],
            "no hint while the turn runs"
        );
        // Too tall for half the terminal: the scrollback keeps all of it.
        ui.answered();
        ui.height = 6;
        ui.ask(
            &Request::Shell(ShellCall {
                tool_call_id: "two".into(),
                command: "cat".into(),
                description: String::new(),
                cwd: "/fixture".into(),
                environment: environment(&["ssh", "-T", "box 1"]),
                timeout_s: 1,
                input: Some(crate::executor::Input {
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
        assert_eq!(
            texts(&ui.take()),
            [
                "? cat",
                "  environment ssh -T 'box 1' · cwd /fixture · timeout 1s · input list: 4 bytes",
                "  no shell rule matches: ask",
            ]
        );
        let (live, row, _) = ui.live(6);
        assert_eq!(
            live[row].text(),
            "y runs it once · n declines · esc cancels the turn"
        );
    }

    #[test]
    fn the_startup_line_is_set_apart_from_the_first_row_it_gets() {
        // Nothing shows when the line prints: it stands alone, and the row
        // that comes later is set apart from it.
        let mut ui = state();
        ui.width = 60;
        assert!(!ui.startup());
        assert!(texts(&ui.take()).is_empty());
        ui.user("hi");
        assert_eq!(texts(&ui.take()), ["", "hi"]);
        ui.user("again");
        assert_eq!(texts(&ui.take()), ["", "again"]);
        // Records already show: the line carries the blank, and the
        // transcript under it starts flush.
        let mut ui = state();
        ui.width = 60;
        replay(&mut ui, &[Message::text(Role::User, "go".into())]);
        assert!(ui.startup());
        assert_eq!(texts(&ui.take()), ["go"]);
    }

    #[test]
    fn live_area_fits_the_terminal_and_status_reports_usage() {
        let mut ui = state();
        ui.width = 20;
        ui.prompt.set("line\n".repeat(30));
        let (live, row, column) = ui.live(8);
        assert_eq!(live.len(), 8);
        assert_eq!((row, column), (6, 0), "cursor row stays above the status");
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
        assert_eq!(ui.status(80).text(), "fast · 1.1k/10k ctx · ~$0.0012");
        // The name leads, padded, and survives when nothing else does.
        ui.meta.name = Some("parser".into());
        assert_eq!(
            ui.status(80).text(),
            " parser  · fast · 1.1k/10k ctx · ~$0.0012"
        );
        assert_eq!(ui.status(80).0[0], (Style::Name, " parser ".into()));
        assert_eq!(ui.status(9).text(), " parser ");
        ui.meta.name = None;
        ui.meta.head = "work high".into();
        ui.activity = Some("working");
        ui.meta.http = true;
        assert_eq!(
            ui.status(41).text(),
            "1.1k/10k ctx · ~$0.0012 · HTTP allowed",
            "the activity is not on the status line"
        );
        let status = ui.status(30);
        assert_eq!(status.text(), "1.1k/10k ctx · HTTP allowed");
        assert_eq!(status.0[1], (Style::Secondary, " · ".into()));
        assert_eq!(status.0[2], (Style::Accent, "HTTP allowed".into()));
        assert_eq!(ui.status(4).text(), "HTTP");

        ui.width = 80;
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
        let end = "3.2s · 850 in, 2.5k out · 800/s enc, ~5.3/s dec · ~$0.00585";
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
        ui.since = Some(ui.clock.now());
        ui.update(Event::Requested);
        assert_eq!(ui.status(80).text(), "work high · HTTP allowed");
        ui.clock.advance(Duration::from_secs(75));
        ui.prompt.set(String::new());
        let (live, _, _) = ui.live(10);
        assert_eq!(live[0].text(), "");
        assert_eq!(live[1].text(), "⡠ requested 1m15s · ctrl-c cancels");
        assert_eq!(live[live.len() - 3].text(), "", "the busy prompt is blank");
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
            ["ok", "1.2s · 1k in, 100 out, 700 cached"],
            "the cached part sits with the prompt it breaks down"
        );
    }

    #[test]
    fn a_turn_another_view_runs_shows_as_running_until_it_ends() {
        let mut ui = state();
        ui.width = 60;
        // A followed `Started` with no `Done` is a turn another view runs,
        // timed from the clock the record carries.
        ui.followed(vec![Record::Started {
            at_ms: ui.clock.wall_ms(),
        }]);
        assert_eq!(ui.activity, Some("working"));
        assert!(ui.following);
        ui.clock.advance(Duration::from_secs(75));
        assert!(
            ui.doing().is_none(),
            "Started alone does not prove a model request"
        );
        ui.update(Event::Requested);
        assert_eq!(
            ui.doing().unwrap().text(),
            "⡠ requested 1m15s · ctrl-c cancels"
        );
        // A record that does not end it leaves it running.
        say(&mut ui, Message::text(Role::Assistant, "hi".into()));
        assert!(ui.following);
        // Its own `Done` ends it, and so does a writer that died.
        ui.followed(vec![Record::done(&Ok(Outcome::Completed), 1000)]);
        assert_eq!(ui.activity, None);
        assert!(!ui.following);
        ui.followed(vec![Record::Started {
            at_ms: ui.clock.wall_ms(),
        }]);
        assert!(ui.following);
        ui.unfollowed();
        assert_eq!(ui.activity, None);
        // A turn that ends in the same read never shows as running.
        ui.followed(vec![
            Record::Started {
                at_ms: ui.clock.wall_ms(),
            },
            Record::done(&Ok(Outcome::Completed), 1000),
        ]);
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
        assert_eq!(duration(at(3_725_000), false), "1h02m");
    }

    #[test]
    fn a_dropped_reply_says_so_and_its_retry_shows_whole() {
        let mut ui = state();
        ui.width = 40;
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
            failure: crate::session::Failure {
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
    fn the_empty_prompt_shows_no_placeholder() {
        let mut ui = state();
        let (live, row, column) = ui.live(10);
        assert_eq!(live[2].text(), "", "an empty prompt is blank");
        assert_eq!((row, column), (2, 0));
        press(&mut ui, "hi");
        let (live, _, _) = ui.live(10);
        assert_eq!(live[2].text(), "hi");
        press(&mut ui, "\x08\x08");
        let (live, _, _) = ui.live(10);
        assert_eq!(live[2].text(), "", "erasing brings the blank prompt back");
        press(&mut ui, "hi\r");
        let (live, _, _) = ui.live(10);
        assert_eq!(live[2].text(), "", "a sent prompt is blank again");
        ui.note("a note");
        assert_eq!(texts(&ui.take()), ["a note"]);
        let (live, _, _) = ui.live(10);
        let rule = rule(&ui);
        // The bottom rule sets the status off from the input.
        assert_eq!(texts(&live), ["", rule.as_str(), "", rule.as_str(), "fast"]);
    }

    #[test]
    fn a_newline_row_has_no_indent() {
        let mut ui = state();
        ui.prompt.set("ab\ncd".into());
        let (live, row, column) = ui.live(10);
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
        assert!(ui.take_repaint());
        assert_eq!(ui.take().last().unwrap().text(), "a2");
        // The two last prompts were dropped: their rows are not added to the
        // old transcript, and the draw is told to replace the screen.
        messages.truncate(3);
        replay(&mut ui, &messages);
        assert!(ui.take_repaint());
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
        viewed.files = vec![crate::media::Media {
            kind: crate::media::Kind::Png,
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
}
