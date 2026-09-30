//! A plain transcript, one editor line, one status line. No widget framework.
use crate::{
    app::{self, ApprovalRequest, Presentation},
    cancel::{self, Flag},
    config::{Config, Effort},
    conversation::{self, Message, Role, UsageTotal},
    error::{Error, Result},
    policy::Approval,
    session,
    tui_config::{Field, Settings},
};
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
    },
    execute, queue,
    style::{
        Attribute, Color, Print, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor,
    },
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use serde_json::Value;
use std::{
    collections::VecDeque,
    io::{self, IsTerminal, Write},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::Ordering,
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError},
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const INPUT_LIMIT: usize = 256 * 1024;
const DISPLAY_LIMIT: usize = 8 * 1024 * 1024;
const ROW_LIMIT: usize = 20_000;
/// Retained picker rows. Older valid sessions are counted, not read.
const SESSION_LIMIT: usize = 64;

pub fn require_terminal() -> Result<()> {
    if !io::stdin().is_terminal()
        || !io::stdout().is_terminal()
        || std::env::var("TERM").as_deref() == Ok("dumb")
    {
        return Err(Error::new("TuiRequiresTerminal"));
    }
    Ok(())
}

struct Terminal;
impl Terminal {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        let guard = Self;
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste,
            Hide
        )?;
        Ok(guard)
    }
}
fn restore_terminal() {
    let _ = execute!(
        io::stdout(),
        SetAttribute(Attribute::Reset),
        ResetColor,
        Show,
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen
    );
    let _ = terminal::disable_raw_mode();
}
impl Drop for Terminal {
    fn drop(&mut self) {
        restore_terminal();
    }
}

enum Update {
    Event(Value),
    Approval(ApprovalRequest, SyncSender<Approval>),
    Finished(Result<&'static str>),
}
struct Worker {
    receiver: Option<Receiver<Update>>,
    cancel: Arc<Flag>,
    thread: Option<JoinHandle<()>>,
}
impl Worker {
    fn start(cfg: Config, path: PathBuf, prompt: String) -> Result<Self> {
        let (sender, receiver) = mpsc::sync_channel(8);
        let flag = Arc::new(Flag::new(false));
        let cancel = flag.clone();
        let thread = thread::Builder::new().name("turn".into()).spawn(move || {
            let result = app::run(
                &cfg,
                &prompt,
                &path,
                &mut Presentation::Events {
                    emit: &mut |event| send(&sender, Update::Event(event.clone()), &flag),
                    approve: &mut |request| await_approval(&sender, request, &flag),
                },
                &flag,
            );
            // Sending completion does not depend on the canceled flag. Dropping
            // the receiver releases a blocked sender before the worker is joined.
            let _ = sender.send(Update::Finished(result));
        })?;
        Ok(Self {
            receiver: Some(receiver),
            cancel,
            thread: Some(thread),
        })
    }
    fn stop(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
    fn join(&mut self) -> Result<()> {
        self.receiver.take();
        self.thread
            .take()
            .unwrap()
            .join()
            .map_err(|_| Error::new("WorkerFailed"))
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
        self.receiver.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
fn send(sender: &SyncSender<Update>, mut update: Update, flag: &Flag) -> Result<()> {
    loop {
        match sender.try_send(update) {
            Ok(()) => return Ok(()),
            Err(TrySendError::Disconnected(_)) => return Err(Error::new("OutputFailed")),
            Err(TrySendError::Full(value)) => update = value,
        }
        cancel::sleep(flag, Duration::from_millis(5))?;
    }
}

fn await_approval(
    sender: &SyncSender<Update>,
    request: &ApprovalRequest,
    flag: &Flag,
) -> Result<Approval> {
    cancel::check(flag)?;
    // A fresh, single-use reply channel binds this answer to this exact request.
    // Closing it, closing the UI, or cancellation never implies permission.
    let (reply, receiver) = mpsc::sync_channel(1);
    send(sender, Update::Approval(request.clone(), reply), flag)?;
    loop {
        cancel::check(flag)?;
        match receiver.recv_timeout(Duration::from_millis(33)) {
            Ok(choice) => {
                cancel::check(flag)?;
                return Ok(choice);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err(Error::new("Canceled")),
        }
    }
}

const APPROVE_BUTTON: &str = "[Approve once: Ctrl-Y]";
const DENY_BUTTON: &str = "[Deny: Ctrl-N / Enter]";
const DENY_COLUMN: usize = APPROVE_BUTTON.len() + 2;

struct PendingApproval {
    request: ApprovalRequest,
    reply: SyncSender<Approval>,
    scroll: usize,
    reviewed: usize,
    total: usize,
    width: usize,
    height: usize,
}
impl PendingApproval {
    fn new(request: ApprovalRequest, reply: SyncSender<Approval>) -> Self {
        Self {
            request,
            reply,
            scroll: 0,
            reviewed: 0,
            total: 0,
            width: 0,
            height: 0,
        }
    }
    fn rows(&self, width: usize) -> VecDeque<Row> {
        let text = format!(
            "Approval required — run this command once?\nTool call: \"{}\"\n\nCommand (byte escapes shown):\n  \"{}\"\n\nWorking directory: \"{}\"\nShell: \"{}\"\nTimeout: {} ms\n\nUses this turn's fixed environment. No policy changes.\nDeny returns a denied result to the model; Esc cancels the turn.",
            self.request.tool_call_id.as_bytes().escape_ascii(),
            self.request.command.as_bytes().escape_ascii(),
            self.request
                .cwd
                .as_os_str()
                .as_encoded_bytes()
                .escape_ascii(),
            self.request
                .shell
                .as_os_str()
                .as_encoded_bytes()
                .escape_ascii(),
            self.request.timeout_ms,
        );
        let mut rows = VecDeque::new();
        wrap(&text, "", Style::Plain, None, width, &mut rows);
        rows
    }
    fn visible(&mut self, width: usize, height: usize, total: usize) -> usize {
        if self.width != width {
            self.scroll = 0;
            self.reviewed = 0;
        }
        self.width = width;
        self.height = height;
        self.total = total;
        self.scroll = self.scroll.min(total.saturating_sub(height));
        // Approval stays disabled until every row could be reviewed. Jumping to
        // the end cannot skip a hidden command suffix or middle section.
        if self.scroll <= self.reviewed && width >= 60 && height >= 3 {
            self.reviewed = self.reviewed.max((self.scroll + height).min(total));
        }
        self.scroll
    }
    fn ready(&self) -> bool {
        self.total > 0 && self.reviewed == self.total && self.width >= 60 && self.height >= 3
    }
    fn down(&mut self, amount: usize) {
        self.scroll = self
            .scroll
            .saturating_add(amount)
            .min(self.total.saturating_sub(self.height));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Style {
    Plain,
    User,
    Dim,
}
struct Entry {
    style: Style,
    text: String,
    tool: Option<Tool>,
}
struct Tool {
    id: String,
    command: String,
    cwd: String,
    status: String,
    open: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Row {
    text: String,
    style: Style,
    tool: Option<usize>,
}
#[derive(Default)]
struct View {
    cwd: Option<PathBuf>,
    entries: Vec<Entry>,
    partial: Option<usize>,
    reasoning: Option<usize>,
    usage: UsageTotal,
    scroll: Option<usize>,
    selected: Option<usize>,
}
impl View {
    fn note(&mut self, text: impl Into<String>) {
        self.entries.push(Entry {
            style: Style::Dim,
            text: text.into(),
            tool: None,
        });
    }
    fn message(&mut self, message: &Message) -> Result<()> {
        match message.role {
            Role::System => {}
            Role::User => self.entries.push(Entry {
                style: Style::User,
                text: message.content.clone().unwrap_or_default(),
                tool: None,
            }),
            Role::Assistant => {
                let text = message.content.clone().unwrap_or_default();
                if let Some(index) = self.partial.take() {
                    self.entries[index].text = text;
                } else if !text.is_empty() {
                    self.entries.push(Entry {
                        style: Style::Plain,
                        text,
                        tool: None,
                    });
                }
                for call in &message.tool_calls {
                    let args = conversation::arguments(&call.function.arguments)?;
                    let cwd = match &self.cwd {
                        Some(base) => crate::config::resolve(base, Path::new(&args.cwd))?
                            .to_string_lossy()
                            .into_owned(),
                        None => args.cwd,
                    };
                    self.entries.push(Entry {
                        style: Style::Dim,
                        text: String::new(),
                        tool: Some(Tool {
                            id: call.id.clone(),
                            command: args.command,
                            cwd,
                            status: "pending".into(),
                            open: false,
                        }),
                    });
                }
            }
            Role::Tool => {
                if let Some(entry) = self.entries.iter_mut().find(|entry| {
                    entry
                        .tool
                        .as_ref()
                        .is_some_and(|t| Some(&t.id) == message.tool_call_id.as_ref())
                }) {
                    let result: Value =
                        crate::json::parse(message.content.as_deref().unwrap_or("").as_bytes())?;
                    let tool = entry.tool.as_mut().unwrap();
                    tool.status = result["status"].as_str().unwrap_or("unknown").into();
                    if let Some(code) = result["exit_code"].as_i64() {
                        tool.status.push_str(&format!(" ({code})"));
                    }
                    entry.text = if result["encoding"] == "base64" {
                        "[binary output; see session artifact]".into()
                    } else {
                        result["output"].as_str().unwrap_or("").into()
                    };
                    if let Some(n) = result["omitted_bytes"].as_u64().filter(|n| *n > 0) {
                        entry.text.insert_str(
                            0,
                            &format!("[{n} earlier bytes omitted; see session artifact]\n"),
                        );
                    }
                    if let Some(error) = result["error_name"].as_str() {
                        entry.text.push_str(error);
                    }
                }
            }
        }
        self.check_limit()
    }
    /// Replace the transcript with validated history. The caller owns the
    /// working directory that relative tool paths resolve against.
    fn adopt(&mut self, messages: &[Message], usage: UsageTotal) -> Result<()> {
        self.entries.clear();
        self.partial = None;
        self.reasoning = None;
        self.selected = None;
        self.scroll = None;
        self.usage = usage;
        for message in messages {
            self.message(message)?;
        }
        Ok(())
    }
    fn event(&mut self, event: &Value) -> Result<()> {
        match event["type"].as_str() {
            Some("history") => {
                let open: std::collections::HashSet<_> = self
                    .entries
                    .iter()
                    .filter_map(|e| e.tool.as_ref().filter(|t| t.open).map(|t| t.id.clone()))
                    .collect();
                self.entries.clear();
                self.partial = None;
                self.reasoning = None;
                self.selected = None;
                self.usage = serde_json::from_value(event["usage"].clone())?;
                for message in event["messages"]
                    .as_array()
                    .ok_or(Error::new("InvalidHistory"))?
                {
                    self.message(&serde_json::from_value(message.clone())?)?;
                }
                for entry in &mut self.entries {
                    if let Some(tool) = &mut entry.tool {
                        tool.open = open.contains(&tool.id);
                    }
                }
            }
            Some("delta") => {
                let index = *self.partial.get_or_insert_with(|| {
                    self.entries.push(Entry {
                        style: Style::Plain,
                        text: String::new(),
                        tool: None,
                    });
                    self.entries.len() - 1
                });
                self.entries[index]
                    .text
                    .push_str(event["content"].as_str().unwrap_or(""));
            }
            Some("reasoning") => {
                // The dim trace always precedes the streamed answer it belongs
                // to, even if a provider interleaves the two streams.
                let index = match self.reasoning {
                    Some(index) => index,
                    None => {
                        let index = self.partial.unwrap_or(self.entries.len());
                        self.entries.insert(
                            index,
                            Entry {
                                style: Style::Dim,
                                text: String::new(),
                                tool: None,
                            },
                        );
                        if let Some(partial) = self.partial.as_mut() {
                            *partial += 1;
                        }
                        self.reasoning = Some(index);
                        index
                    }
                };
                self.entries[index]
                    .text
                    .push_str(event["content"].as_str().unwrap_or(""));
            }
            Some("assistant" | "tool") => {
                let message = serde_json::from_value(event["message"].clone())?;
                self.message(&message)?;
                if event["type"] == "assistant" {
                    self.usage
                        .add(serde_json::from_value(event["usage"].clone())?);
                }
            }
            Some("warning") => self.note(event["content"].as_str().unwrap_or("Warning")),
            _ => {}
        }
        self.check_limit()
    }
    fn check_limit(&self) -> Result<()> {
        let bytes: usize = self
            .entries
            .iter()
            .map(|e| {
                e.text.len()
                    + e.tool
                        .as_ref()
                        .map_or(0, |t| t.command.len() + t.cwd.len() + t.id.len())
            })
            .sum();
        if bytes > DISPLAY_LIMIT || self.entries.len() > 16_384 {
            Err(Error::new("DisplayLimit"))
        } else {
            Ok(())
        }
    }
    fn rows(&self, width: usize) -> VecDeque<Row> {
        let mut rows = VecDeque::new();
        for (index, entry) in self.entries.iter().enumerate() {
            if let Some(tool) = &entry.tool {
                let summary = format!(
                    "{} $ {}  [{}]",
                    if tool.open { "v" } else { ">" },
                    tool.command.lines().next().unwrap_or(""),
                    tool.status
                );
                push_row(
                    &mut rows,
                    Row {
                        text: clip(&safe(&summary), width),
                        style: Style::Dim,
                        tool: Some(index),
                    },
                );
                if tool.open {
                    wrap(
                        &format!("$ {}\ncwd: {}\n{}", tool.command, tool.cwd, entry.text),
                        "  ",
                        Style::Dim,
                        Some(index),
                        width,
                        &mut rows,
                    );
                }
            } else {
                wrap(
                    &entry.text,
                    if entry.style == Style::User { "> " } else { "" },
                    entry.style,
                    None,
                    width,
                    &mut rows,
                );
                push_row(
                    &mut rows,
                    Row {
                        text: String::new(),
                        style: Style::Plain,
                        tool: None,
                    },
                );
            }
        }
        rows
    }
    fn toggle(&mut self, index: usize) {
        if let Some(tool) = self.entries.get_mut(index).and_then(|e| e.tool.as_mut()) {
            tool.open = !tool.open;
        }
    }
    fn select_next(&mut self) {
        let next = self
            .entries
            .iter()
            .enumerate()
            .find(|(i, e)| e.tool.is_some() && self.selected.is_none_or(|n| *i > n));
        self.selected = next.map(|(i, _)| i);
    }
    fn metadata(&self, cfg: &Config, settings: &Settings) -> String {
        let model = settings.models.get(&cfg.model);
        settings
            .status_bar
            .iter()
            .map(|field| match field {
                Field::Profile => cfg.profile.clone(),
                Field::Context => {
                    let max = model.and_then(|m| m.context_tokens);
                    let filled = self
                        .usage
                        .last
                        .map(|usage| usage.prompt_tokens + usage.completion_tokens);
                    match (filled, max) {
                        (Some(filled), Some(max)) => {
                            format!("context: {}/{}", thousands(filled), thousands(max))
                        }
                        (Some(filled), None) => format!("context: {}", thousands(filled)),
                        (None, Some(max)) => format!("context: ?/{}", thousands(max)),
                        (None, None) => "context: ?".into(),
                    }
                }
                Field::Cost => match self.usage.provider_cost() {
                    Some(cost) => format!("cost: ${cost:.4}"),
                    None => cfg
                        .cost
                        .and_then(|cost| self.usage.estimate(&cost))
                        .map(|estimate| format!("cost est: ${estimate:.4}"))
                        .unwrap_or_else(|| "cost: unavailable".into()),
                },
            })
            .collect::<Vec<_>>()
            .join("  |  ")
    }
}

/// Token counts as thousands, e.g. `1.1k`, `128k`.
fn thousands(tokens: u64) -> String {
    if tokens.is_multiple_of(1000) {
        format!("{}k", tokens / 1000)
    } else {
        format!("{:.1}k", tokens as f64 / 1000.0)
    }
}

// All provider, user, path and tool text crosses this boundary before rendering.
// No ANSI or bidi control from a transcript may move the cursor or spoof rows.
fn safe(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        match ch {
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            ch if ch.is_control()
                || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') =>
            {
                out.push_str(&format!("\\u{{{:x}}}", ch as u32))
            }
            ch => out.push(ch),
        }
    }
    out
}
fn clip(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut columns = 0;
    for ch in text.chars().take(4096).take_while(|ch| *ch != '\n') {
        columns += ch.width().unwrap_or(0);
        if columns > width {
            break;
        }
        out.push(ch);
    }
    out
}
fn push_row(rows: &mut VecDeque<Row>, row: Row) {
    if rows.len() == ROW_LIMIT {
        rows.pop_front();
        if let Some(first) = rows.front_mut() {
            *first = Row {
                text: "[older display rows hidden; session log unchanged]".into(),
                style: Style::Dim,
                tool: None,
            };
        }
    }
    rows.push_back(row);
}
fn wrap(
    text: &str,
    prefix: &str,
    style: Style,
    tool: Option<usize>,
    width: usize,
    rows: &mut VecDeque<Row>,
) {
    let prefix = clip(prefix, width.saturating_sub(1));
    for line in safe(text).split('\n') {
        let mut row = prefix.clone();
        let mut columns = prefix.width();
        for ch in line.chars() {
            let cell_width = ch.width().unwrap_or(0);
            if columns + cell_width > width || row.len() >= 8192 {
                push_row(
                    rows,
                    Row {
                        text: row,
                        style,
                        tool,
                    },
                );
                row = prefix.clone();
                columns = prefix.width();
            }
            if columns + cell_width > width {
                row.push('?');
                columns += 1;
            } else {
                row.push(ch);
                columns += cell_width;
            }
        }
        push_row(
            rows,
            Row {
                text: row,
                style,
                tool,
            },
        );
    }
}

#[derive(Default)]
struct Editor {
    text: String,
    cursor: usize,
}
impl Editor {
    fn insert(&mut self, text: &str) -> Result<()> {
        if text.len() > INPUT_LIMIT.saturating_sub(self.text.len()) {
            return Err(Error::new("InputLimit"));
        }
        // Preserve multiline paste, but never store terminal escape sequences.
        let text: String = text
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .chars()
            .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
            .collect();
        self.text.insert_str(self.cursor, &text);
        self.cursor += text.len();
        Ok(())
    }
    fn left(&mut self) {
        self.cursor = self.text[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i);
    }
    fn right(&mut self) {
        self.cursor += self.text[self.cursor..]
            .chars()
            .next()
            .map_or(0, char::len_utf8);
    }
    fn backspace(&mut self) {
        let end = self.cursor;
        self.left();
        self.text.drain(self.cursor..end);
    }
    fn delete(&mut self) {
        let start = self.cursor;
        self.right();
        self.text.drain(start..self.cursor);
        self.cursor = start;
    }
    fn line(&self, width: usize) -> (String, u16) {
        let display = |text: &str| safe(text).replace('\n', "↵");
        let before = display(&self.text[..self.cursor]);
        let available = width.saturating_sub(3);
        let mut start = before.len();
        let mut columns = 0;
        for (index, ch) in before.char_indices().rev().take(4096) {
            columns += ch.width().unwrap_or(0);
            if columns > available {
                break;
            }
            start = index;
        }
        let cursor = (2 + before[start..].width()).min(width.saturating_sub(1)) as u16;
        (
            clip(
                &format!(
                    "> {}{}",
                    &before[start..],
                    display(&self.text[self.cursor..])
                ),
                width,
            ),
            cursor,
        )
    }
}

struct Screen {
    hits: Vec<Option<usize>>,
    top: usize,
    total: usize,
    height: usize,
}

/// A chooser shown over the transcript. Enter selects, Esc closes.
enum Picker {
    /// Command menu shown by Ctrl-P.
    Menu { selected: usize },
    /// Profile chooser shown from the menu or `/profile`.
    Profile { names: Vec<String>, selected: usize },
    /// Reasoning effort chooser shown from the menu, Ctrl-E, or `/effort`.
    Effort {
        options: Vec<Effort>,
        selected: usize,
    },
    /// Session chooser shown from the menu.
    Session {
        entries: Vec<session::Listing>,
        selected: usize,
        unavailable: usize,
        hidden: usize,
    },
}
impl Picker {
    const MENU: [&'static str; 3] = ["Profile", "Reasoning effort", "Session"];
    fn menu() -> Self {
        Self::Menu { selected: 0 }
    }
    fn profile(cfg: &Config) -> Self {
        let selected = cfg
            .profiles
            .iter()
            .position(|name| name == &cfg.profile)
            .unwrap_or(0);
        Self::Profile {
            names: cfg.profiles.clone(),
            selected,
        }
    }
    fn effort(cfg: &Config) -> Self {
        let options = cfg.efforts().to_vec();
        let selected = options
            .iter()
            .position(|effort| Some(*effort) == cfg.reasoning_effort)
            .unwrap_or(0);
        Self::Effort { options, selected }
    }
    /// List resumable sessions. An empty or unreadable root reports an error
    /// instead of opening a chooser that cannot select anything.
    fn sessions(sessions: &Path) -> Result<Self> {
        let inventory = match session::inventory(sessions, SESSION_LIMIT) {
            Err(error) if error.name() == "FileNotFound" => return Err(Error::new("NoSessions")),
            result => result?,
        };
        if inventory.entries.is_empty() {
            return Err(Error::new("NoSessions"));
        }
        Ok(Self::Session {
            entries: inventory.entries,
            selected: 0,
            unavailable: inventory.unavailable,
            hidden: inventory.hidden,
        })
    }
    fn rows(&self) -> VecDeque<Row> {
        let row = |index: usize, selected: usize, label: &str| Row {
            text: format!(
                "{} {}",
                if index == selected { ">" } else { " " },
                safe(label)
            ),
            style: if index == selected {
                Style::User
            } else {
                Style::Plain
            },
            tool: None,
        };
        match self {
            Self::Menu { selected } => Self::MENU
                .iter()
                .enumerate()
                .map(|(index, label)| row(index, *selected, label))
                .collect(),
            Self::Profile { names, selected } => names
                .iter()
                .enumerate()
                .map(|(index, name)| row(index, *selected, name))
                .collect(),
            Self::Effort { options, selected } => options
                .iter()
                .enumerate()
                .map(|(index, effort)| row(index, *selected, effort.label()))
                .collect(),
            Self::Session {
                entries, selected, ..
            } => entries
                .iter()
                .enumerate()
                .map(|(index, entry)| {
                    row(
                        index,
                        *selected,
                        &format!("{}  {}  {}", entry.cwd.display(), entry.model, entry.id),
                    )
                })
                .collect(),
        }
    }
    fn selected(&self) -> usize {
        match self {
            Self::Menu { selected }
            | Self::Profile { selected, .. }
            | Self::Effort { selected, .. }
            | Self::Session { selected, .. } => *selected,
        }
    }
    fn len(&self) -> usize {
        match self {
            Self::Menu { .. } => Self::MENU.len(),
            Self::Profile { names, .. } => names.len(),
            Self::Effort { options, .. } => options.len(),
            Self::Session { entries, .. } => entries.len(),
        }
    }
    fn select(&mut self, index: usize) {
        match self {
            Self::Menu { selected }
            | Self::Profile { selected, .. }
            | Self::Effort { selected, .. }
            | Self::Session { selected, .. } => *selected = index,
        }
    }
    fn input(&self) -> String {
        match self {
            Self::Menu { .. } => "Menu: Enter opens · Esc closes".into(),
            Self::Profile { .. } => "Profile: Enter switches · Esc cancels".into(),
            Self::Effort { .. } => "Effort: Enter selects · Esc cancels".into(),
            Self::Session {
                unavailable,
                hidden,
                ..
            } => {
                let mut text = String::from("Session: Enter resumes · Esc cancels");
                if *hidden > 0 {
                    text.push_str(&format!(" · {hidden} older not shown"));
                }
                if *unavailable > 0 {
                    text.push_str(&format!(" · {unavailable} unavailable"));
                }
                text
            }
        }
    }
    fn top(&self, height: usize) -> usize {
        self.selected().saturating_sub(height.saturating_sub(1))
    }
}

/// Re-apply an explicit effort choice after a profile switch, but never a
/// value the new profile does not offer.
fn apply_effort(cfg: &mut Config, effort: Option<Effort>, view: &mut View) {
    if let Some(effort) = effort {
        if cfg.efforts().contains(&effort) {
            cfg.reasoning_effort = Some(effort);
        } else {
            view.note(format!(
                "Reasoning effort {} not offered by profile {}",
                effort.label(),
                cfg.profile
            ));
        }
    }
}

/// Refresh the profile list from disk so hand-added profiles appear without a
/// restart. A file that no longer loads leaves the current list in place.
fn refresh_profiles(cfg: &mut Config, config_path: &Path) {
    if let Ok(fresh) = Config::load(config_path, Some(&cfg.profile), None) {
        cfg.profiles = fresh.profiles;
    }
}

/// Re-read the configuration file and adopt another profile. The working
/// directory stays with the current session; a change to any other identity
/// field (endpoint, model, wire, instructions, shell) starts a new session.
/// Routing-only changes (extra_body, credential) keep the current one.
fn switch(
    cfg: &mut Config,
    config_path: &Path,
    name: &str,
    path: &mut PathBuf,
    view: &mut View,
) -> Result<()> {
    let mut next = Config::load(config_path, Some(name), None)?;
    // The working directory belongs to the session, not the profile: reloading
    // the configuration must not move a continued session.
    next.cwd = cfg.cwd.clone();
    if !next.cwd.is_dir() {
        return Err(Error::new("InvalidDirectory"));
    }
    let same = app::header(cfg)?.matches(&app::header(&next)?);
    let sessions = path.parent().ok_or(Error::new("InvalidPath"))?;
    *cfg = next;
    if same {
        view.note(format!("Profile {}", cfg.profile));
    } else {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(sessions)?;
        crate::private::Directory::open(sessions)?;
        *path = sessions.join(crate::auth::random()?);
        view.note(format!(
            "Profile {} · new session {}",
            cfg.profile,
            path.display()
        ));
    }
    Ok(())
}

/// Start a fresh session with the current profile and working directory. The
/// previous session stays on disk; nothing is written until the next turn.
fn new_session(cfg: &Config, path: &mut PathBuf, view: &mut View) -> Result<()> {
    let sessions = path.parent().ok_or(Error::new("InvalidPath"))?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(sessions)?;
    crate::private::Directory::open(sessions)?;
    *path = sessions.join(crate::auth::random()?);
    view.adopt(&[], UsageTotal::default())?;
    view.note(format!(
        "Session: {} · profile {}",
        path.display(),
        cfg.profile
    ));
    Ok(())
}

/// Adopt a listed session: its recorded working directory, identity, and
/// validated history. Nothing is written until the next turn.
fn resume(
    cfg: &mut Config,
    path: &mut PathBuf,
    view: &mut View,
    listing: &session::Listing,
) -> Result<()> {
    let mut candidate = cfg.clone();
    candidate.cwd = listing.cwd.clone();
    if !candidate.cwd.is_dir() {
        return Err(Error::new("InvalidDirectory"));
    }
    let header = app::header(&candidate)?;
    let history = session::history(&listing.path, &header, &cancel::CANCELLED)?;
    *cfg = candidate;
    *path = listing.path.clone();
    view.cwd = Some(cfg.cwd.clone());
    view.adopt(&history.messages, history.usage)?;
    view.note(format!(
        "Session: {} · profile {}",
        path.display(),
        cfg.profile
    ));
    Ok(())
}

fn draw(
    output: &mut impl Write,
    view: &mut View,
    editor: &Editor,
    metadata: &str,
    status: &str,
    mut approval: Option<&mut PendingApproval>,
    picker: Option<&Picker>,
) -> Result<Screen> {
    // Assemble a frame before touching the terminal: no per-cell syscalls or
    // clearing flash between rows. Retained frame size is bounded by the viewport.
    let mut frame = Vec::new();
    let out = &mut frame;
    let (width, height) = terminal::size()?;
    // A pathological reported terminal size cannot amplify retained display data.
    let width = usize::from(width.clamp(1, 1000));
    let height = usize::from(height.clamp(1, 500));
    let history_height = height.saturating_sub(2);
    let rows = match (approval.as_ref(), picker) {
        (Some(pending), _) => pending.rows(width.saturating_sub(1).max(1)),
        (None, Some(picker)) => picker.rows(),
        (None, None) => view.rows(width.saturating_sub(1).max(1)),
    };
    let top = if let Some(pending) = approval.as_deref_mut() {
        pending.visible(width, history_height, rows.len())
    } else if let Some(picker) = picker {
        picker.top(history_height)
    } else {
        let top = view
            .scroll
            .unwrap_or(usize::MAX)
            .min(rows.len().saturating_sub(history_height));
        if view.scroll.is_some() {
            view.scroll = Some(top);
        }
        top
    };
    let mut hits = Vec::new();
    queue!(
        out,
        Hide,
        MoveTo(0, 0),
        SetAttribute(Attribute::Reset),
        ResetColor
    )?;
    for y in 0..history_height {
        queue!(
            out,
            MoveTo(0, y as u16),
            SetAttribute(Attribute::Reset),
            ResetColor,
            Clear(ClearType::CurrentLine)
        )?;
        if let Some(row) = rows.get(top + y) {
            match row.style {
                Style::User => {
                    queue!(
                        out,
                        SetBackgroundColor(Color::AnsiValue(236)),
                        SetForegroundColor(Color::White),
                        Clear(ClearType::CurrentLine)
                    )?;
                }
                Style::Dim => {
                    queue!(out, SetAttribute(Attribute::Dim))?;
                }
                Style::Plain => {}
            }
            if row.tool.is_some() && row.tool == view.selected {
                queue!(out, SetAttribute(Attribute::Underlined))?;
            }
            queue!(out, Print(clip(&row.text, width.saturating_sub(1))))?;
            hits.push(row.tool);
        } else {
            hits.push(None);
        }
    }
    let (input, cursor) = if let Some(pending) = approval.as_ref() {
        let approve = if pending.ready() {
            APPROVE_BUTTON
        } else {
            "[Approve: review first]"
        };
        // The disabled label occupies the same fixed button column as the enabled one.
        (
            clip(
                &format!("{approve:width$}{DENY_BUTTON}", width = DENY_COLUMN),
                width.saturating_sub(1),
            ),
            0,
        )
    } else if let Some(picker) = picker {
        (picker.input(), 0)
    } else {
        editor.line(width.saturating_sub(1).max(1))
    };
    if height >= 2 {
        queue!(
            out,
            SetAttribute(Attribute::Reset),
            SetBackgroundColor(Color::AnsiValue(236)),
            SetForegroundColor(Color::White),
            MoveTo(0, (height - 2) as u16),
            Clear(ClearType::CurrentLine),
            Print(input)
        )?;
    }
    let status = if let Some(pending) = approval.as_ref() {
        if width < 60 || history_height < 3 {
            "Resize to at least 60x5 to approve; Ctrl-N denies".into()
        } else if !pending.ready() {
            format!(
                "Review {}/{} rows · PgDn/wheel scroll · Ctrl-N denies",
                pending.reviewed, pending.total
            )
        } else {
            "Approval required · Ctrl-Y approves once · Ctrl-N/Enter denies · Esc cancels".into()
        }
    } else if status.is_empty() {
        metadata.to_owned()
    } else if metadata.is_empty() {
        status.to_owned()
    } else {
        format!("{status}  |  {metadata}")
    };
    queue!(
        out,
        SetAttribute(Attribute::Reset),
        ResetColor,
        SetAttribute(Attribute::Dim),
        MoveTo(0, (height - 1) as u16),
        Clear(ClearType::CurrentLine),
        Print(clip(&safe(&status), width.saturating_sub(1))),
        SetAttribute(Attribute::Reset),
        ResetColor
    )?;
    if height >= 2 {
        queue!(out, MoveTo(cursor, (height - 2) as u16), Show)?;
    }
    output.write_all(out)?;
    output.flush()?;
    Ok(Screen {
        hits,
        top,
        total: rows.len(),
        height: history_height,
    })
}

pub fn run(
    mut cfg: Config,
    config_path: &Path,
    settings: Settings,
    sessions: &Path,
    selected: Option<&Path>,
    effort: Option<Effort>,
) -> Result<()> {
    require_terminal()?;
    if let Some(effort) = effort {
        cfg.set_effort(effort)?;
    }
    let mut path = match selected {
        Some(path) => crate::config::resolve(&std::env::current_dir()?, path)?,
        None => {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(sessions)?;
            crate::private::Directory::open(sessions)?;
            sessions.join(crate::auth::random()?)
        }
    };
    let existing = match std::fs::symlink_metadata(&path) {
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    // A resumed session supplies its working directory; configuration seeds a
    // new one. The remaining identity fields must still match at load.
    if existing {
        cfg.cwd = session::header(&path)?.cwd;
        if !cfg.cwd.is_dir() {
            return Err(Error::new("InvalidDirectory"));
        }
    }
    let header = app::header(&cfg)?;
    // Validate policy before entering raw mode, even before the first submission.
    crate::policy::Policy::new(&crate::config::read(&header.policy_file, 1024 * 1024)?)?;
    let mut view = View {
        cwd: Some(cfg.cwd.clone()),
        ..View::default()
    };
    if existing {
        let history = session::history(&path, &header, &cancel::CANCELLED)?;
        view.adopt(&history.messages, history.usage)?;
    }
    if view.entries.is_empty() {
        view.note("Enter sends · Alt-Enter newline · Tab selects commands · click/Enter expands\nPgUp/PgDn or wheel scroll · Ctrl-End latest · Ctrl-P opens the profile/session/effort menu\nCtrl-E or /effort VALUE picks reasoning effort · /new starts a session · Ctrl-C cancels/exits");
    }
    view.note(format!(
        "Session: {} · profile {}",
        path.display(),
        cfg.profile
    ));
    // Restore before the ordinary panic reporter prints. The hook is process-wide;
    // this executable owns its UI and joins its only worker before restoring it.
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {
        restore_terminal();
        eprintln!("harness: InternalFailure");
    }));
    let result = (|| {
        let _terminal = Terminal::enter()?;
        interact(
            &mut cfg,
            config_path,
            &settings,
            sessions,
            &mut path,
            &mut view,
            effort,
        )
    })();
    std::panic::set_hook(previous_hook);
    let summary = crate::output::text(&mut io::stdout(), &format!("Session: {}\n", path.display()));
    result?;
    summary
}

fn interact(
    cfg: &mut Config,
    config_path: &Path,
    settings: &Settings,
    sessions: &Path,
    path: &mut PathBuf,
    view: &mut View,
    startup_effort: Option<Effort>,
) -> Result<()> {
    let mut editor = Editor::default();
    let mut worker: Option<Worker> = None;
    let mut approval: Option<PendingApproval> = None;
    let mut picker: Option<Picker> = None;
    // An explicit flag or picker choice outlives a profile switch; otherwise
    // each profile's configured default applies.
    let mut effort_override = startup_effort;
    let mut status = String::new();
    let mut out = io::stdout();
    let mut dirty = true;
    let mut screen = Screen {
        hits: vec![],
        top: 0,
        total: 0,
        height: 0,
    };
    loop {
        cancel::check(&cancel::CANCELLED)?;
        if let Some(active) = &mut worker {
            for _ in 0..64 {
                match active.receiver.as_ref().unwrap().try_recv() {
                    Ok(Update::Event(event)) => {
                        view.event(&event)?;
                        dirty = true;
                    }
                    Ok(Update::Approval(request, reply)) => {
                        if active.cancel.load(Ordering::Relaxed) {
                            continue;
                        }
                        if approval.is_some() {
                            return Err(Error::new("InvalidApproval"));
                        }
                        // Input already queued before this prompt was shown is not
                        // an answer to it. Bound draining; never drain forever.
                        for _ in 0..64 {
                            if !event::poll(Duration::ZERO)? {
                                break;
                            }
                            if let Event::Key(key) = event::read()?
                                && (key.code == KeyCode::Esc
                                    || (key.code == KeyCode::Char('c')
                                        && key.modifiers.contains(KeyModifiers::CONTROL)))
                            {
                                active.stop();
                            }
                        }
                        if event::poll(Duration::ZERO)? {
                            // A flood of pre-prompt input is not a new approval.
                            active.stop();
                            status = "canceling: queued input before approval".into();
                            dirty = true;
                            continue;
                        }
                        approval = Some(PendingApproval::new(request, reply));
                        dirty = true;
                    }
                    Ok(Update::Finished(result)) => {
                        approval = None;
                        active.join()?;
                        status = match result {
                            Ok("completed") => String::new(),
                            Ok(outcome) => {
                                view.note(outcome);
                                outcome.into()
                            }
                            Err(error) => {
                                view.usage.complete = false;
                                view.note(format!(
                                    "Turn failed: {} (partial text is not replayed)",
                                    error.name()
                                ));
                                error.name().into()
                            }
                        };
                        view.partial = None;
                        view.reasoning = None;
                        worker = None;
                        dirty = true;
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        active.join()?;
                        return Err(Error::new("WorkerFailed"));
                    }
                }
            }
        }
        if dirty {
            view.check_limit()?;
            let display_status = if cfg.allow_http {
                if status.is_empty() {
                    "HTTP".into()
                } else {
                    format!("{status} · HTTP")
                }
            } else {
                status.clone()
            };
            screen = draw(
                &mut out,
                view,
                &editor,
                &view.metadata(cfg, settings),
                &display_status,
                approval.as_mut(),
                picker.as_ref(),
            )?;
            dirty = false;
        }
        if !event::poll(Duration::from_millis(33))? {
            continue;
        }
        dirty = true;
        let input = event::read()?;
        if let Some(pending) = approval.as_mut() {
            let mut choice = None;
            match input {
                Event::Resize(_, _) => {}
                Event::Paste(_) => {} // Pasted data is never a permission decision.
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    let control = key.modifiers.contains(KeyModifiers::CONTROL);
                    match key.code {
                        KeyCode::Char('y') if control && pending.ready() => {
                            choice = Some(Approval::AllowOnce)
                        }
                        KeyCode::Char('n') if control => choice = Some(Approval::Deny),
                        KeyCode::Enter => choice = Some(Approval::Deny),
                        KeyCode::Char('d') if control => return Ok(()),
                        KeyCode::Esc | KeyCode::Char('c')
                            if key.code == KeyCode::Esc || control =>
                        {
                            worker.as_ref().unwrap().stop();
                            status = "canceling".into();
                            approval = None;
                            continue;
                        }
                        KeyCode::PageDown | KeyCode::Char(' ') => {
                            pending.down(screen.height.max(1))
                        }
                        KeyCode::PageUp => {
                            pending.scroll = pending.scroll.saturating_sub(screen.height.max(1))
                        }
                        KeyCode::Down => pending.down(1),
                        KeyCode::Up => pending.scroll = pending.scroll.saturating_sub(1),
                        KeyCode::Home => pending.scroll = 0,
                        KeyCode::End => pending.down(usize::MAX),
                        _ => dirty = false,
                    }
                }
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::ScrollDown => pending.down(3),
                    MouseEventKind::ScrollUp => pending.scroll = pending.scroll.saturating_sub(3),
                    MouseEventKind::Down(MouseButton::Left)
                        if mouse.row as usize == screen.height && pending.height >= 1 =>
                    {
                        let column = mouse.column as usize;
                        if column < APPROVE_BUTTON.len() && pending.ready() {
                            choice = Some(Approval::AllowOnce);
                        }
                        if (DENY_COLUMN..DENY_COLUMN + DENY_BUTTON.len()).contains(&column) {
                            choice = Some(Approval::Deny);
                        }
                    }
                    _ => dirty = false,
                },
                _ => dirty = false,
            }
            if let Some(choice) = choice {
                let pending = approval.take().unwrap();
                pending
                    .reply
                    .try_send(choice)
                    .map_err(|_| Error::new("ApprovalClosed"))?;
                if let Some(tool) = view
                    .entries
                    .iter_mut()
                    .filter_map(|entry| entry.tool.as_mut())
                    .find(|tool| tool.id == pending.request.tool_call_id)
                {
                    tool.status = if choice == Approval::AllowOnce {
                        "approved once"
                    } else {
                        "denied"
                    }
                    .into();
                }
                status = "working · Esc cancels".into();
            }
            continue;
        }
        if let Some(active) = picker.as_mut() {
            let mut chosen = false;
            let mut close = false;
            match input {
                Event::Resize(_, _) => {}
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    let control = key.modifiers.contains(KeyModifiers::CONTROL);
                    match key.code {
                        KeyCode::Up => {
                            let selected = active.selected();
                            active.select(selected.saturating_sub(1));
                        }
                        KeyCode::Down => {
                            let selected = active.selected();
                            active.select((selected + 1).min(active.len().saturating_sub(1)));
                        }
                        KeyCode::Enter => chosen = true,
                        KeyCode::Esc | KeyCode::Char('c')
                            if key.code == KeyCode::Esc || control =>
                        {
                            close = true
                        }
                        KeyCode::Char('p' | 'e') if control => close = true,
                        _ => dirty = false,
                    }
                }
                _ => dirty = false,
            }
            if chosen {
                match picker.take().unwrap() {
                    Picker::Menu { selected } => {
                        picker = match selected {
                            0 => Some(Picker::profile(cfg)),
                            1 => Some(Picker::effort(cfg)),
                            _ => match Picker::sessions(sessions) {
                                Ok(next) => Some(next),
                                Err(error) => {
                                    status = error.name().into();
                                    None
                                }
                            },
                        };
                    }
                    Picker::Profile { names, selected } => {
                        let result = switch(cfg, config_path, &names[selected], path, view);
                        apply_effort(cfg, effort_override, view);
                        status = match result {
                            Ok(()) => String::new(),
                            Err(error) => error.name().into(),
                        };
                    }
                    Picker::Effort { options, selected } => {
                        let effort = options[selected];
                        effort_override = Some(effort);
                        cfg.reasoning_effort = Some(effort);
                        view.note(format!("Reasoning effort {}", effort.label()));
                        status = String::new();
                    }
                    Picker::Session {
                        entries, selected, ..
                    } => {
                        let result = resume(cfg, path, view, &entries[selected]);
                        status = match result {
                            Ok(()) => String::new(),
                            Err(error) => error.name().into(),
                        };
                    }
                }
            } else if close {
                picker = None;
            }
            continue;
        }
        match input {
            Event::Resize(_, _) => {}
            Event::Paste(text) => {
                view.selected = None;
                if let Err(error) = editor.insert(&text) {
                    status = error.name().into();
                }
            }
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    if let Some(Some(index)) = screen.hits.get(mouse.row as usize) {
                        view.scroll = Some(screen.top);
                        view.selected = Some(*index);
                        view.toggle(*index);
                    } else {
                        view.selected = None;
                    }
                }
                MouseEventKind::ScrollUp => view.scroll = Some(screen.top.saturating_sub(3)),
                MouseEventKind::ScrollDown => scroll_down(view, &screen, 3),
                _ => dirty = false,
            },
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let control = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Char('p') if control => {
                        if worker.is_none() {
                            refresh_profiles(cfg, config_path);
                            picker = Some(Picker::menu());
                        }
                    }
                    KeyCode::Char('e') if control => {
                        if worker.is_none() {
                            picker = Some(Picker::effort(cfg));
                        }
                    }
                    KeyCode::Char('c') if control => {
                        if let Some(active) = &worker {
                            active.stop();
                            status = "canceling".into();
                        } else {
                            return Ok(());
                        }
                    }
                    KeyCode::Char('d') if control && editor.text.is_empty() => return Ok(()),
                    KeyCode::Esc => {
                        view.selected = None;
                        if let Some(active) = &worker {
                            active.stop();
                            status = "canceling".into();
                        }
                    }
                    KeyCode::PageUp => {
                        view.scroll = Some(screen.top.saturating_sub(screen.height.max(1)))
                    }
                    KeyCode::PageDown => scroll_down(view, &screen, screen.height.max(1)),
                    KeyCode::End if control => view.scroll = None,
                    KeyCode::Tab => {
                        view.select_next();
                        if let Some(index) = view.selected {
                            let rows = view
                                .rows(terminal::size()?.0.clamp(1, 1000).saturating_sub(1).max(1)
                                    as usize);
                            if let Some(row) = rows.iter().position(|r| r.tool == Some(index)) {
                                view.scroll = Some(row);
                            }
                        }
                    }
                    KeyCode::Enter if key.modifiers.contains(KeyModifiers::ALT) => {
                        if let Err(error) = editor.insert("\n") {
                            status = error.name().into();
                        }
                    }
                    KeyCode::Enter => {
                        if let Some(index) = view.selected {
                            view.toggle(index);
                        } else if worker.is_none() && !editor.text.trim().is_empty() {
                            let text = std::mem::take(&mut editor.text);
                            editor.cursor = 0;
                            let command = text.trim();
                            if command == "/profile" || command.starts_with("/profile ") {
                                let name =
                                    command.strip_prefix("/profile").unwrap_or_default().trim();
                                if name.is_empty() {
                                    refresh_profiles(cfg, config_path);
                                    picker = Some(Picker::profile(cfg));
                                } else {
                                    let result = switch(cfg, config_path, name, path, view);
                                    apply_effort(cfg, effort_override, view);
                                    status = match result {
                                        Ok(()) => String::new(),
                                        Err(error) => error.name().into(),
                                    };
                                }
                            } else if command == "/effort" || command.starts_with("/effort ") {
                                let value =
                                    command.strip_prefix("/effort").unwrap_or_default().trim();
                                if value.is_empty() {
                                    picker = Some(Picker::effort(cfg));
                                } else if let Some(effort) = Effort::parse(value) {
                                    match cfg.set_effort(effort) {
                                        Ok(()) => {
                                            effort_override = Some(effort);
                                            view.note(format!(
                                                "Reasoning effort {}",
                                                effort.label()
                                            ));
                                            status = String::new();
                                        }
                                        Err(error) => status = error.name().into(),
                                    }
                                } else {
                                    status = Error::new("InvalidEffort").name().into();
                                }
                            } else if command == "/new" {
                                status = match new_session(cfg, path, view) {
                                    Ok(()) => String::new(),
                                    Err(error) => error.name().into(),
                                };
                            } else {
                                worker =
                                    Some(Worker::start(cfg.clone(), path.clone(), text.clone())?);
                                view.message(&Message::text(Role::User, text))?;
                                view.scroll = None;
                                status = "working · Esc cancels".into();
                            }
                        }
                    }
                    KeyCode::Left => editor.left(),
                    KeyCode::Right => editor.right(),
                    KeyCode::Home => editor.cursor = 0,
                    KeyCode::End => editor.cursor = editor.text.len(),
                    KeyCode::Backspace => editor.backspace(),
                    KeyCode::Delete => editor.delete(),
                    KeyCode::Char('u') if control => editor = Editor::default(),
                    KeyCode::Char(ch) if !control && !key.modifiers.contains(KeyModifiers::ALT) => {
                        view.selected = None;
                        if let Err(error) = editor.insert(&ch.to_string()) {
                            status = error.name().into();
                        }
                    }
                    _ => dirty = false,
                }
            }
            _ => dirty = false,
        }
    }
}
fn scroll_down(view: &mut View, screen: &Screen, amount: usize) {
    let next = screen.top.saturating_add(amount);
    view.scroll = (next < screen.total.saturating_sub(screen.height)).then_some(next);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn approval_request() -> ApprovalRequest {
        ApprovalRequest {
            tool_call_id: "one".into(),
            command: "pwd".into(),
            cwd: "/fixture".into(),
            shell: "/bin/sh".into(),
            timeout_ms: 1000,
        }
    }
    #[test]
    fn approval_requires_review_and_usable_terminal_dimensions() {
        let (sender, _) = mpsc::sync_channel(1);
        let mut pending = PendingApproval::new(approval_request(), sender);
        assert!(!pending.ready());
        pending.visible(120, 10, 30);
        assert!(!pending.ready());
        pending.down(usize::MAX);
        pending.visible(120, 10, 30);
        assert!(!pending.ready(), "jumping to the end skipped hidden rows");
        pending.scroll = 10;
        pending.visible(120, 10, 30);
        pending.down(10);
        pending.visible(120, 10, 30);
        assert!(pending.ready());
        pending.visible(40, 40, 30);
        assert!(
            !pending.ready(),
            "a tiny terminal cannot show trustworthy controls"
        );
        pending.visible(120, 10, 30);
        assert!(!pending.ready(), "resize resets review");
        pending.request.command = "echo \x1b[2J\u{200b}\n\t".into();
        let preview = pending
            .rows(120)
            .iter()
            .map(|row| row.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(preview.contains("\\x1b[2J\\xe2\\x80\\x8b\\n\\t"));
        assert!(!preview.contains('\u{200b}'));
        assert!(!preview.contains('\x1b'));
    }
    #[test]
    fn approval_replies_are_single_use_and_closing_or_canceling_fails_closed() {
        let (sender, updates) = mpsc::sync_channel(8);
        let worker = thread::spawn(move || {
            let flag = Flag::new(false);
            let first = await_approval(&sender, &approval_request(), &flag).unwrap();
            let second = await_approval(&sender, &approval_request(), &flag).unwrap();
            (first, second)
        });
        let Update::Approval(_, first) = updates.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("missing approval")
        };
        first.try_send(Approval::AllowOnce).unwrap();
        let Update::Approval(_, second) = updates.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("missing approval")
        };
        assert!(first.try_send(Approval::AllowOnce).is_err());
        second.try_send(Approval::Deny).unwrap();
        assert_eq!(
            worker.join().unwrap(),
            (Approval::AllowOnce, Approval::Deny)
        );
        for cancel in [false, true] {
            let flag = Arc::new(Flag::new(false));
            let worker_flag = flag.clone();
            let (sender, updates) = mpsc::sync_channel(8);
            let worker =
                thread::spawn(move || await_approval(&sender, &approval_request(), &worker_flag));
            let Update::Approval(_, reply) = updates.recv_timeout(Duration::from_secs(2)).unwrap()
            else {
                panic!("missing approval")
            };
            if cancel {
                flag.store(true, Ordering::Relaxed);
                let _ = reply.try_send(Approval::AllowOnce);
            } else {
                drop(reply);
            }
            assert_eq!(worker.join().unwrap().unwrap_err().name(), "Canceled");
        }
    }
    #[test]
    fn transcript_is_plain_users_gray_tools_collapsed_and_clickable() {
        let mut view = View::default();
        view.message(&Message::text(Role::User, "hello".into()))
            .unwrap();
        let mut assistant = Message::text(Role::Assistant, "**plain**, not markdown".into());
        assistant.tool_calls.push(conversation::Call::shell(
            "one".into(),
            r#"{"command":"pwd","cwd":"."}"#.into(),
        ));
        view.message(&assistant).unwrap();
        let mut tool = Message::text(
            Role::Tool,
            json!({"status":"exited","exit_code":0,"encoding":"utf8","output":"/example"})
                .to_string(),
        );
        tool.tool_call_id = Some("one".into());
        view.message(&tool).unwrap();
        let rows = view.rows(80);
        assert_eq!(rows[0].text, "> hello");
        assert_eq!(rows[0].style, Style::User);
        assert_eq!(rows[2].text, "**plain**, not markdown");
        let index = rows.iter().find_map(|r| r.tool).unwrap();
        assert!(!rows.iter().any(|r| r.text.contains("/example")));
        view.toggle(index);
        assert!(
            view.rows(80)
                .iter()
                .any(|r| r.text.contains("/example") && r.style == Style::Dim)
        );
    }
    #[test]
    fn deltas_are_replaced_not_duplicated_and_usage_is_accounted_once() {
        let mut view = View::default();
        view.event(&json!({"type":"delta","content":"hel"}))
            .unwrap();
        view.event(&json!({"type":"delta","content":"lo"})).unwrap();
        view.event(&json!({"type":"assistant","message":{"role":"assistant","content":"hello"},"usage":{"prompt_tokens":8,"completion_tokens":2,"total_tokens":10}})).unwrap();
        assert_eq!(view.entries.len(), 1);
        assert_eq!(view.entries[0].text, "hello");
        assert_eq!(view.usage.prompt, 8);
        assert_eq!(view.usage.last.unwrap().total_tokens, 10);
    }
    #[test]
    fn reasoning_streams_dim_before_the_answer_and_is_not_persisted_in_the_view() {
        let mut view = View::default();
        view.event(&json!({"type":"reasoning","content":"think"}))
            .unwrap();
        view.event(&json!({"type":"delta","content":"hel"}))
            .unwrap();
        view.event(&json!({"type":"reasoning","content":"ing"}))
            .unwrap();
        view.event(&json!({"type":"delta","content":"lo"})).unwrap();
        view.event(&json!({"type":"assistant","message":{"role":"assistant","content":"hello"},"usage":{"prompt_tokens":8,"completion_tokens":2,"total_tokens":10}})).unwrap();
        assert_eq!(view.entries.len(), 2);
        assert_eq!(view.entries[0].style, Style::Dim);
        assert_eq!(view.entries[0].text, "thinking");
        assert_eq!(view.entries[1].style, Style::Plain);
        assert_eq!(view.entries[1].text, "hello");
        let rows = view.rows(80);
        assert!(
            rows.iter()
                .all(|row| row.text != "thinking" || row.style == Style::Dim)
        );
        // A trace that arrives after content still lands above it.
        let mut view = View::default();
        view.event(&json!({"type":"delta","content":"answer"}))
            .unwrap();
        view.event(&json!({"type":"reasoning","content":"late"}))
            .unwrap();
        assert_eq!(view.entries[0].text, "late");
        assert_eq!(view.entries[0].style, Style::Dim);
        assert_eq!(view.entries[1].text, "answer");
        // The next turn's history refresh drops the provisional trace.
        view.event(&json!({"type":"history","messages":[{"role":"assistant","content":"next"}],"usage":{"prompt":0,"completion":0,"cached":0,"cache_write":0,"last":null,"complete":true,"cost_usd":0.0,"cost_seen":false,"cost_complete":true}})).unwrap();
        assert_eq!(view.entries.len(), 1);
        assert_eq!(view.entries[0].text, "next");
        assert!(view.reasoning.is_none());
    }
    #[test]
    fn unicode_editor_paste_limits_and_terminal_injection() {
        let mut editor = Editor::default();
        editor.insert("a界é\r\nb").unwrap();
        editor.left();
        editor.backspace();
        assert_eq!(editor.text, "a界éb");
        editor.left();
        editor.delete();
        assert_eq!(editor.text, "a界b");
        for width in 1..20 {
            assert!(editor.line(width).0.width() <= width);
        }
        assert!(editor.insert(&"x".repeat(INPUT_LIMIT)).is_err());
        assert!(!safe("\x1b]52;c;evil\x07\u{202e}").contains('\x1b'));
        assert!(safe("\u{202e}").contains("\\u{202e}"));
        let mut rows = VecDeque::new();
        wrap("界界é", "", Style::Plain, None, 3, &mut rows);
        assert!(rows.iter().all(|r| r.text.width() <= 3));
    }
    #[test]
    fn closed_or_full_channel_does_not_trap_cancellation() {
        let flag = Flag::new(true);
        let (sender, receiver) = mpsc::sync_channel(1);
        sender.send(Update::Event(Value::Null)).unwrap();
        assert_eq!(
            send(&sender, Update::Event(Value::Null), &flag)
                .unwrap_err()
                .name(),
            "Canceled"
        );
        drop(receiver);
        assert!(send(&sender, Update::Event(Value::Null), &flag).is_err());
    }
    #[test]
    fn metadata_never_guesses_missing_usage_or_prices() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        let write = |value: serde_json::Value| {
            std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        };
        write(
            json!({"profiles":{"fixture":{"endpoint":"https://example.invalid/model","model":"test"}}}),
        );
        let bare = Config::load(&path, None, None).unwrap();
        let mut view = View::default();
        assert!(
            view.metadata(&bare, &Settings::default())
                .contains("cost: unavailable")
        );
        // Rates live in the profile; the status bar stays display-only.
        write(
            json!({"profiles":{"fixture":{"endpoint":"https://example.invalid/model","model":"test",
            "cost":{"input_usd_per_million":1.0,"output_usd_per_million":2.0}}}}),
        );
        let cfg = Config::load(&path, None, None).unwrap();
        let settings: Settings =
            serde_json::from_value(json!({"version":1,"status_bar":["cost","profile"]})).unwrap();
        view.usage.add(Some(conversation::Usage {
            prompt_tokens: 1000,
            completion_tokens: 100,
            total_tokens: 1100,
            cached_tokens: None,
            cache_write_tokens: None,
            cost_usd: None,
        }));
        assert_eq!(
            view.metadata(&cfg, &settings),
            "cost est: $0.0012  |  fixture"
        );
        view.usage.add(None);
        assert_eq!(
            view.metadata(&cfg, &settings),
            "cost: unavailable  |  fixture"
        );

        // Provider-reported cost wins over local rates; a mixed history cannot.
        let mut view = View::default();
        view.usage.add(Some(conversation::Usage {
            prompt_tokens: 1000,
            completion_tokens: 100,
            total_tokens: 1100,
            cached_tokens: None,
            cache_write_tokens: None,
            cost_usd: Some(0.0042),
        }));
        assert_eq!(view.metadata(&cfg, &settings), "cost: $0.0042  |  fixture");
        view.usage.add(Some(conversation::Usage {
            prompt_tokens: 1,
            completion_tokens: 1,
            total_tokens: 2,
            cached_tokens: None,
            cache_write_tokens: None,
            cost_usd: None,
        }));
        assert_eq!(
            view.metadata(&cfg, &settings),
            "cost est: $0.0012  |  fixture"
        );

        // Context is filled/max tokens in thousands, never bytes.
        let context: Settings = serde_json::from_value(
            json!({"version":1,"status_bar":["context"],"models":{"test":{"context_tokens":10000}}}),
        )
        .unwrap();
        assert_eq!(View::default().metadata(&cfg, &context), "context: ?/10k");
        let mut view = View::default();
        view.usage.add(Some(conversation::Usage {
            prompt_tokens: 1000,
            completion_tokens: 100,
            total_tokens: 1100,
            cached_tokens: None,
            cache_write_tokens: None,
            cost_usd: None,
        }));
        assert_eq!(view.metadata(&cfg, &context), "context: 1.1k/10k");
    }
    #[test]
    fn long_input_and_zero_width_text_have_bounded_layout() {
        let mut editor = Editor::default();
        editor.insert(&"x".repeat(INPUT_LIMIT)).unwrap();
        assert!(editor.line(80).0.width() <= 80);
        let mut rows = VecDeque::new();
        wrap(
            &"\u{301}".repeat(100_000),
            "",
            Style::Plain,
            None,
            80,
            &mut rows,
        );
        assert!(rows.iter().all(|r| r.text.len() <= 8196));
        rows.clear();
        wrap(
            &"x\n".repeat(ROW_LIMIT + 1),
            "",
            Style::Plain,
            None,
            80,
            &mut rows,
        );
        assert_eq!(rows.len(), ROW_LIMIT);
        assert!(rows[0].text.contains("hidden"));
    }
}
