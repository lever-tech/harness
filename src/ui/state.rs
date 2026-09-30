//! Pure UI state: the prompt editor, `:` commands, and the lines a turn adds
//! to the scrollback. Nothing here touches the terminal.
use super::editor::{self, Act, Command as Normal, Editor, Effect, INPUT_LIMIT, Parsed, clean};
use crate::{
    config::{Cost, Effort},
    conversation::{Message, Role, Usage, UsageTotal},
    error::{Error, Result},
    turn::{ApprovalRequest, Outcome},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::Value;
use std::{collections::VecDeque, fmt::Write, time::Duration};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const COMMAND_LIMIT: usize = 4096;
const HISTORY_LIMIT: usize = 1024 * 1024;
/// Normal-mode keys waiting for the rest of a command, like `d2f`.
const PENDING_LIMIT: usize = 16;
/// Messages shown when a session is opened; older ones stay in the log.
const REPLAY_LIMIT: usize = 64;
const TAIL_LINES: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Plain,
    Bold,
    Dim,
}

/// One terminal line, already escaped. `note` is a dim suffix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub style: Style,
    pub text: String,
    pub note: String,
}
impl Line {
    fn new(style: Style, text: &str) -> Self {
        Self {
            style,
            text: safe(text),
            note: String::new(),
        }
    }
}

/// Provider, user, path, and tool text crosses this before it is printed: no
/// control or bidi character may move the cursor or reorder a line.
pub fn safe(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        shown(ch, &mut out);
    }
    out
}
fn shown(ch: char, out: &mut String) {
    match ch {
        '\t' => out.push_str("    "),
        ch if ch.is_control()
            || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') =>
        {
            let _ = write!(out, "\\u{{{:x}}}", ch as u32);
        }
        ch => out.push(ch),
    }
}
/// The longest prefix that fits in `width` columns.
pub fn clip(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut columns = 0;
    for ch in text.chars() {
        columns += ch.width().unwrap_or(0);
        if columns > width {
            break;
        }
        out.push(ch);
    }
    out
}
/// Greedy word wrap. Rows before the last never change when text is appended,
/// so a stream can print them as soon as they are full.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut rows = vec![String::new()];
    let mut columns = 0;
    let mut space = None;
    for ch in text.chars() {
        let cells = ch.width().unwrap_or(0);
        let row = rows.last_mut().unwrap();
        if columns + cells > width && !row.is_empty() {
            let next = match space {
                Some(index) if ch != ' ' => {
                    let rest = row[index + 1..].to_owned();
                    row.truncate(index);
                    rest
                }
                _ => String::new(),
            };
            columns = next.width();
            rows.push(next);
            space = None;
            if ch == ' ' {
                continue;
            }
        }
        let row = rows.last_mut().unwrap();
        if ch == ' ' {
            space = Some(row.len());
        }
        row.push(ch);
        columns += cells;
    }
    rows
}
/// Token counts, in thousands from 1000: `850`, `1.1k`, `128k`.
fn thousands(tokens: u64) -> String {
    if tokens < 1000 {
        tokens.to_string()
    } else if tokens.is_multiple_of(1000) {
        format!("{}k", tokens / 1000)
    } else {
        format!("{:.1}k", tokens as f64 / 1000.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Insert,
    Normal,
}

impl Editor {
    /// Rows under a `> ` prompt, wrapped to `width`, and the cursor cell.
    fn rows(&self, width: usize) -> (Vec<String>, usize, usize) {
        let mut rows = vec![String::from("> ")];
        let mut column = 2;
        let mut cursor = (0, 2);
        let mut cell = String::new();
        for (index, ch) in self.text.char_indices() {
            if ch == '\n' {
                if index == self.cursor {
                    cursor = (rows.len() - 1, column);
                }
                rows.push("  ".into());
                column = 2;
                continue;
            }
            cell.clear();
            shown(ch, &mut cell);
            let cells = cell.width();
            if column + cells > width {
                rows.push("  ".into());
                column = 2;
            }
            if index == self.cursor {
                cursor = (rows.len() - 1, column);
            }
            rows.last_mut().unwrap().push_str(&cell);
            column += cells;
        }
        if self.cursor == self.text.len() {
            cursor = (rows.len() - 1, column);
        }
        (rows, cursor.0, cursor.1)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    New,
    Profile(Option<String>),
    Effort(Option<String>),
    Sessions,
    Resume(usize),
    Rewind(usize),
    Out(Option<usize>),
    Reasoning(bool),
    Help,
    Quit,
}
const COMMANDS: [&str; 10] = [
    "new", "profile", "effort", "sessions", "resume", "rewind", "out", "set", "help", "q",
];
pub const HELP: &str = "\
enter sends · alt-enter newline · esc normal mode · ctrl-c cancels, clears, or exits
normal: vim keys with counts · h l w b e W B E 0 ^ $ f t F T ; , gg G
  d c y with a motion, a text object (iw aw i( a\" ...), or doubled
  x X s S D C Y r J ~ p P u ctrl-r . · i a I A o O · v edits in $EDITOR
  j k past the first or last line, and /TEXT n N, step through sent prompts
:new                new session here
:profile [NAME]     switch profile, or list
:effort [VALUE]     set reasoning effort, or list
:sessions           list sessions; :resume N opens one
:rewind [N]         drop the last N prompts (default 1) and edit the first
:out [N]            open tool output N (default last) in $PAGER
:set [no]reasoning  show or hide reasoning
:q                  quit";

pub fn parse(text: &str) -> Result<Command> {
    let mut words = text.split_whitespace();
    let name = words.next().unwrap_or("");
    let arg = words.next().map(str::to_owned);
    if words.next().is_some() {
        return Err(Error::new("InvalidArgument"));
    }
    let number = |arg: Option<String>| {
        arg.and_then(|n| n.parse::<usize>().ok())
            .ok_or(Error::new("InvalidArgument"))
    };
    let bare = |command: Command, arg: &Option<String>| match arg {
        Some(_) => Err(Error::new("InvalidArgument")),
        None => Ok(command),
    };
    match name {
        "new" => bare(Command::New, &arg),
        "profile" => Ok(Command::Profile(arg)),
        "effort" => Ok(Command::Effort(arg)),
        "sessions" => bare(Command::Sessions, &arg),
        "resume" => Ok(Command::Resume(number(arg)?)),
        "rewind" if arg.is_none() => Ok(Command::Rewind(1)),
        "rewind" => Ok(Command::Rewind(number(arg)?)),
        "out" if arg.is_none() => Ok(Command::Out(None)),
        "out" => Ok(Command::Out(Some(number(arg)?))),
        "set" => match arg.as_deref() {
            Some("reasoning") => Ok(Command::Reasoning(true)),
            Some("noreasoning") => Ok(Command::Reasoning(false)),
            _ => Err(Error::new("InvalidArgument")),
        },
        "help" => bare(Command::Help, &arg),
        "q" | "quit" => bare(Command::Quit, &arg),
        _ => Err(Error::new("UnknownCommand")),
    }
}

/// What the terminal side must do after a key.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Send(String),
    Run(Command),
    /// Edit the prompt in `$VISUAL` or `$EDITOR`.
    Edit,
    Cancel,
    Quit,
}

/// Profile facts shown and completed; set from the configuration.
#[derive(Default)]
pub struct Meta {
    pub profiles: Vec<String>,
    pub efforts: Vec<Effort>,
    /// Profile, model, and effort.
    pub head: String,
    pub context_tokens: Option<u64>,
    pub cost: Option<Cost>,
    pub http: bool,
}

/// The last change, for `.`: its command and the input typed after it.
#[derive(Clone)]
struct Change {
    command: Normal,
    typed: Vec<Typed>,
    bytes: usize,
}
#[derive(Clone)]
enum Typed {
    Key(KeyEvent),
    Paste(String),
}

/// A tool call waiting for its result.
struct Call {
    id: String,
    command: String,
}

pub struct State {
    pub width: usize,
    pub mode: Mode,
    pub editor: Editor,
    /// The `:` command or `/` search line, with its first character.
    pub command: Option<String>,
    pending: String,
    /// The change being typed in insert mode, and the last finished one.
    recording: Option<Change>,
    last_change: Option<Change>,
    /// The last `/` text, for `n` and `N`.
    pattern: String,
    history: VecDeque<String>,
    history_bytes: usize,
    recall: Option<usize>,
    draft: String,
    pub message: String,
    /// Set while a turn runs.
    pub activity: Option<&'static str>,
    pub asking: bool,
    pub reasoning: bool,
    pub usage: UsageTotal,
    /// What the running or last turn used.
    turn: UsageTotal,
    pub meta: Meta,
    pub last_artifact: Option<usize>,
    out: Vec<Line>,
    stream: String,
    stream_style: Style,
    streamed: bool,
    calls: Vec<Call>,
}

pub enum Update {
    Started,
    Text(String),
    Reasoning(String),
    Retry(&'static str),
    Assistant(Message, Option<Usage>),
    Tool(Message),
    Warning(String),
}

impl State {
    pub fn new(meta: Meta) -> Self {
        Self {
            width: 80,
            mode: Mode::Insert,
            editor: Editor::default(),
            command: None,
            pending: String::new(),
            recording: None,
            last_change: None,
            pattern: String::new(),
            history: VecDeque::new(),
            history_bytes: 0,
            recall: None,
            draft: String::new(),
            message: String::new(),
            activity: None,
            asking: false,
            reasoning: false,
            usage: UsageTotal::default(),
            turn: UsageTotal::default(),
            meta,
            last_artifact: None,
            out: Vec::new(),
            stream: String::new(),
            stream_style: Style::Plain,
            streamed: false,
            calls: Vec::new(),
        }
    }
    /// Lines to print above the live area, once.
    pub fn take(&mut self) -> Vec<Line> {
        std::mem::take(&mut self.out)
    }
    pub fn note(&mut self, text: &str) {
        for line in text.split('\n') {
            self.out.push(Line::new(Style::Dim, line));
        }
    }
    fn limit(&self) -> usize {
        self.width.saturating_sub(1).max(2)
    }

    fn remember(&mut self, text: &str) {
        if text.len() > HISTORY_LIMIT || self.history.back().is_some_and(|last| last == text) {
            return;
        }
        self.history.push_back(text.to_owned());
        self.history_bytes += text.len();
        while self.history_bytes > HISTORY_LIMIT {
            let old = self.history.pop_front().unwrap();
            self.history_bytes -= old.len();
        }
    }
    fn recall(&mut self, older: bool) {
        let next = match (self.recall, older) {
            (None, true) if !self.history.is_empty() => {
                self.draft = self.editor.text.clone();
                self.history.len() - 1
            }
            (Some(index), true) => index.saturating_sub(1),
            (Some(index), false) if index + 1 < self.history.len() => index + 1,
            (Some(_), false) => {
                self.recall = None;
                let draft = std::mem::take(&mut self.draft);
                self.editor.set(draft);
                return;
            }
            _ => return,
        };
        self.recall = Some(next);
        self.editor.set(self.history[next].clone());
    }

    pub fn paste(&mut self, text: &str) {
        if let Some(command) = &mut self.command {
            let line = text.lines().next().unwrap_or("");
            let room = COMMAND_LIMIT.saturating_sub(command.len());
            command.extend(line.chars().filter(|c| !c.is_control()).take(room));
        } else if let Err(error) = self.editor.insert(text) {
            self.message = error.name().into();
        } else {
            self.record(Typed::Paste(text.into()), text.len());
        }
    }
    /// The session dropped `count` prompts; the first of them returns to the
    /// editor. A draft there moves to prompt history.
    pub fn rewound(&mut self, count: usize, prompt: String, usage: UsageTotal) {
        if !self.editor.text.trim().is_empty() {
            self.remember(&self.editor.text.clone());
        }
        self.editor.set(prompt);
        self.mode = Mode::Insert;
        self.recall = None;
        self.usage = usage;
        let s = if count == 1 { "" } else { "s" };
        self.note(&format!(
            "rewound {count} prompt{s}; the model no longer sees them"
        ));
    }
    /// Text back from an external editor. One trailing newline is dropped.
    pub fn edited(&mut self, text: String) {
        let text = clean(&text);
        let text = text.strip_suffix('\n').unwrap_or(&text);
        self.editor.set(text.into());
        self.mode = Mode::Normal;
        self.editor.settle();
    }

    pub fn key(&mut self, key: KeyEvent) -> Action {
        self.message.clear();
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c') if control => {
                return if self.activity.is_some() {
                    Action::Cancel
                } else if self.command.is_some() {
                    self.command = None;
                    Action::None
                } else if !self.editor.text.is_empty() {
                    self.editor.clear();
                    self.recall = None;
                    self.pending.clear();
                    Action::None
                } else {
                    Action::Quit
                };
            }
            KeyCode::Char('d') if control && self.editor.text.is_empty() => return Action::Quit,
            _ => {}
        }
        if self.command.is_some() {
            return self.command_key(key);
        }
        match self.mode {
            Mode::Insert => self.insert_key(key),
            Mode::Normal => {
                let action = self.normal_key(key);
                if self.mode == Mode::Normal {
                    self.editor.settle();
                }
                action
            }
        }
    }
    fn submit(&mut self) -> Action {
        let text = self.editor.text.clone();
        if text.trim().is_empty() {
            return Action::None;
        }
        let action = match text.strip_prefix(':') {
            Some(command) => match parse(command) {
                Ok(command) => Action::Run(command),
                Err(error) => {
                    self.message = error.name().into();
                    return Action::None;
                }
            },
            None if self.activity.is_some() => {
                self.message = "Busy".into();
                return Action::None;
            }
            None => Action::Send(text.clone()),
        };
        self.remember(&text);
        self.recall = None;
        self.recording = None;
        self.editor.clear();
        self.mode = Mode::Insert;
        action
    }
    fn insert_key(&mut self, key: KeyEvent) -> Action {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if !(key.code == KeyCode::Esc || alt && matches!(key.code, KeyCode::Char(_))) {
            self.record(Typed::Key(key), 1);
        }
        let editor = &mut self.editor;
        let mut result = Ok(());
        match key.code {
            KeyCode::Enter if alt => result = editor.insert("\n"),
            KeyCode::Enter => return self.submit(),
            KeyCode::Esc => self.normal_mode(),
            // A terminal sends Alt-x as Esc x: leave insert mode, then run x.
            KeyCode::Char(ch) if alt && !control => {
                self.normal_mode();
                return self.key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
            }
            KeyCode::Char('w') if control => {
                let start = editor.word_back(editor.cursor, false);
                editor.delete(start, editor.cursor, true);
            }
            KeyCode::Char('u') if control => {
                let start = editor.start(editor.cursor);
                editor.delete(start, editor.cursor, true);
            }
            KeyCode::Tab if editor.text.starts_with(':') && !editor.text.contains('\n') => {
                let typed = editor.text[1..].to_string();
                let text = self.complete(&typed);
                self.editor.set(format!(":{text}"));
            }
            KeyCode::Tab => result = editor.insert("\t"),
            KeyCode::Char(ch) if !control => result = editor.insert(ch.encode_utf8(&mut [0; 4])),
            KeyCode::Backspace if editor.cursor > 0 => {
                let start = editor.before(editor.cursor);
                editor.delete(start, editor.cursor, true);
            }
            KeyCode::Delete if editor.cursor < editor.text.len() => {
                let end = editor.after(editor.cursor);
                editor.delete(editor.cursor, end, true);
            }
            KeyCode::Left => editor.cursor = editor.before(editor.cursor),
            KeyCode::Right => editor.cursor = editor.after(editor.cursor),
            KeyCode::Home => editor.cursor = editor.start(editor.cursor),
            KeyCode::End => editor.cursor = editor.end(editor.cursor),
            KeyCode::Up | KeyCode::Down => {
                let down = key.code == KeyCode::Down;
                match editor.vertical(editor.cursor, down) {
                    Some(at) => editor.cursor = at,
                    None => self.recall(!down),
                }
            }
            _ => {}
        }
        if let Err(error) = result {
            self.message = error.name().into();
        }
        Action::None
    }
    fn normal_key(&mut self, key: KeyEvent) -> Action {
        let ch = match key.code {
            KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.pending.clear();
                self.editor.undo(true);
                return Action::None;
            }
            KeyCode::Char(_) if key.modifiers.contains(KeyModifiers::CONTROL) => '\0',
            KeyCode::Char(ch) => ch,
            KeyCode::Left | KeyCode::Backspace => 'h',
            KeyCode::Right => 'l',
            KeyCode::Up => 'k',
            KeyCode::Down => 'j',
            KeyCode::Home => '0',
            KeyCode::End => '$',
            KeyCode::Delete => 'x',
            KeyCode::Enter => {
                self.pending.clear();
                return self.submit();
            }
            _ => '\0',
        };
        if ch == '\0' {
            self.pending.clear();
            return Action::None;
        }
        self.pending.push(ch);
        match editor::parse(&self.pending) {
            Parsed::Pending if self.pending.len() < PENDING_LIMIT => Action::None,
            Parsed::Done(command) => {
                self.pending.clear();
                self.normal(command, true)
            }
            _ => {
                self.pending.clear();
                Action::None
            }
        }
    }
    /// Run a parsed normal-mode command. `record` keeps a change for `.`.
    fn normal(&mut self, command: Normal, record: bool) -> Action {
        let changes = match command.act {
            Act::Key('v') => return Action::Edit,
            Act::Key(key @ (':' | '/')) => {
                self.command = Some(key.into());
                return Action::None;
            }
            Act::Key(key @ ('n' | 'N')) => {
                self.search(key == 'n');
                return Action::None;
            }
            Act::Key('.') => {
                self.repeat(command.count);
                return Action::None;
            }
            Act::Move(_) | Act::Operate('y', _) | Act::Key('u') => false,
            _ => true,
        };
        match self.editor.apply(command) {
            Err(error) => self.message = error.name().into(),
            Ok(Effect::Edge(down)) => {
                for _ in 0..command.count.unwrap_or(1).min(self.history.len()) {
                    self.recall(!down);
                }
            }
            Ok(Effect::Insert(continued)) => self.insert(continued),
            Ok(Effect::None) => {}
        }
        if changes && record {
            let change = Change {
                command,
                typed: Vec::new(),
                bytes: 0,
            };
            if self.mode == Mode::Insert {
                self.recording = Some(change);
            } else {
                self.last_change = Some(change);
            }
        }
        Action::None
    }
    /// Keep insert-mode input for `.`, within the prompt limit.
    fn record(&mut self, typed: Typed, bytes: usize) {
        if let Some(change) = &mut self.recording {
            change.bytes += bytes;
            if change.bytes > INPUT_LIMIT {
                self.recording = None;
            } else {
                change.typed.push(typed);
            }
        }
    }
    fn normal_mode(&mut self) {
        self.mode = Mode::Normal;
        self.editor.grouped = false;
        self.editor.left();
        if let Some(change) = self.recording.take() {
            self.last_change = Some(change);
        }
    }
    /// Repeat the last change; a count replaces its count.
    fn repeat(&mut self, count: Option<usize>) {
        let Some(mut change) = self.last_change.clone() else {
            return;
        };
        if count.is_some() {
            change.command.count = count;
        }
        self.normal(change.command, false);
        if self.mode == Mode::Insert {
            for typed in &change.typed {
                match typed {
                    Typed::Key(key) => {
                        self.insert_key(*key);
                    }
                    Typed::Paste(text) => self.paste(text),
                }
            }
            self.normal_mode();
        }
        self.last_change = Some(change);
    }
    /// Show the next older (or newer) sent prompt that holds the `/` text.
    fn search(&mut self, older: bool) {
        if self.pattern.is_empty() {
            self.message = "NoSearch".into();
            return;
        }
        let holds = |i: &usize| self.history[*i].contains(&self.pattern);
        let found = match (older, self.recall) {
            (true, at) => (0..at.unwrap_or(self.history.len())).rev().find(holds),
            (false, Some(at)) => (at + 1..self.history.len()).find(holds),
            (false, None) => None,
        };
        let Some(index) = found else {
            self.message = "NotFound".into();
            return;
        };
        if self.recall.is_none() {
            self.draft = self.editor.text.clone();
        }
        self.recall = Some(index);
        self.editor.set(self.history[index].clone());
    }
    /// Enter insert mode. `continued` joins the typing to the change that led here.
    fn insert(&mut self, continued: bool) {
        self.mode = Mode::Insert;
        self.editor.grouped = continued;
    }
    fn command_key(&mut self, key: KeyEvent) -> Action {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let command = self.command.as_mut().unwrap();
        match key.code {
            KeyCode::Esc => self.command = None,
            KeyCode::Backspace if command.len() == 1 => self.command = None,
            KeyCode::Backspace => {
                command.pop();
            }
            KeyCode::Char('u') if control => command.truncate(1),
            KeyCode::Enter => {
                let line = self.command.take().unwrap();
                let (kind, text) = line.split_at(1);
                if kind == "/" {
                    if !text.is_empty() {
                        self.pattern = text.into();
                    }
                    self.search(true);
                    return Action::None;
                }
                match parse(text) {
                    Ok(command) => return Action::Run(command),
                    Err(error) if !text.trim().is_empty() => self.message = error.name().into(),
                    Err(_) => {}
                }
            }
            KeyCode::Tab if command.starts_with(':') => {
                let typed = command[1..].to_owned();
                let text = self.complete(&typed);
                self.command = Some(format!(":{text}"));
            }
            KeyCode::Char(ch) if !control && command.len() < COMMAND_LIMIT => command.push(ch),
            _ => {}
        }
        Action::None
    }
    /// Complete the last word of a command line. Several matches extend to
    /// their common prefix and are listed in the message.
    fn complete(&mut self, text: &str) -> String {
        let (head, word) = match text.rfind(' ') {
            Some(index) => (&text[..=index], &text[index + 1..]),
            None => ("", text),
        };
        let options: Vec<String> = match head.split_whitespace().next() {
            None => COMMANDS.iter().map(|c| c.to_string()).collect(),
            Some("profile") => self.meta.profiles.clone(),
            Some("effort") => self.meta.efforts.iter().map(|e| e.label().into()).collect(),
            Some("set") => vec!["reasoning".into(), "noreasoning".into()],
            Some(_) => Vec::new(),
        };
        let matches: Vec<&String> = options.iter().filter(|o| o.starts_with(word)).collect();
        let Some(first) = matches.first() else {
            return text.into();
        };
        if matches.len() == 1 {
            let space = if head.is_empty()
                && !matches!(first.as_str(), "new" | "sessions" | "help" | "q")
            {
                " "
            } else {
                ""
            };
            return format!("{head}{first}{space}");
        }
        let mut common = first.as_str();
        for other in &matches[1..] {
            let same = common
                .char_indices()
                .zip(other.chars())
                .find(|((_, a), b)| a != b)
                .map_or(common.len().min(other.len()), |((i, _), _)| i);
            common = &common[..same];
        }
        self.message = safe(
            &matches
                .iter()
                .map(|m| m.as_str())
                .collect::<Vec<_>>()
                .join(" "),
        );
        format!("{head}{common}")
    }

    /// The prompt as the user sees it once sent.
    pub fn user(&mut self, text: &str) {
        self.turn = UsageTotal::default();
        self.out.push(Line::new(Style::Plain, ""));
        for (index, line) in text.split('\n').enumerate() {
            let prefix = if index == 0 { "> " } else { "  " };
            self.out
                .push(Line::new(Style::Bold, &format!("{prefix}{line}")));
        }
    }
    fn stream(&mut self, style: Style, text: &str) {
        if style != self.stream_style {
            self.flush();
            self.stream_style = style;
        }
        let width = self.limit();
        for (index, part) in text.split('\n').enumerate() {
            if index > 0 {
                let rows = wrap(&std::mem::take(&mut self.stream), width);
                for row in rows {
                    self.out.push(Line {
                        style,
                        text: row,
                        note: String::new(),
                    });
                }
            }
            for ch in part.chars() {
                shown(ch, &mut self.stream);
            }
            let mut rows = wrap(&self.stream, width);
            if rows.len() > 1 {
                self.stream = rows.pop().unwrap();
                for row in rows {
                    self.out.push(Line {
                        style,
                        text: row,
                        note: String::new(),
                    });
                }
            }
        }
    }
    fn flush(&mut self) {
        if !self.stream.is_empty() {
            let text = std::mem::take(&mut self.stream);
            self.out.push(Line {
                style: self.stream_style,
                text,
                note: String::new(),
            });
        }
    }
    fn message(&mut self, message: &Message) {
        match message.role {
            Role::System => {}
            Role::User => self.user(message.content.as_deref().unwrap_or("")),
            Role::Assistant => {
                if !self.streamed {
                    if let Some(reasoning) = message.reasoning.as_deref().filter(|_| self.reasoning)
                    {
                        self.stream(Style::Dim, reasoning);
                    }
                    if let Some(text) = &message.content {
                        self.stream(Style::Plain, text);
                    }
                }
                self.flush();
                self.streamed = false;
                for call in &message.tool_calls {
                    let command = crate::conversation::arguments(&call.function.arguments)
                        .map_or_else(|_| "?".into(), |args| args.command);
                    self.calls.push(Call {
                        id: call.id.clone(),
                        command,
                    });
                }
            }
            Role::Tool => {
                let index = self
                    .calls
                    .iter()
                    .position(|call| Some(&call.id) == message.tool_call_id.as_ref());
                let command = index.map_or_else(|| "?".into(), |i| self.calls.remove(i).command);
                let result = crate::json::parse::<Value>(
                    message.content.as_deref().unwrap_or("").as_bytes(),
                )
                .unwrap_or_default();
                self.result(&command, &result);
            }
        }
    }
    /// `$ command` with its status, then the last lines of output.
    fn result(&mut self, command: &str, result: &Value) {
        let mut note = Vec::new();
        match (result["status"].as_str(), result["exit_code"].as_i64()) {
            (Some("exited"), Some(code)) => note.push(format!("exit {code}")),
            (Some("signaled"), _) => {
                note.push(format!("signal {}", result["signal"].as_i64().unwrap_or(0)))
            }
            (Some(status), _) => note.push(status.into()),
            (None, _) => note.push("unknown".into()),
        }
        if let Some(error) = result["error_name"].as_str() {
            note.push(error.into());
        }
        let output = result["output"].as_str().unwrap_or("");
        let binary = result["encoding"] == "base64";
        let lines = output.lines().count();
        if !binary && lines > 0 {
            note.push(format!("{lines} line{}", if lines == 1 { "" } else { "s" }));
        }
        let artifact = result["artifact"]
            .as_str()
            .and_then(|a| a.strip_prefix("tool-")?.strip_suffix(".bin")?.parse().ok());
        if let Some(n) = artifact {
            note.push(format!(":out {n}"));
            self.last_artifact = Some(n);
        }
        let mut first = command.lines().next().unwrap_or("").to_owned();
        if command.contains('\n') {
            first.push_str(" …");
        }
        let width = self.limit();
        self.out.push(Line {
            style: Style::Dim,
            text: clip(&safe(&format!("$ {first}")), width),
            note: safe(&note.join(" · ")),
        });
        if binary {
            self.out.push(Line::new(Style::Dim, "  (binary)"));
        } else {
            let skip = lines.saturating_sub(TAIL_LINES);
            for line in output.lines().skip(skip) {
                let text = clip(&safe(&format!("  {line}")), width);
                self.out.push(Line {
                    style: Style::Dim,
                    text,
                    note: String::new(),
                });
            }
        }
    }
    pub fn update(&mut self, update: Update) {
        match update {
            Update::Started => self.activity = Some("working"),
            Update::Text(text) => {
                self.activity = Some("working");
                self.streamed = true;
                self.stream(Style::Plain, &text);
            }
            Update::Reasoning(text) if self.reasoning => self.stream(Style::Dim, &text),
            Update::Reasoning(_) => self.activity = Some("thinking"),
            Update::Retry(error) => {
                self.activity = Some("retrying");
                self.message = error.into();
            }
            Update::Assistant(message, usage) => {
                self.usage.add(usage);
                self.turn.add(usage);
                self.message(&message);
            }
            Update::Tool(message) => self.message(&message),
            Update::Warning(text) => self.message = safe(&text),
        }
    }
    /// Commit the full, escaped request. The live area asks the question.
    pub fn ask(&mut self, request: &ApprovalRequest) {
        self.flush();
        self.out
            .push(Line::new(Style::Bold, "? run this command once?"));
        self.out.push(Line {
            style: Style::Plain,
            text: format!("  {}", request.command.as_bytes().escape_ascii()),
            note: String::new(),
        });
        self.out.push(Line {
            style: Style::Dim,
            text: format!(
                "  cwd {} · shell {} · timeout {} ms",
                request.cwd.as_os_str().as_encoded_bytes().escape_ascii(),
                request.shell.as_os_str().as_encoded_bytes().escape_ascii(),
                request.timeout_ms
            ),
            note: String::new(),
        });
        self.asking = true;
    }
    pub fn answered(&mut self, allowed: bool) {
        self.asking = false;
        self.note(if allowed {
            "  approved once"
        } else {
            "  denied"
        });
    }
    /// End the turn with one line: how long it took, its tokens, and cost.
    pub fn finished(&mut self, result: &Result<Outcome>, elapsed: Duration) {
        self.flush();
        self.calls.clear();
        self.streamed = false;
        self.activity = None;
        self.asking = false;
        let secs = elapsed.as_secs_f64();
        let mut parts = vec![match secs < 60.0 {
            true => format!("{secs:.1}s"),
            false => format!("{}m{:02}s", elapsed.as_secs() / 60, elapsed.as_secs() % 60),
        }];
        if self.turn.complete && self.turn.last.is_some() {
            parts.push(format!(
                "{} in, {} out",
                thousands(self.turn.prompt),
                thousands(self.turn.completion)
            ));
            parts.extend(self.cost(&self.turn));
        }
        match result {
            Ok(Outcome::Completed) => {}
            Ok(Outcome::ApprovalRequired) => self.message = "approval_required".into(),
            Err(error) => {
                self.usage.complete = false;
                parts.insert(0, format!("turn failed: {}", error.name()));
            }
        }
        self.note(&format!("  {}", parts.join(" · ")));
    }
    /// Provider-reported cost, else an estimate from profile rates.
    fn cost(&self, usage: &UsageTotal) -> Option<String> {
        match (usage.provider_cost(), self.meta.cost) {
            (Some(cost), _) => Some(format!("${cost:.4}")),
            (None, Some(rates)) => usage.estimate(&rates).map(|e| format!("~${e:.4}")),
            (None, None) => None,
        }
    }
    /// Show the end of a recorded conversation and offer its prompts as history.
    pub fn replay(&mut self, messages: &[Message], usage: UsageTotal) {
        for message in messages.iter().filter(|m| m.role == Role::User) {
            self.remember(message.content.as_deref().unwrap_or(""));
        }
        let shown = messages.iter().filter(|m| m.role != Role::System).count();
        let skip = shown.saturating_sub(REPLAY_LIMIT);
        if skip > 0 {
            self.note(&format!("{skip} earlier messages not shown"));
        }
        self.calls.clear();
        for message in messages
            .iter()
            .filter(|m| m.role != Role::System)
            .skip(skip)
        {
            self.message(message);
        }
        self.calls.clear();
        self.usage = usage;
    }

    /// The status line in `width` columns. Parts in display order, each with
    /// a rank: when the line is too wide, the highest rank goes first.
    pub fn status(&self, width: usize) -> String {
        let mut parts: Vec<(u8, String)> = Vec::new();
        if self.mode == Mode::Normal && self.command.is_none() && !self.asking {
            parts.push((0, "NORMAL".to_owned()));
        }
        if !self.message.is_empty() {
            parts.push((1, self.message.clone()));
        }
        parts.push((4, safe(&self.meta.head)));
        let filled = self
            .usage
            .last
            .map(|usage| usage.prompt_tokens + usage.completion_tokens);
        match (filled, self.meta.context_tokens) {
            (Some(filled), Some(max)) => {
                parts.push((2, format!("ctx {}/{}", thousands(filled), thousands(max))))
            }
            (Some(filled), None) => parts.push((2, format!("ctx {}", thousands(filled)))),
            _ => {}
        }
        // No cost before the first response: zero would be noise.
        if filled.is_some() {
            parts.extend(self.cost(&self.usage).map(|cost| (3, cost)));
        }
        if let Some(activity) = self.activity {
            parts.push((0, activity.into()));
        }
        if self.meta.http {
            parts.push((1, "HTTP".into()));
        }
        loop {
            let line = (parts.iter().map(|(_, part)| part.as_str()))
                .collect::<Vec<_>>()
                .join(" · ");
            if line.width() <= width || parts.len() == 1 {
                return clip(&line, width);
            }
            let drop = (0..parts.len()).max_by_key(|&i| parts[i].0).unwrap();
            parts.remove(drop);
        }
    }
    /// The redrawn rows below the scrollback, at most `height`, and the
    /// cursor's row and column.
    pub fn live(&self, height: usize) -> (Vec<Line>, usize, usize) {
        let width = self.limit();
        let dim = |text: String| Line {
            style: Style::Dim,
            text: clip(&text, width),
            note: String::new(),
        };
        let mut top = Vec::new();
        if !self.stream.is_empty() {
            top.push(Line {
                style: self.stream_style,
                text: clip(&self.stream, width),
                note: String::new(),
            });
        }
        for call in &self.calls {
            let first = call.command.lines().next().unwrap_or("");
            top.push(dim(safe(&format!("$ {first}"))));
        }
        let (mut rows, mut row, column) = if self.asking {
            let text = "? y runs once · n denies · esc cancels the turn";
            let text = clip(text, width);
            let column = text.width();
            (vec![Line::new(Style::Bold, &text)], 0, column)
        } else if let Some(command) = &self.command {
            let text = clip(&safe(command), width);
            let column = text.width();
            (vec![Line::new(Style::Plain, &text)], 0, column)
        } else {
            let (rows, row, column) = self.editor.rows(width);
            let rows = rows
                .into_iter()
                .map(|text| Line {
                    style: Style::Plain,
                    text,
                    note: String::new(),
                })
                .collect();
            (rows, row, column)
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
        lines.push(dim(self.status(width)));
        (lines, row, column)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::Call as ToolCall;

    fn state() -> State {
        State::new(Meta {
            profiles: vec!["fast".into(), "fable".into(), "local".into()],
            efforts: vec![Effort::Low, Effort::High],
            head: "fast".into(),
            ..Meta::default()
        })
    }
    fn press(state: &mut State, keys: &str) -> Action {
        let mut last = Action::None;
        for ch in keys.chars() {
            let code = match ch {
                '\r' => KeyCode::Enter,
                '\x1b' => KeyCode::Esc,
                '\t' => KeyCode::Tab,
                '\x08' => KeyCode::Backspace,
                ch => KeyCode::Char(ch),
            };
            last = state.key(KeyEvent::new(code, KeyModifiers::NONE));
        }
        last
    }
    fn control(state: &mut State, ch: char) -> Action {
        state.key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL))
    }
    fn texts(lines: &[Line]) -> Vec<&str> {
        lines.iter().map(|line| line.text.as_str()).collect()
    }

    #[test]
    fn insert_mode_sends_and_keeps_history() {
        let mut ui = state();
        assert_eq!(press(&mut ui, "hello\r"), Action::Send("hello".into()));
        assert_eq!(ui.editor.text, "");
        assert_eq!(press(&mut ui, "   \r"), Action::None);
        ui.editor.clear();
        ui.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(ui.editor.text, "hello");
        ui.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(ui.editor.text, "");
        // A newline, then Up moves within the prompt before reaching history.
        press(&mut ui, "ab");
        ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        press(&mut ui, "c");
        ui.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!((ui.editor.text.as_str(), ui.editor.cursor), ("ab\nc", 1));
        ui.activity = Some("working");
        assert_eq!(press(&mut ui, "\r"), Action::None);
        assert_eq!(ui.message, "Busy");
        assert_eq!(control(&mut ui, 'c'), Action::Cancel);
        ui.activity = None;
        assert_eq!(control(&mut ui, 'c'), Action::None);
        assert_eq!(ui.editor.text, "");
        assert_eq!(control(&mut ui, 'c'), Action::Quit);
        assert_eq!(control(&mut ui, 'd'), Action::Quit);
    }

    #[test]
    fn normal_mode_motions_and_edits() {
        let mut ui = state();
        press(&mut ui, "one two.three");
        press(&mut ui, "\x1b");
        assert_eq!(ui.mode, Mode::Normal);
        assert_eq!(ui.editor.cursor, 12, "esc steps left onto the last char");
        press(&mut ui, "0w");
        assert_eq!(ui.editor.cursor, 4);
        press(&mut ui, "w");
        assert_eq!(ui.editor.cursor, 7, "punctuation is its own word");
        press(&mut ui, "e");
        assert_eq!(ui.editor.cursor, 12);
        press(&mut ui, "bb");
        assert_eq!(ui.editor.cursor, 7);
        press(&mut ui, "$x");
        assert_eq!(ui.editor.text, "one two.thre");
        press(&mut ui, "0D");
        assert_eq!(ui.editor.text, "");
        press(&mut ui, "u");
        assert_eq!(ui.editor.text, "one two.thre");
        press(&mut ui, "Afoo\x1b");
        assert_eq!(ui.editor.text, "one two.threfoo");
        press(&mut ui, "u");
        assert_eq!(
            ui.editor.text, "one two.thre",
            "typed text is one undo step"
        );
        press(&mut ui, "obar\x1bkdd");
        assert_eq!(ui.editor.text, "bar");
        press(&mut ui, "ccbaz\x1b");
        assert_eq!(ui.editor.text, "baz");
        press(&mut ui, "u");
        assert_eq!(ui.editor.text, "bar");
        press(&mut ui, "Iq\x1b");
        assert_eq!(ui.editor.text, "qbar");
        assert_eq!(press(&mut ui, "v"), Action::Edit);
        assert_eq!(press(&mut ui, "\r"), Action::Send("qbar".into()));
        assert_eq!(ui.mode, Mode::Insert);
        // Alt-x arrives as Esc x.
        press(&mut ui, "ab");
        ui.key(KeyEvent::new(KeyCode::Char('0'), KeyModifiers::ALT));
        assert_eq!((ui.mode, ui.editor.cursor), (Mode::Normal, 0));
    }

    #[test]
    fn dot_repeats_changes_and_slash_searches_sent_prompts() {
        let mut ui = state();
        press(&mut ui, "one two three four\x1b0dw.");
        assert_eq!(ui.editor.text, "three four");
        press(&mut ui, "ciwTHREE\x1bw.");
        assert_eq!(ui.editor.text, "THREE THREE");
        press(&mut ui, "0x2.");
        assert_eq!(ui.editor.text, "EE THREE", "a count replaces the count");
        press(&mut ui, "u");
        assert_eq!(ui.editor.text, "HREE THREE");
        control(&mut ui, 'r');
        assert_eq!(ui.editor.text, "EE THREE");
        press(&mut ui, "d\x1bx");
        assert_eq!(ui.editor.text, "E THREE", "esc drops a pending operator");

        ui.editor.clear();
        ui.mode = Mode::Insert;
        for prompt in ["fix alpha", "beta", "fix gamma"] {
            press(&mut ui, &format!("{prompt}\r"));
        }
        press(&mut ui, "draft\x1b/fix\r");
        assert_eq!(ui.editor.text, "fix gamma");
        press(&mut ui, "n");
        assert_eq!(ui.editor.text, "fix alpha");
        press(&mut ui, "n");
        assert_eq!(
            (ui.editor.text.as_str(), ui.message.as_str()),
            ("fix alpha", "NotFound")
        );
        press(&mut ui, "N");
        assert_eq!(ui.editor.text, "fix gamma");
        press(&mut ui, "jj");
        assert_eq!(ui.editor.text, "draft", "j past the end returns the draft");
        press(&mut ui, "/zzz\r");
        assert_eq!(ui.message, "NotFound");
    }

    #[test]
    fn history_and_input_are_bounded() {
        let mut ui = state();
        let big = "x".repeat(HISTORY_LIMIT / 3);
        for n in 0..5 {
            ui.remember(&format!("{n}{big}"));
        }
        assert!(ui.history_bytes <= HISTORY_LIMIT);
        assert_eq!(ui.history.len(), 2);
        assert!(ui.history[0].starts_with('3'));
        ui.remember(&"y".repeat(HISTORY_LIMIT + 1));
        assert_eq!(ui.history.len(), 2);
        let long = "z".repeat(INPUT_LIMIT);
        ui.editor.clear();
        ui.paste(&long);
        ui.paste("more");
        assert_eq!(ui.message, "InputLimit");
        assert_eq!(ui.editor.text.len(), INPUT_LIMIT);
    }

    #[test]
    fn commands_parse_and_complete() {
        assert_eq!(parse("new"), Ok(Command::New));
        assert_eq!(parse("profile x"), Ok(Command::Profile(Some("x".into()))));
        assert_eq!(parse("resume 2"), Ok(Command::Resume(2)));
        assert_eq!(parse("out"), Ok(Command::Out(None)));
        assert_eq!(parse("rewind"), Ok(Command::Rewind(1)));
        assert_eq!(parse("rewind 3"), Ok(Command::Rewind(3)));
        assert_eq!(parse("set noreasoning"), Ok(Command::Reasoning(false)));
        for bad in [
            "new x",
            "resume",
            "resume x",
            "out y",
            "rewind x",
            "set",
            "q q",
            "profile a b",
        ] {
            assert_eq!(parse(bad).unwrap_err().name(), "InvalidArgument", "{bad}");
        }
        assert_eq!(parse("nope").unwrap_err().name(), "UnknownCommand");

        let mut ui = state();
        press(&mut ui, "\x1b:pr\t");
        assert_eq!(ui.command.as_deref(), Some(":profile "));
        press(&mut ui, "f\t");
        assert_eq!(ui.command.as_deref(), Some(":profile fa"));
        assert_eq!(ui.message, "fast fable");
        press(&mut ui, "s\t");
        assert_eq!(ui.command.as_deref(), Some(":profile fast"));
        assert_eq!(
            press(&mut ui, "\r"),
            Action::Run(Command::Profile(Some("fast".into())))
        );
        assert_eq!(ui.command, None);
        press(&mut ui, ":bogus\r");
        assert_eq!(ui.message, "UnknownCommand");
        press(&mut ui, ":\x08");
        assert_eq!(ui.command, None, "backspace on an empty line closes it");
        // Insert mode: a prompt that starts with ':' is a command.
        press(&mut ui, "i:eff\t");
        assert_eq!(ui.editor.text, ":effort ");
        press(&mut ui, "\t");
        assert_eq!(ui.message, "low high");
        assert_eq!(
            press(&mut ui, "h\t\r"),
            Action::Run(Command::Effort(Some("high".into())))
        );
        assert_eq!(
            press(&mut ui, " :not a command\r"),
            Action::Send(" :not a command".into())
        );
    }

    #[test]
    fn streamed_text_commits_full_rows_and_keeps_one_live() {
        let mut ui = state();
        ui.width = 11;
        ui.update(Update::Started);
        ui.update(Update::Text("hello wor".into()));
        assert!(ui.take().is_empty());
        ui.update(Update::Text("ld and more\nnext".into()));
        assert_eq!(texts(&ui.take()), ["hello", "world and", "more"]);
        let (live, _, _) = ui.live(10);
        assert_eq!(live[0].text, "next");
        let mut message = Message::text(Role::Assistant, "hello world and more\nnext".into());
        message.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"seq 4","cwd":"."}"#.into(),
        ));
        ui.update(Update::Assistant(message, None));
        assert_eq!(
            texts(&ui.take()),
            ["next"],
            "streamed text is not printed twice"
        );
        let (live, _, _) = ui.live(10);
        assert_eq!(live[0].text, "$ seq 4");
        let mut result = Message::text(
            Role::Tool,
            r#"{"status":"exited","exit_code":0,"encoding":"utf8","output":"a\nb\nc\nd\n","artifact":"tool-3.bin"}"#.into(),
        );
        result.tool_call_id = Some("one".into());
        ui.update(Update::Tool(result));
        let lines = ui.take();
        assert_eq!(texts(&lines), ["$ seq 4", "  b", "  c", "  d"]);
        assert_eq!(lines[0].note, "exit 0 · 4 lines · :out 3");
        assert_eq!(ui.last_artifact, Some(3));
        // Hidden reasoning shows as activity only.
        ui.update(Update::Reasoning("hmm".into()));
        assert_eq!(ui.activity, Some("thinking"));
        assert!(ui.take().is_empty());
        ui.finished(&Err(Error::new("Canceled")), Duration::ZERO);
        assert_eq!(texts(&ui.take()), ["  turn failed: Canceled · 0.0s"]);
        assert_eq!(ui.activity, None);
    }

    #[test]
    fn output_is_escaped_and_approval_shows_exact_bytes() {
        let mut ui = state();
        ui.update(Update::Text("a\x1b[2J\u{202e}b\tc\n".into()));
        assert_eq!(texts(&ui.take()), ["a\\u{1b}[2J\\u{202e}b    c"]);
        ui.ask(&ApprovalRequest {
            tool_call_id: "one".into(),
            command: "echo \x1b[2J\u{200b}\n\t".into(),
            cwd: "/fixture".into(),
            shell: "/bin/sh".into(),
            timeout_ms: 1000,
        });
        let lines = ui.take();
        assert_eq!(lines[1].text, "  echo \\x1b[2J\\xe2\\x80\\x8b\\n\\t");
        assert_eq!(
            lines[2].text,
            "  cwd /fixture · shell /bin/sh · timeout 1000 ms"
        );
        let (live, row, _) = ui.live(10);
        assert!(live[row].text.starts_with("? y runs once"));
    }

    #[test]
    fn live_area_fits_the_terminal_and_status_reports_usage() {
        let mut ui = state();
        ui.width = 20;
        ui.editor.set("line\n".repeat(30));
        let (live, row, column) = ui.live(8);
        assert_eq!(live.len(), 8);
        assert_eq!((row, column), (6, 2), "cursor row stays above the status");
        assert!(live.iter().all(|line| line.text.width() < 20));
        ui.meta.context_tokens = Some(10_000);
        ui.meta.cost = Some(Cost {
            input_usd_per_million: 1.0,
            output_usd_per_million: 2.0,
            cache_read_usd_per_million: None,
            cache_write_usd_per_million: None,
        });
        ui.usage.add(Some(Usage {
            prompt_tokens: 1000,
            completion_tokens: 100,
            total_tokens: 1100,
            cached_tokens: None,
            cache_write_tokens: None,
            cost_usd: None,
        }));
        ui.mode = Mode::Normal;
        assert_eq!(ui.status(80), "NORMAL · fast · ctx 1.1k/10k · ~$0.0012");
        ui.meta.head = "work gpt-5 high".into();
        ui.activity = Some("working");
        ui.meta.http = true;
        assert_eq!(ui.status(38), "NORMAL · ctx 1.1k/10k · working · HTTP");
        assert_eq!(ui.status(24), "NORMAL · working · HTTP");
        assert_eq!(ui.status(4), "NORM");

        ui.user("hi");
        ui.update(Update::Started);
        ui.update(Update::Assistant(
            Message::text(Role::Assistant, "ok".into()),
            Some(Usage {
                prompt_tokens: 850,
                completion_tokens: 2500,
                total_tokens: 3350,
                cached_tokens: None,
                cache_write_tokens: None,
                cost_usd: None,
            }),
        ));
        ui.finished(&Ok(Outcome::Completed), Duration::from_millis(3240));
        let out = ui.take();
        assert_eq!(
            texts(&out).last(),
            Some(&"  3.2s · 850 in, 2.5k out · ~$0.0059")
        );
        ui.user("again");
        ui.finished(&Err(Error::new("Canceled")), Duration::from_secs(75));
        let out = ui.take();
        assert_eq!(texts(&out).last(), Some(&"  turn failed: Canceled · 1m15s"));
    }

    #[test]
    fn rewind_returns_the_prompt_and_keeps_the_draft() {
        let mut ui = state();
        press(&mut ui, "draft\x1b");
        ui.rewound(2, "earlier".into(), UsageTotal::default());
        assert_eq!(
            (ui.editor.text.as_str(), ui.mode),
            ("earlier", Mode::Insert)
        );
        assert_eq!(
            texts(&ui.take()),
            ["rewound 2 prompts; the model no longer sees them"]
        );
        ui.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(ui.editor.text, "draft");
    }

    #[test]
    fn replay_shows_the_end_and_fills_history() {
        let mut ui = state();
        let mut messages = vec![Message::text(Role::System, "sys".into())];
        for n in 0..40 {
            messages.push(Message::text(Role::User, format!("q{n}")));
            messages.push(Message::text(Role::Assistant, format!("a{n}")));
        }
        ui.replay(&messages, UsageTotal::default());
        let lines = ui.take();
        assert_eq!(lines[0].text, "16 earlier messages not shown");
        assert_eq!(lines.last().unwrap().text, "a39");
        assert_eq!(ui.history.len(), 40);
    }
}
