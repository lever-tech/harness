//! Pure UI state: the prompt, `:` commands, and the lines a turn adds to the
//! scrollback. Nothing here touches the terminal.
use super::{
    command::{Command, entries, parse, usages},
    input::{Code, Input, Key},
    line::{Line, Style, clip, layout, plural, safe, tokens},
    pick::{Item, Kind, Pick},
    prompt::{INPUT_LIMIT, Prompt, clean},
    snippet,
    width::columns,
};
use crate::{
    clock::Clock,
    conversation::{self, Message, Role, Tool},
    error::{Error, Fact, Result},
    policy::Approval,
    session::{History, Record},
    text::Choice,
    turn::{Event, Outcome, Request},
    usage::{Rate, UsageTotal},
};
use serde_json::Value;
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::mpsc::{SyncSender, TrySendError},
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
    Run(Command),
    /// List the choices for `:NAME`'s argument, filtered by the text.
    Pick(&'static str, String),
    /// The user said yes to the command's cost.
    Confirmed(Command),
    /// Edit the prompt in `$VISUAL` or `$EDITOR`.
    Edit,
    /// Replace the `$` word from this start to the cursor with the snippet
    /// at this path, in at most this many bytes.
    Snippet(usize, PathBuf, usize),
    Cancel,
    Quit,
}

/// Profile facts shown; set from the configuration.
#[derive(Default)]
pub struct Meta {
    /// The session's own name, shown first in the status line.
    pub name: Option<String>,
    /// Profile, model, and effort.
    pub head: String,
    pub context_tokens: Option<u64>,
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

/// A command waiting for the user's approval, escaped. `live` while it
/// is shown above the prompt, until the answer; else it is in the scrollback.
/// Dropping `reply` refuses the call.
struct Ask {
    id: String,
    /// The child that asks, if not the session itself.
    child: Option<String>,
    command: String,
    details: String,
    live: bool,
    reply: SyncSender<Approval>,
    /// When an approval key starts to count.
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

#[derive(Default)]
pub struct State {
    pub width: usize,
    pub height: usize,
    pub prompt: Prompt,
    pub message: String,
    /// Set while a turn runs, since `since`.
    pub activity: Option<&'static str>,
    pub since: Option<Instant>,
    /// The calls waiting for an answer, the session's own and its
    /// children's, in the order they came; the first is shown.
    asking: VecDeque<Ask>,
    /// The list open under the prompt, if any.
    pick: Option<Pick>,
    /// The question a costly command waits on, if any.
    confirm: Option<Confirm>,
    pub usage: UsageTotal,
    /// What the session's children spent, and theirs, as last read.
    pub children: UsageTotal,
    /// What the running or last turn used.
    turn: UsageTotal,
    pub meta: Meta,
    /// Prompts sent while the turn runs, waiting for its next pause.
    pending: Vec<String>,
    out: Vec<Line>,
    /// Lines went to the scrollback; the next turn is set apart from them.
    printed: bool,
    stream: String,
    /// The streamed block has text, and a blank line waits for more.
    begun: bool,
    blank: bool,
    stream_style: Style,
    streamed: bool,
    /// Stored messages are being shown again; the whole trace goes out once.
    replaying: bool,
    /// The prompt just sent, until a turn takes it: its record shows it.
    sent: Option<String>,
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
    /// Two blank lines before a turn, unless it is the first thing shown.
    /// A reply keeps at most one in a row, so two can only start a turn.
    fn gap(&mut self) {
        if self.printed || !self.out.is_empty() {
            self.out.extend([Line(Vec::new()), Line(Vec::new())]);
        }
    }
    pub fn note(&mut self, text: &str) {
        for line in text.split('\n') {
            self.out.push(Line::new(Style::Secondary, line));
        }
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
        self.out.push(Line::new(Style::Accent, text));
    }
    fn limit(&self) -> usize {
        self.width.saturating_sub(1).max(2)
    }

    /// Pasted text, or `None` for a paste too long to keep.
    pub fn paste(&mut self, text: Option<&str>) {
        if self.confirm.is_some() {
            return;
        }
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
        if self.pick.is_some() {
            return self.pick_key(key);
        }
        let (control, shift) = (key.control, key.shift);
        let prompt = &mut self.prompt;
        match key.code {
            Code::Char('c') if control => {
                return if self.activity.is_some() {
                    Action::Cancel
                } else if prompt.text.is_empty() {
                    Action::Quit
                } else {
                    prompt.clear();
                    Action::None
                };
            }
            Code::Char('d') if control && prompt.text.is_empty() => return Action::Quit,
            Code::Enter if !shift && !key.alt => return self.submit(),
            Code::Esc => return Action::Edit,
            Code::Tab if prompt.text.starts_with(':') && !prompt.text.contains('\n') => {
                return self.complete();
            }
            Code::Tab if snippet::word(&prompt.text, prompt.cursor).is_some() => {
                return self.snippet(true);
            }
            _ => {
                if let Err(error) = prompt.key(key) {
                    self.fail(&error);
                }
            }
        }
        Action::None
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
            Ok(Some(Choice::One(_, path))) => {
                // Room for the replacement: what the prompt has free, plus
                // the word it takes away.
                let free = INPUT_LIMIT.saturating_sub(prompt.text.len());
                return Action::Snippet(start, path, free + (prompt.cursor - start));
            }
            Ok(Some(Choice::Many(..))) if list => {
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
            Ok(Some(Choice::Many(..))) => {}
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
    /// A key while a list is open: move, pick, fill in, close, or edit the
    /// word that filters it.
    fn pick_key(&mut self, key: Key) -> Action {
        let pick = self.pick.as_mut().unwrap();
        match key.code {
            Code::Up => pick.step(false),
            Code::Down => pick.step(true),
            Code::Char('p') if key.control => pick.step(false),
            Code::Char('n') if key.control => pick.step(true),
            Code::Esc => self.pick = None,
            Code::Char('c') if key.control => self.pick = None,
            Code::Enter if !key.shift && !key.alt => return self.take_pick(true),
            Code::Tab => return self.take_pick(false),
            _ => {
                if let Err(error) = self.prompt.key(key) {
                    self.fail(&error);
                }
                self.refilter();
            }
        }
        Action::None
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
    /// Open a list for `:name`'s argument, with the prompt as `:name TEXT`.
    pub fn offer(&mut self, name: &str, text: &str, items: Vec<Item>) {
        let head = format!(":{name} ");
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
        let parsed = match text.strip_prefix(':') {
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
    /// Tab on a `:` line. A command name with one match completes; several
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
                self.prompt.set(format!(":{one}{space}"));
            }
            _ => {
                let items = (entries())
                    .map(|(name, usage, what)| Item {
                        value: name.into(),
                        label: usage.into(),
                        detail: what.into(),
                        current: false,
                    })
                    .collect();
                self.pick = Some(Pick::new(Kind::Command, &line[..start], items, name));
            }
        }
        Action::None
    }

    /// A turn starts: set apart, with its own usage.
    pub fn begin(&mut self) {
        self.turn = UsageTotal::default();
        self.gap();
    }
    /// The prompt as the user sees it once sent: `› ` on the first row,
    /// later rows at the left edge.
    pub fn user(&mut self, text: &str) {
        self.begin();
        self.lines(text);
    }
    /// The user sent `text`. It is shown once a turn takes it, from its
    /// record, so a prompt refused before that is not shown at all.
    pub fn send(&mut self, text: &str) {
        self.sent = Some(text.into());
    }
    /// The prompt's own lines: `› ` marks the user's words.
    fn lines(&mut self, text: &str) {
        for (index, line) in text.split('\n').enumerate() {
            let prefix = match index {
                0 => Line::raw(Style::Accent, "› ".into()),
                _ => Line(Vec::new()),
            };
            self.out.push(prefix.and(Style::Bold, safe(line)));
        }
    }
    /// A prompt sent while the turn runs: it waits above the prompt until
    /// the turn takes it at its next pause.
    pub fn queued(&mut self, text: &str) {
        self.pending.push(text.into());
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
    /// What does not fit the prompt is cut from the front, so the draft and
    /// the newest prompts stay.
    pub fn returned(&mut self, texts: Vec<String>) {
        self.pending.clear();
        if texts.is_empty() {
            return;
        }
        let mut text = texts.join("\n\n");
        if !self.prompt.text.trim().is_empty() {
            text.push_str("\n\n");
            text.push_str(&self.prompt.text);
        }
        let cut = text.len() > INPUT_LIMIT;
        let text = crate::text::suffix(&text, INPUT_LIMIT).to_owned();
        self.prompt.set(text);
        self.note(&format!(
            "returned {}",
            plural(texts.len(), "queued prompt")
        ));
        if cut {
            self.message = "InputLimit".into();
        }
    }
    /// Streamed text is printed a whole line at a time, so the terminal wraps
    /// it and re-wraps it on resize. The unfinished line stays live. Blank
    /// lines at the start and end of a block are dropped, and runs of them
    /// kept as one.
    fn stream(&mut self, style: Style, text: &str) {
        if style != self.stream_style {
            self.flush();
            self.stream_style = style;
        }
        for (index, part) in text.split('\n').enumerate() {
            if index > 0 {
                let line = std::mem::take(&mut self.stream);
                self.line(line);
            }
            self.stream.push_str(&safe(part));
        }
    }
    fn line(&mut self, text: String) {
        if text.trim().is_empty() {
            self.blank |= self.begun;
            return;
        }
        if std::mem::take(&mut self.blank) {
            self.out.push(Line(Vec::new()));
        }
        self.begun = true;
        self.out.push(Line::raw(self.stream_style, text));
    }
    fn flush(&mut self) {
        let text = std::mem::take(&mut self.stream);
        self.line(text);
        (self.begun, self.blank) = (false, false);
    }
    /// Reasoning streams in: the activity says so, and the trace stays in
    /// the log, for the editor, never on the screen.
    fn think(&mut self) {
        if !self.streamed {
            self.activity = Some(if self.compacting {
                self.working()
            } else {
                "thinking"
            });
        }
    }
    fn message(&mut self, message: &Message) {
        match message.role {
            Role::System => {}
            // As `:compact` shows it: a turn that starts with the note.
            Role::User if message.prompt == Some(conversation::Prompt::Compact) => {
                self.gap();
                self.note(COMPACTING)
            }
            Role::User if message.prompt == Some(conversation::Prompt::Resume) => {
                self.gap();
                self.note(RESUMING)
            }
            Role::User => self.user(message.content.as_deref().unwrap_or("")),
            Role::Assistant => {
                let replayed = !self.streamed;
                if let Some(text) = message.content.as_deref().filter(|_| replayed) {
                    self.stream(Style::Plain, text);
                }
                self.flush();
                self.streamed = false;
                for call in &message.tool_calls {
                    let mut shown = Call {
                        id: call.id.clone(),
                        description: String::new(),
                        command: "?".into(),
                        input: None,
                        output: None,
                        view: false,
                        tool: "shell",
                        since: self.clock.now(),
                    };
                    match call.tool(true, true, true) {
                        Ok(Tool::Shell(a)) => {
                            (shown.command, shown.description) = (a.command, a.description);
                            (shown.input, shown.output, shown.view) = (a.input, a.output, a.view);
                        }
                        Ok(Tool::Mcp(a)) => {
                            shown.command = conversation::mcp_text(&a);
                            (shown.description, shown.output) = (a.description, a.output);
                            shown.tool = "mcp";
                        }
                        Ok(Tool::Agent(a)) => {
                            shown.command = conversation::agent_text(&a.action);
                            (shown.description, shown.output) = (a.description, a.output);
                            shown.tool = "agent";
                        }
                        Err(_) => {}
                    }
                    self.calls.push(shown);
                }
            }
            Role::Tool => {
                let index = self
                    .calls
                    .iter()
                    .position(|call| Some(&call.id) == message.tool_call_id.as_ref());
                let call = index.map(|i| self.calls.remove(i)).unwrap_or(Call {
                    id: String::new(),
                    description: String::new(),
                    command: "?".into(),
                    input: None,
                    output: None,
                    view: false,
                    tool: "shell",
                    since: self.clock.now(),
                });
                self.result(&call, message);
            }
        }
    }
    /// A finished call: `$`, then the model's description or the command,
    /// then metadata, all in secondary. The output itself stays in the file
    /// and is never printed. A status other than success needs attention.
    fn result(&mut self, call: &Call, message: &Message) {
        let result = message.result.as_ref();
        let fine = result.is_some_and(|r| match r.status {
            conversation::Status::Exited => r.exit_code == Some(0),
            conversation::Status::Edited => true,
            _ => false,
        });
        // Success is quiet: only another exit code is shown.
        let exited = result.is_some_and(|r| r.status == conversation::Status::Exited);
        let style = if fine {
            Style::Secondary
        } else {
            Style::Accent
        };
        // The text is a headline and notes, a blank line, then the output.
        let mut note: Vec<(Style, String)> = Vec::new();
        note.extend(
            result
                .map(|r| (style, safe(&r.headline())))
                .filter(|_| !(fine && exited)),
        );
        // A view call's file, or why it has none.
        note.extend(
            message
                .files
                .iter()
                .map(|file| (Style::Secondary, safe(&file.label()))),
        );
        if let Some(why) = result
            .and_then(|r| r.error.as_deref())
            .filter(|_| fine && exited)
        {
            note.push((Style::Accent, safe(&format!("no file: {why}"))));
        }
        // A call under a tenth of a second shows no time; the record keeps it.
        if let Some(ms) = result.and_then(|r| r.elapsed_ms).filter(|ms| *ms >= 100) {
            note.push((Style::Secondary, duration(Duration::from_millis(ms), true)));
        }
        let note = (!note.is_empty()).then(|| {
            let mut line = Line::raw(Style::Secondary, "  ".into());
            line.0.extend(Line::parts(note).0);
            line
        });
        self.out.push(self.call(call, note));
    }
    /// The call's line, in secondary: `$`, the tool's name unless it is the
    /// shell, then the text the mode shows -- the model's description, else
    /// the command's first line, with ` …` when it goes on -- then `note`.
    /// The text gives way so the note fits.
    fn call(&self, call: &Call, note: Option<Line>) -> Line {
        let mut text = match call.tool {
            "shell" => String::new(),
            tool => format!("{tool} "),
        };
        if self.meta.described && !call.description.is_empty() {
            text.push_str(&call.description);
        } else {
            // A literal command, or a call recorded before descriptions
            // existed: its first line only.
            text.push_str(call.command.lines().next().unwrap_or(""));
            if call.command.contains('\n') {
                text.push_str(" …");
            }
        }
        let text = safe(&text);
        let width = self.limit();
        let note_width = note.as_ref().map_or(0, |note| columns(&note.text()));
        let room = width.saturating_sub(3 + note_width);
        let text = clip(&text, room.max(1));
        let mut line = Line::raw(Style::Secondary, format!("$ {text}"));
        line.0.extend(note.into_iter().flat_map(|note| note.0));
        line.clip(width)
    }
    /// A prompt waiting for the turn's next pause: its first line in secondary.
    fn waiting(&self, text: &str) -> Line {
        let mut first = text.lines().next().unwrap_or("").to_owned();
        if text.contains('\n') {
            first.push_str(" …");
        }
        Line::raw(Style::Secondary, "» ".into())
            .and(Style::Secondary, safe(&first))
            .clip(self.limit())
    }
    /// The activity while a turn makes progress.
    fn working(&self) -> &'static str {
        if self.compacting {
            "compacting"
        } else {
            "working"
        }
    }
    pub fn update(&mut self, event: Event) {
        match event {
            Event::Record(record) => self.record_event(record),
            Event::Text { content } => {
                self.activity = Some(self.working());
                self.streamed = true;
                self.stream(Style::Plain, &content);
            }
            Event::Reasoning { .. } => self.think(),
            Event::Warning { content } => self.message = safe(&content),
            Event::Dropped => {
                self.flush();
                self.streamed = false;
                self.note("dropped: the retry starts over");
            }
            Event::Compacting => {
                self.flush();
                self.compacting = true;
                self.activity = Some(self.working());
                self.note(COMPACTING);
            }
            Event::Compacted { removed, failure } => {
                self.flush();
                self.compacting = false;
                self.activity = Some(self.working());
                match failure.error {
                    None => {
                        self.usage.last = None;
                        let messages = plural(removed, "message");
                        self.note(&format!("compacted: {messages} removed"));
                    }
                    Some(error) => {
                        self.alert(&format!("compaction failed: {error}; nothing changed"));
                        if let Some(detail) = &failure.detail {
                            self.note(detail);
                        }
                    }
                }
            }
        }
    }
    /// A record, as the turn appends it or as a replay reads it back: both
    /// fold usage the same way, so a resumed session shows its times, speed,
    /// and cost.
    fn record_event(&mut self, record: Record) {
        let live = !self.replaying;
        match record {
            Record::Started { .. } => {
                self.turn = UsageTotal::default();
                if live {
                    self.activity = Some(self.working());
                }
            }
            Record::Attempt(attempt) => {
                attempt.count(&mut self.usage);
                attempt.count(&mut self.turn);
                match live {
                    true => self.unsent(attempt.unsent_thinking),
                    false => self.unsent = attempt.unsent_thinking,
                }
                if live && attempt.retry_ms.is_some() {
                    self.activity = Some("retrying");
                    self.message = attempt.error.unwrap_or("retry".into());
                }
            }
            Record::Message { message } => {
                let prompt = message.role == Role::User && message.prompt.is_some();
                if live && message.typed() {
                    let text = message.content.as_deref().unwrap_or("");
                    self.sent.take_if(|sent| sent == text);
                    self.entered(text);
                } else if !(live && prompt) {
                    // Live, a compaction says so itself; a resume prompt is
                    // the harness's, not the user's.
                    self.message(&message);
                }
            }
            Record::Edit { .. } if !live => {
                self.flush();
                self.calls.clear();
                self.usage.last = None;
                self.note("edited");
            }
            Record::Done {
                outcome,
                error,
                detail,
                ms,
                ..
            } => {
                self.flush();
                self.end(outcome, error.as_deref(), ms);
                if let Some(detail) = detail.filter(|_| !live) {
                    self.note(&detail);
                }
            }
            Record::Edit { .. }
            | Record::Policy(_)
            | Record::Settings(_)
            | Record::Frame(_)
            | Record::Child { .. } => {}
        }
    }
    /// Ask about the full, escaped request above the prompt, at `now`, with
    /// `why`, the policy rule that asks; the answer goes to `reply`. A
    /// `child`'s request is labeled with its name. While another waits, it
    /// waits its turn.
    pub fn ask(
        &mut self,
        request: &Request,
        child: Option<&str>,
        why: &str,
        reply: SyncSender<Approval>,
        now: Instant,
    ) {
        let escaped = |bytes: &[u8]| bytes.escape_ascii().to_string();
        let (id, command, details) = match request {
            Request::Shell(request) => {
                let timeout = Duration::from_secs(request.timeout_s.into());
                let environment = &request.environment;
                let argv: Vec<_> = (std::iter::once(environment.program.to_string_lossy()))
                    .chain(environment.args.iter().map(Into::into))
                    .map(|word| crate::ui::quote(&escaped(word.as_bytes())))
                    .collect();
                let details = format!(
                    "environment {} · timeout {}{}{}",
                    argv.join(" "),
                    duration(timeout, false),
                    (request.input.as_ref())
                        .map(|input| format!(" · input {}: {} bytes", input.name, input.bytes))
                        .unwrap_or_default(),
                    if request.view {
                        " · view: stdout goes to the model as a file"
                    } else {
                        ""
                    },
                );
                (
                    &request.tool_call_id,
                    escaped(request.command.as_bytes()),
                    details,
                )
            }
            Request::Mcp(request) => {
                // The server and tool, then the arguments, one JSON line
                // per row: escaped as a command is, but not joined.
                let tool = request.tool.as_deref().unwrap_or_default();
                let mut command = format!("{} {tool}", request.server);
                let arguments = Value::Object(request.arguments.clone().unwrap_or_default());
                let pretty = serde_json::to_string_pretty(&arguments).unwrap_or_default();
                for line in pretty.lines() {
                    command = command + "\n" + &escaped(line.as_bytes());
                }
                let timeout = Duration::from_secs(request.timeout_s.into());
                let program = std::iter::once(request.program.as_os_str().as_encoded_bytes())
                    .chain(request.args.iter().map(|arg| arg.as_bytes()))
                    .map(escaped)
                    .collect::<Vec<_>>()
                    .join(" ");
                let details = format!(
                    "MCP server {}: {program} · timeout {}",
                    request.server,
                    duration(timeout, false)
                );
                (&request.tool_call_id, command, details)
            }
            Request::Agent(request) => {
                // The child and its profile, then the prompt it gets.
                let mut command = conversation::agent_text(&request.action);
                if let conversation::AgentAction::Send {
                    name,
                    profile,
                    prompt,
                    ..
                } = &request.action
                {
                    let profile = profile.as_deref().unwrap_or_default();
                    command = format!("agent {name} ({profile})");
                    for line in prompt.lines() {
                        command = command + "\n" + &escaped(line.as_bytes());
                    }
                }
                let details = "a child: it runs its own turns with its profile's policy".into();
                (&request.tool_call_id, command, details)
            }
        };
        let label = child.map_or(String::new(), |child| format!("child {} · ", safe(child)));
        let ask = Ask {
            id: id.clone(),
            child: child.map(str::to_owned),
            command,
            details: format!("{label}{details}\n{}", crate::text::escape(why, &[])),
            live: true,
            reply,
            ready: now + GUARD,
        };
        self.asking.push_back(ask);
        if self.asking.len() == 1 {
            self.show(now);
        }
        if self.meta.notify {
            self.notify();
        }
    }
    /// Show the first call that waits, from `now`.
    fn show(&mut self, now: Instant) {
        self.flush();
        let Some(ask) = self.asking.front() else {
            return;
        };
        let rows = self.request(ask);
        // With the answer keys and the status line. One taller than half the
        // terminal goes to the scrollback, so all of it stays in view.
        let tall = rows.len() + 2 > self.height / 2;
        if tall {
            self.out.extend(rows);
        }
        let ask = self.asking.front_mut().unwrap();
        (ask.live, ask.ready) = (!tall, now + GUARD);
    }
    /// The bell, then a desktop notification (OSC 777) that names the
    /// session, never the command: notification centers keep what they
    /// show, and a command can hold a secret. tmux passes the notification
    /// on only wrapped, with `allow-passthrough on`; the bell goes as it is.
    fn notify(&mut self) {
        let session = self.meta.name.as_deref().unwrap_or(&self.meta.id);
        // A `;` would end the body's field early.
        let osc = format!(
            "\x1b]777;notify;lh;approval waiting ({})\x07",
            safe(session).replace(';', ",")
        );
        self.notification.push('\x07');
        match self.meta.tmux {
            true => {
                let doubled = osc.replace('\x1b', "\x1b\x1b");
                self.notification += &format!("\x1bPtmux;{doubled}\x1b\\");
            }
            false => self.notification += &osc,
        }
    }
    /// `? command` and its details, wrapped to the width.
    fn request(&self, ask: &Ask) -> Vec<Line> {
        let width = self.limit();
        let (command, _, _) = layout(&ask.command, "? ", width, 0);
        let details = (ask.details.lines()).flat_map(|line| layout(line, "  ", width, 0).0);
        let mut rows: Vec<Line> = (command.into_iter().enumerate())
            .map(|(index, text)| match index {
                0 => Line::raw(Style::Accent, "? ".into()).and(Style::Plain, text[2..].into()),
                _ => Line::raw(Style::Plain, text),
            })
            .collect();
        rows.extend(
            details
                .into_iter()
                .map(|text| Line::raw(Style::Secondary, text)),
        );
        rows
    }
    pub fn asking(&self) -> bool {
        !self.asking.is_empty()
    }
    /// What `input`, read at `now`, does to the call waiting: y or n answer
    /// it, Esc and Ctrl-C cancel the turn, Ctrl-D quits. Any other input,
    /// pasted text included, restarts the guard.
    pub fn answer(&mut self, input: &Input, now: Instant) -> Result<Action> {
        let Some(ask) = self.asking.front_mut() else {
            return Ok(Action::None);
        };
        let mut choice = None;
        if let Input::Key(key) = input {
            let control = key.control;
            let ready = !control && !key.alt && now >= ask.ready;
            match key.code {
                Code::Char('d') if control => return Ok(Action::Quit),
                Code::Char('c') if control => return Ok(Action::Cancel),
                Code::Esc => return Ok(Action::Cancel),
                Code::Char('y') if ready => choice = Some(Approval::AllowOnce),
                Code::Char('n') if ready => choice = Some(Approval::Deny),
                _ => {}
            }
        }
        let Some(choice) = choice else {
            ask.ready = now + GUARD;
            return Ok(Action::None);
        };
        let sent = ask.reply.try_send(choice);
        let child = self.asking.pop_front().and_then(|ask| ask.child);
        self.show(now);
        match sent {
            // A child stopped since it asked: nothing waits for the answer.
            Err(TrySendError::Disconnected(_)) if child.is_some() => Ok(Action::None),
            Err(_) => Err(Error::new("ApprovalClosed")),
            Ok(()) => Ok(Action::None),
        }
    }
    /// The questions are gone once the turn stops; the calls' results show
    /// what happened. Dropping their replies refuses calls not answered.
    pub fn answered(&mut self) {
        self.asking.clear();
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
        self.out.push(line.clip(self.limit()));
    }
    /// The turn's thread ended; its `done` record already drew the line.
    /// An error's facts follow it.
    pub fn finished(&mut self, result: &Result<Outcome>) {
        self.flush();
        self.calls.clear();
        self.streamed = false;
        self.compacting = false;
        self.activity = None;
        self.since = None;
        self.asking.clear();
        // A prompt the turn did not take, as when another lh changed the
        // session or runs a turn in it, goes back to the prompt.
        if let Some(text) = self.sent.take() {
            self.prompt.replace(text);
            self.note("the prompt is back");
        }
        if let Err(error) = result
            && !error.facts().is_empty()
        {
            self.note(&error.to_string());
        }
        // A provider's refusal, or a stored file gone or changed.
        if let Err(error) = result
            && (error.facts().iter()).any(|f| matches!(f, Fact::Files(_)))
        {
            self.note("the conversation holds files: Esc removes them");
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
    }
    /// Show records another view of the session appended, as a replay
    /// shows them, and offer their prompts as history.
    pub fn followed(&mut self, records: Vec<Record>) {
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
            }
        }
        self.replaying = false;
    }
    /// Calls a turn left without a result: it stopped, or another view's
    /// turn ended without running them.
    fn unanswered(&mut self) {
        for call in std::mem::take(&mut self.calls) {
            let note = "  no result: it may have run";
            let note = Line::raw(Style::Accent, note.into());
            self.out.push(self.call(&call, Some(note)));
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
        let context = match (filled, self.meta.context_tokens) {
            (Some(filled), Some(max)) => Some(format!("{}/{} ctx", tokens(filled), tokens(max))),
            (Some(filled), None) => Some(format!("{} ctx", tokens(filled))),
            _ => None,
        };
        parts.extend(context.map(|context| (2, Style::Secondary, context)));
        // No cost before the first response: zero would be noise.
        if filled.is_some() {
            let mut total = self.usage.clone();
            total.spent(&self.children);
            parts.extend(total.cost().map(|cost| (3, Style::Secondary, cost)));
        }
        if self.meta.http {
            parts.push((1, Style::Accent, "HTTP allowed".into()));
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
    /// The row that says what the turn does while nothing else shows it:
    /// no reply streams and no call runs. The reply or the calls take its
    /// place.
    fn doing(&self) -> Option<Line> {
        let activity = self.activity?;
        if self.streamed || !self.calls.is_empty() || !self.asking.is_empty() {
            return None;
        }
        let mut parts = vec![match self.since {
            Some(since) => format!("{activity} {}", duration(self.clock.since(since), false)),
            None => activity.into(),
        }];
        if activity != "cancelling" {
            parts.push("ctrl-c cancels".into());
        }
        let parts = parts.into_iter().map(|part| (Style::Secondary, part));
        Some(Line::parts(parts).clip(self.limit()))
    }
    /// The redrawn rows below the scrollback, at most `height`, and the
    /// cursor's row and column.
    pub fn live(&self, height: usize) -> (Vec<Line>, usize, usize) {
        let width = self.limit();
        let mut top = Vec::new();
        if !self.stream.is_empty() {
            if self.blank {
                top.push(Line(Vec::new()));
            }
            let (stream, _, _) = layout(&self.stream, "", width, 0);
            top.extend(
                stream
                    .into_iter()
                    .map(|row| Line::raw(self.stream_style, row)),
            );
        }
        let asked = self.asking.front().map(|ask| ask.id.as_str());
        for call in self
            .calls
            .iter()
            .filter(|call| Some(call.id.as_str()) != asked)
        {
            let note = Line::raw(
                Style::Secondary,
                format!("  {}", duration(self.clock.since(call.since), false)),
            );
            top.push(self.call(call, Some(note)));
        }
        top.extend(self.doing());
        // The prompt is set apart as the turn it starts will be.
        if self.printed || !self.out.is_empty() || !top.is_empty() {
            top.extend([Line(Vec::new()), Line(Vec::new())]);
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
            let mut rows: Vec<Line> = (self.pending.iter())
                .map(|text| self.waiting(text))
                .collect();
            let waiting = rows.len();
            let prompt = &self.prompt;
            let (prompt, row, column) = layout(&prompt.text, "› ", width, prompt.cursor);
            // Secondary while a turn runs: a prompt sent now is queued.
            let marker = match self.activity {
                Some(_) => Style::Secondary,
                None => Style::Accent,
            };
            rows.extend(
                (prompt.into_iter().enumerate()).map(|(index, text)| match index {
                    0 => {
                        Line::raw(marker, "› ".into()).and(Style::Plain, text["› ".len()..].into())
                    }
                    _ => Line::raw(Style::Plain, text),
                }),
            );
            // The list sits under the prompt, in what room there is.
            if let Some(pick) = &self.pick {
                let room = height.saturating_sub(rows.len() + 1).min(height / 2);
                rows.extend(pick.rows(width, room.max(2)));
            }
            (rows, row + waiting, column)
        };
        // Keep the cursor row and the status in view; drop from the top.
        let room = height.saturating_sub(1).max(1);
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
        lines.push(self.status(width));
        (lines, row, column)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        conversation::{Call as ToolCall, ToolResult},
        executor::ShellCall,
        session::{Attempt, REPLAY_LIMIT},
        ui::prompt::INPUT_LIMIT,
        usage::{Speed, Usage},
    };
    use std::sync::mpsc;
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
    /// A session's newest messages shown as it opens.
    fn replay(ui: &mut State, messages: &[Message]) {
        let mut history = History::default();
        history.messages = messages.to_vec();
        let shown = messages.iter().filter(|m| m.role != Role::System);
        let shown: Vec<_> = shown.cloned().collect();
        history.skipped = shown.len().saturating_sub(REPLAY_LIMIT);
        history.tail = (shown.into_iter().skip(history.skipped))
            .map(|message| Record::Message { message })
            .collect();
        ui.replay(&history);
    }

    #[test]
    fn keys_edit_send_and_recall() {
        let mut ui = state();
        assert_eq!(press(&mut ui, "hello\r"), Action::Send("hello".into()));
        assert_eq!(ui.prompt.text, "");
        assert_eq!(press(&mut ui, "   \r"), Action::None);
        ui.prompt.clear();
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
        assert_eq!(press(&mut ui, "\x1b"), Action::Edit);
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
        assert_eq!(texts(&live)[..4], ["", "", "» second …", "› "]);
        // The turn takes it: it enters the conversation in order.
        ui.entered("second\nline");
        assert_eq!(
            texts(&ui.take()),
            ["", "", "› second", "line"],
            "set apart like a sent prompt"
        );
        let (live, _, _) = ui.live(10);
        assert!(!texts(&live).iter().any(|line| line.starts_with('»')));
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
    fn ctrl_z_and_ctrl_shift_z_take_back_a_change_and_put_it_back() {
        let mut ui = state();
        press(&mut ui, "one two");
        control(&mut ui, 'z');
        assert_eq!(ui.prompt.text, "", "the whole typing run");
        control(&mut ui, 'z');
        assert_eq!(ui.prompt.text, "", "nothing left to take back");
        ui.key(Key {
            control: true,
            shift: true,
            ..Key::new(Code::Char('z'))
        });
        assert_eq!(ui.prompt.text, "one two");
        control(&mut ui, 'z');
        assert_eq!(ui.prompt.text, "");
        // A terminal may report the shifted key as Z instead of the shift
        // bit; that redoes too, rather than undoing again.
        ui.key(Key {
            control: true,
            ..Key::new(Code::Char('Z'))
        });
        assert_eq!(ui.prompt.text, "one two");
        // A sent prompt stays sent: Ctrl-Z never takes it back.
        ui.prompt.set("kept".into());
        assert_eq!(press(&mut ui, "\r"), Action::Send("kept".into()));
        control(&mut ui, 'z');
        assert_eq!(ui.prompt.text, "");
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
        let rows = texts(&state.live(30).0);
        let start = rows.iter().position(|row| row.starts_with("› ")).unwrap() + 1;
        rows[start..rows.len() - 1].to_vec()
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
    fn tab_completes_one_command_and_lists_several() {
        let mut ui = state();
        press(&mut ui, ":pr");
        assert_eq!(tab(&mut ui), Action::None);
        assert_eq!(ui.prompt.text, ":profile ");
        ui.prompt.set(":he".into());
        tab(&mut ui);
        assert_eq!(ui.prompt.text, ":help", "a bare command takes no space");
        // A bare `:` lists every command; typing filters, prefixes first.
        ui.prompt.set(":".into());
        tab(&mut ui);
        let rows = listed(&ui);
        assert_eq!(rows[0], format!("{0}/{0}", usages().count()));
        assert!(rows[1].starts_with("›   new [TEXT]  start a new session"));
        press(&mut ui, "n");
        let rows = listed(&ui);
        assert!(rows[1].starts_with("›   new [TEXT]"), "{rows:?}");
        assert!(rows[2].starts_with("    name [TEXT]"), "{rows:?}");
        arrow(&mut ui, Code::Down);
        // Tab fills in the choice and its space, without running it.
        assert_eq!(tab(&mut ui), Action::None);
        assert_eq!(ui.prompt.text, ":name ");
        assert!(listed_closed(&ui));
        // Enter runs the choice.
        ui.prompt.set(":".into());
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
        ui.prompt.set(":".into());
        tab(&mut ui);
        press(&mut ui, "re");
        assert_eq!(press(&mut ui, "\x1b"), Action::None);
        assert_eq!(ui.prompt.text, ":re");
        assert!(listed_closed(&ui));
        // A space ends the command name, and the list.
        ui.prompt.set(":".into());
        tab(&mut ui);
        press(&mut ui, "new ");
        assert!(listed_closed(&ui));
        // An argument with choices asks the UI for them.
        ui.prompt.set(":profile fa".into());
        assert_eq!(tab(&mut ui), Action::Pick("profile", "fa".into()));
        ui.prompt.set(":rewind ".into());
        assert_eq!(tab(&mut ui), Action::Pick("rewind", String::new()));
        ui.prompt.set(":new plan".into());
        assert_eq!(tab(&mut ui), Action::None);
        ui.prompt.set(":bogus".into());
        tab(&mut ui);
        assert_eq!(ui.prompt.text, ":bogus", "no match leaves the word");
        press(&mut ui, "\r");
        assert_eq!(ui.message, "UnknownCommand");
        assert_eq!(ui.prompt.text, ":bogus", "a failed command stays to fix");
        ui.prompt.clear();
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
        assert_eq!(ui.prompt.text, ":profile ");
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
        assert_eq!(ui.prompt.text, ":effort h");
        // A paste filters as typing does; no match picks nothing.
        ui.offer("effort", "", items(&["low", "high"], ""));
        ui.paste(Some("zz"));
        assert_eq!(listed(&ui), ["0/2"]);
        assert_eq!(press(&mut ui, "\r"), Action::None);
        assert!(listed_closed(&ui));
        // The list fits a short terminal and leaves the prompt in view.
        ui.offer("effort", "", items(&["low", "high"], ""));
        let (live, row, _) = ui.live(4);
        assert!(live.len() <= 4);
        assert!(texts(&live)[row].starts_with("› :effort"));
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
            shown[shown.len() - 3..shown.len() - 1],
            [
                "? profile far: re-reads ~1000 tokens",
                "y goes ahead · n or esc keeps things as they are"
            ]
        );
        // Other keys and pastes do nothing; n, Esc, or Ctrl-C drop it.
        assert_eq!(press(&mut ui, "x"), Action::None);
        ui.paste(Some("y"));
        assert_eq!(ui.prompt.text, ":profile ");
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
            let Action::Snippet(start, path, room) = press(ui, keys) else {
                panic!("expected one snippet");
            };
            let text = snippet::text(&path, room, || panic!("not executable"));
            ui.insert(start, text);
        };
        tab(&mut ui, "please $review.m\t");
        assert_eq!(ui.prompt.text, "please review it");
        assert_eq!(ui.prompt.cursor, "please review it".len());
        // Several open a list, filtered by the word; Enter expands the
        // choice, Tab only fills in its name.
        ui.prompt.clear();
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
        let Action::Snippet(start, path, _) = press(&mut ui, "\r") else {
            panic!("Enter expands the choice");
        };
        assert_eq!((start, path), (0, tmp.path().join("review.md")));
        // No match leaves the word, and that Tab takes no tab with it,
        // as a `:` line with no match does; a Tab outside a `$` word is
        // still a tab.
        ui.prompt.clear();
        press(&mut ui, "$gone\t");
        assert_eq!(ui.prompt.text, "$gone");
        assert_eq!(ui.message, "");
        ui.prompt.clear();
        press(&mut ui, "plain\t");
        assert_eq!(ui.prompt.text, "plain\t");
        // An unreadable path names its error in the message.
        ui.prompt.clear();
        tab(&mut ui, "$./gone\t");
        assert_eq!(ui.prompt.text, "$./gone");
        assert_eq!(ui.message, "FileNotFound");
        ui.prompt.clear();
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
            texts(&live[..4]),
            ["$ print 1..4  0s", "", "", "› "],
            "a running call shows its description and time; two blank lines set the prompt apart"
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
        let line = lines.last().unwrap();
        assert!(
            line.text().ends_with("x  exit 1"),
            "the description gives way: {}",
            line.text()
        );
        assert_eq!(columns(&line.text()), 28);
        assert_eq!(line.0.last().unwrap(), &(Style::Accent, "exit 1".into()));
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
    fn thinking_is_never_shown_and_the_activity_row_gives_way_to_the_reply() {
        let mut ui = state();
        ui.width = 60;
        ui.activity = Some("working");
        ui.since = Some(ui.clock.now());
        let row = |ui: &State| texts(&ui.live(20).0)[0].clone();
        assert_eq!(row(&ui), "working 0s · ctrl-c cancels");
        ui.update(Event::Reasoning {
            content: "which file?".into(),
            elapsed_ms: 0,
        });
        ui.update(Event::Reasoning {
            content: " this one.".into(),
            elapsed_ms: 61_400,
        });
        assert_eq!(ui.activity, Some("thinking"));
        assert_eq!(row(&ui), "thinking 0s · ctrl-c cancels", "the turn's time");
        assert!(ui.take().is_empty(), "the deltas are never shown");
        assert!(
            !ui.status(200).text().contains("thinking"),
            "the status line no longer says what the turn does"
        );
        // The reply takes the row's place.
        ui.update(Event::Text {
            content: "the answer".into(),
        });
        assert_eq!(row(&ui), "the answer");
        say(&mut ui, Message::text(Role::Assistant, "the answer".into()));
        assert_eq!(texts(&ui.take()), ["the answer"], "no thoughts line");
        // Waiting again, the row is back; a call takes its place.
        assert_eq!(row(&ui), "working 0s · ctrl-c cancels");
        let mut message = Message::text(Role::Assistant, String::new());
        message.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"ls","description":"list"}"#.into(),
        ));
        say(&mut ui, message);
        assert_eq!(row(&ui), "$ list  0s");
        ui.activity = Some("cancelling");
        ui.calls.clear();
        assert_eq!(row(&ui), "cancelling 0s");
        // A replay shows no trace either.
        let mut ui = state();
        let mut message = Message::text(Role::Assistant, "answer".into());
        message.reasoning = Some("the whole look of it".into());
        replay(&mut ui, &[message]);
        assert_eq!(texts(&ui.take()), ["answer"]);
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
            "$ for w in top …  0s",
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
        let (reply, answers) = mpsc::sync_channel(1);
        ui.ask(&call, None, WHY, reply, at(0));
        let answer = |ui: &mut State, input: &Input, ms| {
            assert!(matches!(ui.answer(input, at(ms)).unwrap(), Action::None));
            answers.try_recv().ok()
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
        let (reply, answers) = mpsc::sync_channel(1);
        ui.ask(&call, None, WHY, reply, at(0));
        assert!(matches!(ui.answer(&key('y'), at(400)), Ok(Action::None)));
        assert_eq!(answers.try_recv().ok(), Some(Approval::AllowOnce));
        // Cancel and quit need no wait.
        let control = |ch| {
            Input::Key(Key {
                control: true,
                ..Key::new(Code::Char(ch))
            })
        };
        let (reply, waiting) = mpsc::sync_channel(1);
        ui.ask(&call, None, WHY, reply, at(0));
        let esc = Input::Key(Key::new(Code::Esc));
        assert!(matches!(ui.answer(&esc, at(1)), Ok(Action::Cancel)));
        assert!(matches!(
            ui.answer(&control('c'), at(1)),
            Ok(Action::Cancel)
        ));
        assert!(matches!(ui.answer(&control('d'), at(1)), Ok(Action::Quit)));
        // A reply nobody waits for any more fails the answer.
        drop(waiting);
        assert_eq!(
            ui.answer(&key('y'), at(400)).err().unwrap().name(),
            "ApprovalClosed"
        );
    }

    #[test]
    fn each_approval_notifies_once_and_never_names_the_command() {
        let call = Request::Shell(ShellCall {
            tool_call_id: "one".into(),
            command: "curl -H 'token: synthetic-secret'".into(),
            description: String::new(),
            cwd: "/fixture".into(),
            environment: environment(&["/bin/sh", "-c"]),
            timeout_s: 1,
            input: None,
            output: None,
            view: false,
        });
        let asked = |meta: Meta, times: usize| {
            let mut ui = State::new(meta, Clock::test(None));
            let mut written = Vec::new();
            for _ in 0..times {
                ui.ask(&call, None, WHY, mpsc::sync_channel(1).0, Instant::now());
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
        let (first, firsts) = mpsc::sync_channel(1);
        let (second, seconds) = mpsc::sync_channel(1);
        ui.ask(&call("first"), None, WHY, first, start);
        ui.ask(&call("second"), Some("w"), WHY, second, start);
        // The question and its details.
        let shown = |ui: &State| {
            let rows = texts(&ui.live(10).0);
            let at = rows.iter().position(|row| row.starts_with("? ")).unwrap();
            rows[at..at + 2].to_vec()
        };
        assert_eq!(shown(&ui)[0], "? first");
        let yes = Input::Key(Key::new(Code::Char('y')));
        let later = start + Duration::from_secs(1);
        assert!(matches!(ui.answer(&yes, later), Ok(Action::None)));
        assert_eq!(firsts.try_recv().ok(), Some(Approval::AllowOnce));
        // The next waits its own guard, and says which child asks.
        assert_eq!(
            shown(&ui),
            [
                "? second",
                "  child w · environment /bin/sh -c · timeout 1s"
            ]
        );
        assert!(matches!(ui.answer(&yes, later), Ok(Action::None)));
        assert!(seconds.try_recv().is_err());
        let after = later + Duration::from_secs(1);
        assert!(matches!(ui.answer(&yes, after), Ok(Action::None)));
        assert_eq!(seconds.try_recv().ok(), Some(Approval::AllowOnce));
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
            mpsc::sync_channel(1).0,
            Instant::now(),
        );
        assert!(
            ui.take().is_empty(),
            "the question stays out of the scrollback"
        );
        let (live, row, _) = ui.live(10);
        assert_eq!(
            texts(&live[..6]),
            [
                "",
                "",
                "? echo \\x1b[2J\\xe2\\x80\\x8b\\n\\t",
                "  environment /bin/sh -c · timeout 1s",
                "  no shell rule matches: ask",
                "y runs it once · n declines · esc cancels the turn",
            ]
        );
        assert_eq!(row, 5);
        ui.answered();
        assert!(ui.take().is_empty());
        let (live, _, _) = ui.live(10);
        assert_eq!(
            texts(&live[..3]),
            ["", "", "› "],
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
            mpsc::sync_channel(1).0,
            Instant::now(),
        );
        assert_eq!(
            texts(&ui.take()),
            [
                "? cat",
                "  environment ssh -T 'box 1' · timeout 1s · input list: 4 bytes",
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
    fn live_area_fits_the_terminal_and_status_reports_usage() {
        let mut ui = state();
        ui.width = 20;
        ui.prompt.set("line\n".repeat(30));
        let (live, row, column) = ui.live(8);
        assert_eq!(live.len(), 8);
        assert_eq!((row, column), (6, 0), "cursor row stays above the status");
        assert!(live.iter().all(|line| columns(&line.text()) < 20));
        ui.meta.context_tokens = Some(10_000);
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
        assert_eq!(texts(&ui.take()), ["› hi", "ok", end]);
        // Only turns are set apart.
        ui.user("again");
        begin(&mut ui);
        finish(&mut ui, Err(Error::new("Timeout")), 75_000);
        let end = "failed: Timeout · 1m15s";
        assert_eq!(texts(&ui.take()), ["", "", "› again", end]);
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
        assert_eq!(ui.status(80).text(), "work high · HTTP allowed");
        ui.clock.advance(Duration::from_secs(75));
        ui.prompt.clear();
        let (live, _, _) = ui.live(10);
        assert_eq!(live[0].text(), "working 1m15s · ctrl-c cancels");
        assert_eq!(
            live[live.len() - 2].0[0],
            (Style::Secondary, "› ".into()),
            "busy prompt"
        );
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
            [
                "",
                "",
                COMPACTING,
                "summary",
                "compacted: 1 message removed"
            ]
        );
    }

    #[test]
    fn the_empty_prompt_shows_no_placeholder() {
        let mut ui = state();
        let (live, row, column) = ui.live(10);
        assert_eq!(live[0].text(), "› ", "an empty prompt is blank");
        assert_eq!((row, column), (0, 2));
        press(&mut ui, "hi");
        let (live, _, _) = ui.live(10);
        assert_eq!(live[0].text(), "› hi");
        press(&mut ui, "\x08\x08");
        let (live, _, _) = ui.live(10);
        assert_eq!(live[0].text(), "› ", "erasing brings the blank prompt back");
        press(&mut ui, "hi\r");
        let (live, _, _) = ui.live(10);
        assert_eq!(live[0].text(), "› ", "a sent prompt is blank again");
        ui.note("a note");
        assert_eq!(texts(&ui.take()), ["a note"]);
        let (live, _, _) = ui.live(10);
        // The status line is the last row `live` returns.
        assert_eq!(texts(&live), ["", "", "› ", "fast"]);
    }

    #[test]
    fn a_newline_row_has_no_indent() {
        let mut ui = state();
        ui.prompt.set("ab\ncd".into());
        let (live, row, column) = ui.live(10);
        assert_eq!(
            (live[0].text().as_str(), live[1].text().as_str()),
            ("› ab", "cd")
        );
        assert_eq!((row, column), (1, 2), "the cursor is on the unindented row");
        ui.user("ab\ncd");
        assert_eq!(
            texts(&ui.take()),
            ["› ab", "cd"],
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
    fn replay_shows_the_end_and_fills_history() {
        let mut ui = state();
        let mut messages = vec![Message::text(Role::System, "sys".into())];
        for n in 0..40 {
            messages.push(Message::text(Role::User, format!("q{n}")));
            messages.push(Message::text(Role::Assistant, format!("a{n}")));
        }
        replay(&mut ui, &messages);
        let lines = ui.take();
        assert_eq!(lines[0].text(), "16 earlier messages not shown");
        assert_eq!(lines.last().unwrap().text(), "a39");
        let up = Key::new(Code::Up);
        ui.key(up);
        assert_eq!(ui.prompt.text, "q39");
        for _ in 0..40 {
            ui.key(up);
        }
        assert_eq!(ui.prompt.text, "q0");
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
        let hint = "the conversation holds files: Esc removes them";
        assert!(!ui.take().iter().any(|l| l.text() == hint));
        let files = refused.with(Fact::Files("/s".into()));
        finish(&mut ui, Err(files), 0);
        assert!(ui.take().iter().any(|l| l.text() == hint));
    }
}
