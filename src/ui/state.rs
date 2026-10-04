//! Pure UI state: the prompt, `:` commands, and the lines a turn adds to the
//! scrollback. Nothing here touches the terminal.
use super::{
    command::{Command, parse, usages},
    input::{Code, Key},
    line::{Line, Style, clip, dollars, layout, plural, safe, tokens},
    prompt::{Prompt, clean},
    width::columns,
};
use crate::{
    conversation::{self, Message, Role},
    error::{Error, Result},
    executor::ShellCall,
    turn::{Event, Outcome},
    usage::{Cost, Rate, UsageTotal},
    wire::Effort,
};
use std::time::{Duration, Instant};

/// Messages shown when a session is opened; older ones stay in the log.
const REPLAY_LIMIT: usize = 64;
const TAIL_LINES: usize = 3;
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

/// A command waiting for the user's approval, escaped. `live` while it
/// is shown above the prompt, until the answer; else it is in the scrollback.
struct Ask {
    id: String,
    command: String,
    details: String,
    live: bool,
}

/// A tool call waiting for its result, since it was asked for.
struct Call {
    id: String,
    command: String,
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
    /// Keys are hinted in the empty prompt until the first one is sent.
    hint: bool,
    asking: Option<Ask>,
    pub reasoning: bool,
    pub usage: UsageTotal,
    /// What the running or last turn used.
    turn: UsageTotal,
    pub meta: Meta,
    pub last_artifact: Option<usize>,
    out: Vec<Line>,
    /// Lines went to the scrollback; the next turn is set apart from them.
    printed: bool,
    stream: String,
    /// The streamed block has text, and a blank line waits for more.
    begun: bool,
    blank: bool,
    stream_style: Style,
    streamed: bool,
    calls: Vec<Call>,
    /// A compaction runs inside the turn.
    compacting: bool,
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
fn clock(elapsed: Duration, tenths: bool) -> String {
    let secs = elapsed.as_secs();
    match secs {
        0..60 if tenths => format!("{secs}.{}s", elapsed.subsec_millis() / 100),
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m{:02}s", secs / 60, secs % 60),
        _ => format!("{}h{:02}m", secs / 3600, secs / 60 % 60),
    }
}

impl State {
    pub fn new(meta: Meta) -> Self {
        Self {
            width: 80,
            height: 24,
            hint: true,
            meta,
            ..Self::default()
        }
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
            self.out.push(Line::new(Style::Gray, line));
        }
    }
    /// One entry of a list, marked if it is the current one.
    pub fn item(&mut self, current: bool, text: &str) {
        let line = match current {
            true => Line::new(Style::Plain, &format!("* {text}")),
            false => Line::new(Style::Gray, &format!("  {text}")),
        };
        self.out.push(line);
    }
    /// A line that needs attention.
    fn alert(&mut self, text: &str) {
        self.out.push(Line::new(Style::Accent, text));
    }
    fn limit(&self) -> usize {
        self.width.saturating_sub(1).max(2)
    }

    pub fn paste(&mut self, text: &str) {
        if let Err(error) = self.prompt.insert(text) {
            self.message = error.name().into();
        }
    }
    /// The session dropped `count` prompts; the first of them returns to the
    /// prompt. A draft there moves to prompt history.
    pub fn rewound(&mut self, count: usize, prompt: String, usage: UsageTotal) {
        self.prompt.replace(prompt);
        self.usage = usage;
        let prompts = plural(count, "prompt");
        self.note(&format!("rewound {prompts}; the model no longer sees them"));
    }
    /// Text back from an external editor. One trailing newline is dropped.
    pub fn edited(&mut self, text: String) {
        let text = clean(&text);
        let text = text.strip_suffix('\n').unwrap_or(&text);
        self.prompt.set(text.into());
    }

    pub fn key(&mut self, key: Key) -> Action {
        self.message.clear();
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
            Code::Enter if !shift => return self.submit(),
            Code::Esc => return Action::Edit,
            Code::Tab if prompt.text.starts_with(':') && !prompt.text.contains('\n') => {
                let line = prompt.text.clone();
                let line = self.complete(&line);
                self.prompt.set(line);
            }
            _ => {
                if let Err(error) = prompt.key(key) {
                    self.message = error.name().into();
                }
            }
        }
        Action::None
    }
    /// Send the prompt, or run it as a `:` command.
    fn submit(&mut self) -> Action {
        let text = self.prompt.text.clone();
        if text.trim().is_empty() {
            return Action::None;
        }
        let parsed = match text.strip_prefix(':') {
            Some(line) => parse(line).map(Action::Run),
            None if self.activity.is_some() => Err(Error::new("Busy")),
            None => Ok(Action::Send(text.clone())),
        };
        let action = match parsed {
            Ok(action) => action,
            Err(error) => {
                self.message = error.name().into();
                return Action::None;
            }
        };
        self.prompt.clear();
        self.prompt.remember(&text);
        self.hint = false;
        action
    }
    /// Complete the last word of a `:` line. Several matches extend to
    /// their common prefix and are listed in the message.
    fn complete(&mut self, line: &str) -> String {
        let text = &line[1..];
        // A `[TEXT]` argument is the whole rest of the line, so all of it is
        // the word to complete.
        let command = text.split_whitespace().next().unwrap_or("");
        let text_arg = usages().any(|(name, arg)| name == command && arg == Some("[TEXT]"));
        let (head, word) = if text_arg {
            (
                format!("{command} "),
                text[command.len()..].trim_start().to_owned(),
            )
        } else {
            match text.rfind(' ') {
                Some(index) => (text[..=index].to_owned(), text[index + 1..].to_owned()),
                None => (String::new(), text.to_owned()),
            }
        };
        let options: Vec<String> = match head.split_whitespace().next() {
            None => usages().map(|(name, _)| name.into()).collect(),
            Some("profile") => self.meta.profiles.clone(),
            Some("effort") => self.meta.efforts.iter().map(|e| e.label().into()).collect(),
            Some(_) => Vec::new(),
        };
        let matches: Vec<&str> = (options.iter().map(String::as_str))
            .filter(|o| o.starts_with(word.as_str()))
            .collect();
        let Some(&first) = matches.first() else {
            return line.into();
        };
        if matches.len() == 1 {
            let takes = usages().any(|(name, arg)| name == first && arg.is_some());
            let space = if head.is_empty() && takes { " " } else { "" };
            return format!(":{head}{first}{space}");
        }
        let mut common = first;
        for other in &matches[1..] {
            let same = (common.chars().zip(other.chars()))
                .take_while(|(a, b)| a == b)
                .map(|(a, _)| a.len_utf8())
                .sum();
            common = &common[..same];
        }
        self.message = safe(&matches.join(" "));
        format!(":{head}{common}")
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
        for (index, line) in text.split('\n').enumerate() {
            let prefix = match index {
                0 => Line::raw(Style::Accent, "› ".into()),
                _ => Line(Vec::new()),
            };
            self.out.push(prefix.and(Style::Bold, safe(line)));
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
                let summary = message
                    .provider_state
                    .as_ref()
                    .and_then(crate::wire::responses::summary);
                if let Some(reasoning) = (message.reasoning.as_deref())
                    .or(summary.as_deref())
                    .filter(|r| replayed && self.reasoning && !r.is_empty())
                {
                    self.stream(Style::Gray, reasoning);
                }
                if let Some(text) = message.content.as_deref().filter(|_| replayed) {
                    self.stream(Style::Plain, text);
                }
                self.flush();
                self.streamed = false;
                for call in &message.tool_calls {
                    let command = (call.arguments()).map_or_else(|_| "?".into(), |a| a.command);
                    self.calls.push(Call {
                        id: call.id.clone(),
                        command,
                        since: Instant::now(),
                    });
                }
            }
            Role::Tool => {
                let index = self
                    .calls
                    .iter()
                    .position(|call| Some(&call.id) == message.tool_call_id.as_ref());
                let command = index.map_or_else(|| "?".into(), |i| self.calls.remove(i).command);
                self.result(&command, message);
            }
        }
    }
    /// `$ command` with its status, then the last lines of output. A status
    /// other than success needs attention.
    fn result(&mut self, command: &str, message: &Message) {
        let mut note = Vec::new();
        let result = message.result.as_ref();
        let fine = result.is_some_and(|r| match r.status {
            conversation::Status::Exited => r.exit_code == Some(0),
            conversation::Status::Edited => true,
            _ => false,
        });
        // Success is quiet: only another exit code is shown.
        let exited = result.is_some_and(|r| r.status == conversation::Status::Exited);
        let style = if fine { Style::Gray } else { Style::Accent };
        note.extend(
            result
                .map(|r| (style, safe(&r.headline())))
                .filter(|_| !(fine && exited)),
        );
        // The text is a headline and notes, a blank line, then the output.
        let content = message.content.as_deref().unwrap_or("");
        let output = content.split_once("\n\n").map_or("", |(_, output)| output);
        let lines = output.lines().count();
        if lines > 0 {
            note.push((Style::Gray, plural(lines, "line")));
        }
        let artifact = result.and_then(|r| r.artifact.as_deref());
        if let Some(n) = artifact.and_then(crate::session::artifact_index) {
            note.push((Style::Gray, format!(":out {n}")));
            self.last_artifact = Some(n);
        }
        let note = (!note.is_empty()).then(|| {
            let mut line = Line::raw(Style::Gray, "  ".into());
            line.0.extend(Line::parts(note).0);
            line
        });
        self.out.push(self.call(command, note));
        let skip = lines.saturating_sub(TAIL_LINES);
        for line in output.lines().skip(skip) {
            let line = Line::raw(Style::Gray, format!("│ {}", safe(line)));
            self.out.push(line.clip(self.limit()));
        }
    }
    /// `$ command`, its first line only, then `note`. The command gives way
    /// so the note fits.
    fn call(&self, command: &str, note: Option<Line>) -> Line {
        let mut first = command.lines().next().unwrap_or("").to_owned();
        if command.contains('\n') {
            first.push_str(" …");
        }
        let width = self.limit();
        let room = note.as_ref().map_or(0, |note| columns(&note.text()));
        let room = width.saturating_sub(room).max(width / 2);
        let line = Line::raw(Style::Accent, "$ ".into()).and(Style::Plain, safe(&first));
        let mut line = line.clip(room);
        line.0.extend(note.into_iter().flat_map(|note| note.0));
        line.clip(width)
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
            Event::Started { .. } => self.activity = Some(self.working()),
            Event::Text { content } => {
                self.activity = Some(self.working());
                self.streamed = true;
                self.stream(Style::Plain, &content);
            }
            Event::Reasoning { content } if self.reasoning => self.stream(Style::Gray, &content),
            Event::Reasoning { .. } => self.activity = Some("thinking"),
            Event::Attempt {
                error,
                retry_ms: Some(_),
                ..
            } => {
                self.activity = Some("retrying");
                self.message = error.unwrap_or("retry").into();
            }
            Event::Attempt {
                speed: Some(speed), ..
            } => self.turn.timed(speed),
            Event::Assistant { message, usage } => {
                self.usage.add(usage);
                self.turn.add(usage);
                self.message(&message);
            }
            Event::Tool { message } => self.message(&message),
            Event::Warning { content } => self.message = safe(&content),
            Event::Compacting => {
                self.flush();
                self.compacting = true;
                self.activity = Some(self.working());
                self.note(COMPACTING);
            }
            Event::Compacted { removed, error } => {
                self.flush();
                self.compacting = false;
                self.activity = Some(self.working());
                match error {
                    None => {
                        self.usage.last = None;
                        let messages = plural(removed, "message");
                        self.note(&format!("compacted: {messages} removed"));
                    }
                    Some(error) => {
                        self.alert(&format!("compaction failed: {error}; nothing changed"))
                    }
                }
            }
            _ => {}
        }
    }
    /// Ask about the full, escaped request above the prompt. One taller than
    /// half the terminal goes to the scrollback, so all of it stays in view.
    pub fn ask(&mut self, request: &ShellCall) {
        self.flush();
        let timeout = Duration::from_millis(request.timeout_ms.into());
        let mut ask = Ask {
            id: request.tool_call_id.clone(),
            command: request.command.as_bytes().escape_ascii().to_string(),
            details: format!(
                "cwd {} · shell {} · timeout {}",
                request.cwd.as_os_str().as_encoded_bytes().escape_ascii(),
                request.shell.as_os_str().as_encoded_bytes().escape_ascii(),
                clock(timeout, timeout.subsec_millis() > 0)
            ),
            live: true,
        };
        let rows = self.request(&ask);
        // With the answer keys and the status line.
        if rows.len() + 2 > self.height / 2 {
            self.out.extend(rows);
            ask.live = false;
        }
        self.asking = Some(ask);
    }
    /// `? command` and its details, wrapped to the width.
    fn request(&self, ask: &Ask) -> Vec<Line> {
        let width = self.limit();
        let (command, _, _) = layout(&ask.command, "? ", width, 0);
        let (details, _, _) = layout(&ask.details, "  ", width, 0);
        let mut rows: Vec<Line> = (command.into_iter().enumerate())
            .map(|(index, text)| match index {
                0 => Line::raw(Style::Accent, "? ".into()).and(Style::Plain, text[2..].into()),
                _ => Line::raw(Style::Plain, text),
            })
            .collect();
        rows.extend(details.into_iter().map(|text| Line::raw(Style::Gray, text)));
        rows
    }
    /// The question is gone once answered; the call's result shows what
    /// happened.
    pub fn answered(&mut self) {
        self.asking = None;
    }
    /// End the turn with a line that says how long it took, its tokens, and
    /// cost.
    pub fn finished(&mut self, result: &Result<Outcome>, elapsed: Duration) {
        self.flush();
        self.calls.clear();
        self.streamed = false;
        self.compacting = false;
        self.activity = None;
        self.since = None;
        self.asking = None;
        let mut parts = vec![clock(elapsed, true)];
        if self.turn.complete && self.turn.last.is_some() {
            parts.push(format!(
                "{} in, {} out",
                tokens(self.turn.prompt),
                tokens(self.turn.completion)
            ));
            let speeds: Vec<String> = [(self.turn.encode, "enc"), (self.turn.decode, "dec")]
                .into_iter()
                .filter_map(|(speed, name)| rate(speed).map(|rate| format!("{rate} {name}")))
                .collect();
            if !speeds.is_empty() {
                parts.push(speeds.join(", "));
            }
            parts.extend(self.cost(&self.turn));
        }
        // The UI answers every ask, so a turn that ends well has completed.
        if let Err(error) = result {
            self.usage.complete = false;
            let outcome = match error.name() {
                "Cancelled" => "cancelled".into(),
                name => format!("failed: {name}"),
            };
            parts.insert(0, outcome);
        }
        // In accent, so the end of a turn is easy to find.
        let line = Line::parts(parts.iter().map(|part| (Style::Accent, safe(part))));
        self.out.push(line.clip(self.limit()));
    }
    /// Provider-reported cost, else an estimate from profile rates.
    fn cost(&self, usage: &UsageTotal) -> Option<String> {
        match (usage.provider_cost(), self.meta.cost) {
            (Some(cost), _) => Some(dollars(cost)),
            (None, Some(rates)) => usage.estimate(&rates).map(|e| format!("~{}", dollars(e))),
            (None, None) => None,
        }
    }
    /// Show the end of a recorded conversation and offer its prompts as history.
    pub fn replay(&mut self, messages: &[Message], usage: UsageTotal) {
        for message in messages.iter().filter(|m| m.typed()) {
            self.prompt
                .remember(message.content.as_deref().unwrap_or(""));
        }
        let shown = messages.iter().filter(|m| m.role != Role::System).count();
        let skip = shown.saturating_sub(REPLAY_LIMIT);
        if skip > 0 {
            self.note(&format!("{} not shown", plural(skip, "earlier message")));
        }
        self.calls.clear();
        self.last_artifact = None;
        for message in messages
            .iter()
            .filter(|m| m.role != Role::System)
            .skip(skip)
        {
            self.message(message);
        }
        // Calls a stopped process left without a result.
        for call in std::mem::take(&mut self.calls) {
            let note = "  no result: it may have run";
            let note = Line::raw(Style::Accent, note.into());
            self.out.push(self.call(&call.command, Some(note)));
        }
        self.usage = usage;
    }

    /// The status line in `width` columns. Parts in display order, each with
    /// a rank: when the line is too wide, the highest rank goes first. The
    /// message, activity, and HTTP need attention.
    pub fn status(&self, width: usize) -> Line {
        let mut parts: Vec<(u8, Style, String)> = Vec::new();
        if !self.message.is_empty() {
            parts.push((1, Style::Accent, self.message.clone()));
        }
        parts.push((4, Style::Gray, safe(&self.meta.head)));
        let filled = self
            .usage
            .last
            .map(|usage| usage.prompt_tokens + usage.completion_tokens);
        let context = match (filled, self.meta.context_tokens) {
            (Some(filled), Some(max)) => Some(format!("{}/{} ctx", tokens(filled), tokens(max))),
            (Some(filled), None) => Some(format!("{} ctx", tokens(filled))),
            _ => None,
        };
        parts.extend(context.map(|context| (2, Style::Gray, context)));
        // No cost before the first response: zero would be noise.
        if filled.is_some() {
            parts.extend(self.cost(&self.usage).map(|cost| (3, Style::Gray, cost)));
        }
        if let Some(activity) = self.activity {
            let text = match self.since {
                Some(since) => format!("{activity} {}", clock(since.elapsed(), false)),
                None => activity.into(),
            };
            parts.push((0, Style::Accent, text));
            if activity != "cancelling" {
                parts.push((5, Style::Gray, "ctrl-c cancels".into()));
            }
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
        let asked = self.asking.as_ref().map(|ask| ask.id.as_str());
        for call in self
            .calls
            .iter()
            .filter(|call| Some(call.id.as_str()) != asked)
        {
            let note = Line::raw(
                Style::Gray,
                format!("  {}", clock(call.since.elapsed(), false)),
            );
            top.push(self.call(&call.command, Some(note)));
        }
        // The prompt is set apart as the turn it starts will be.
        if self.printed || !self.out.is_empty() || !top.is_empty() {
            top.extend([Line(Vec::new()), Line(Vec::new())]);
        }
        let (mut rows, mut row, column) = if let Some(ask) = &self.asking {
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
            let prompt = &self.prompt;
            let (rows, row, column) = layout(&prompt.text, "› ", width, prompt.cursor);
            // Gray while a turn runs: the prompt cannot be sent yet.
            let marker = match self.activity {
                Some(_) => Style::Gray,
                None => Style::Accent,
            };
            let mut rows: Vec<Line> = (rows.into_iter().enumerate())
                .map(|(index, text)| match index {
                    0 => {
                        Line::raw(marker, "› ".into()).and(Style::Plain, text["› ".len()..].into())
                    }
                    _ => Line::raw(Style::Plain, text),
                })
                .collect();
            if self.hint && prompt.text.is_empty() && self.activity.is_none() {
                let hint = clip("enter sends · esc edits in $EDITOR · :help", width - 2);
                rows[0] = rows[0].clone().and(Style::Gray, hint);
            }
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
        lines.push(self.status(width));
        (lines, row, column)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        conversation::{Call as ToolCall, ToolResult},
        ui::prompt::INPUT_LIMIT,
        usage::{Speed, Usage},
    };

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
        assert_eq!(press(&mut ui, "\r"), Action::None);
        assert_eq!(ui.message, "Busy");
        assert_eq!(control(&mut ui, 'c'), Action::Cancel);
        ui.activity = None;
        assert_eq!(control(&mut ui, 'c'), Action::None);
        assert_eq!(ui.prompt.text, "");
        assert_eq!(control(&mut ui, 'c'), Action::Quit);
        assert_eq!(control(&mut ui, 'd'), Action::Quit);
    }

    #[test]
    fn paste_is_bounded() {
        let mut ui = state();
        let long = "z".repeat(INPUT_LIMIT);
        ui.paste(&long);
        ui.paste("more");
        assert_eq!(ui.message, "InputLimit");
        assert_eq!(ui.prompt.text.len(), INPUT_LIMIT);
    }

    #[test]
    fn commands_complete() {
        let mut ui = state();
        press(&mut ui, ":pr\t");
        assert_eq!(ui.prompt.text, ":profile ");
        press(&mut ui, "f\t");
        assert_eq!(ui.prompt.text, ":profile fa");
        assert_eq!(ui.message, "fast fable");
        press(&mut ui, "s\t");
        assert_eq!(
            press(&mut ui, "\r"),
            Action::Run(Command {
                name: "profile",
                arg: Some("fast".into())
            })
        );
        assert_eq!(ui.prompt.text, "");
        let mut spaced = state();
        spaced.meta.profiles = vec![
            "GLM 5.3 Flash".into(),
            "MiMo V2.6 Flash".into(),
            "MiMo V2.6 Pro [EXPENSIVE]".into(),
        ];
        press(&mut spaced, ":profile GLM\t");
        assert_eq!(spaced.prompt.text, ":profile GLM 5.3 Flash");
        press(&mut spaced, "\r");
        assert_eq!(
            press(&mut spaced, ":profile MiMo\t"),
            Action::None,
            "several matches list and extend to the common prefix"
        );
        assert_eq!(spaced.prompt.text, ":profile MiMo V2.6 ");
        assert_eq!(spaced.message, "MiMo V2.6 Flash MiMo V2.6 Pro [EXPENSIVE]");
        press(&mut spaced, "Pro [EXPENSIVE]\t");
        assert_eq!(spaced.prompt.text, ":profile MiMo V2.6 Pro [EXPENSIVE]");
        assert_eq!(
            press(&mut spaced, "\r"),
            Action::Run(Command {
                name: "profile",
                arg: Some("MiMo V2.6 Pro [EXPENSIVE]".into())
            })
        );
        ui.prompt.clear();
        press(&mut ui, ":bogus\r");
        assert_eq!(ui.message, "UnknownCommand");
        assert_eq!(ui.prompt.text, ":bogus", "a failed command stays to fix");
        ui.prompt.clear();
        press(&mut ui, ":he\t");
        assert_eq!(ui.prompt.text, ":help", "a bare command takes no space");
        ui.prompt.clear();
        press(&mut ui, ":eff\t");
        assert_eq!(ui.prompt.text, ":effort ");
        press(&mut ui, "\t");
        assert_eq!(ui.message, "low high");
        assert_eq!(
            press(&mut ui, "h\t\r"),
            Action::Run(Command {
                name: "effort",
                arg: Some("high".into())
            })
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
            r#"{"command":"seq 4","cwd":"."}"#.into(),
        ));
        ui.update(Event::Assistant {
            message,
            usage: None,
        });
        assert_eq!(
            texts(&ui.take()),
            ["next is a longer row"],
            "streamed text is not printed twice"
        );
        ui.width = 40;
        let (live, _, _) = ui.live(10);
        assert_eq!(
            texts(&live[..4]),
            ["$ seq 4  0s", "", "", "› "],
            "a running call shows its time; two blank lines set the prompt apart"
        );
        let result = ToolResult {
            exit_code: Some(0),
            artifact: Some("tool-3.bin".into()),
            ..ToolResult::new(crate::conversation::Status::Exited)
        };
        let text = "exit 0\n\na\nb\nc\nd\n".into();
        ui.update(Event::Tool {
            message: Message::tool("one".into(), result, text),
        });
        let lines = ui.take();
        let first = "$ seq 4  4 lines · :out 3";
        assert_eq!(texts(&lines), [first, "│ b", "│ c", "│ d"]);
        assert_eq!(lines[0].0[0], (Style::Accent, "$ ".into()));
        assert_eq!(
            lines[0].0.last().unwrap().0,
            Style::Gray,
            "success is quiet"
        );
        assert_eq!(ui.last_artifact, Some(3));
        ui.update(Event::Assistant {
            message: Message::text(Role::Assistant, String::new()),
            usage: None,
        });
        let mut call = Message::text(Role::Assistant, String::new());
        call.tool_calls.push(ToolCall::shell(
            "two".into(),
            format!(r#"{{"command":"false {}","cwd":"."}}"#, "x".repeat(80)),
        ));
        ui.update(Event::Assistant {
            message: call,
            usage: None,
        });
        let failed = ToolResult {
            exit_code: Some(1),
            ..ToolResult::new(crate::conversation::Status::Exited)
        };
        ui.width = 30;
        ui.update(Event::Tool {
            message: Message::tool("two".into(), failed, "exit 1".into()),
        });
        let lines = ui.take();
        let line = lines.last().unwrap();
        assert!(line.text().ends_with("x  exit 1"), "the command gives way");
        assert_eq!(columns(&line.text()), 29);
        assert_eq!(line.0.last().unwrap(), &(Style::Accent, "exit 1".into()));
        // Hidden reasoning shows as activity only.
        ui.update(Event::Reasoning {
            content: "hmm".into(),
        });
        assert_eq!(ui.activity, Some("thinking"));
        assert!(ui.take().is_empty());
        ui.width = 34;
        ui.finished(&Err(Error::new("Cancelled")), Duration::ZERO);
        let lines = ui.take();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text(), "cancelled · 0.0s");
        assert_eq!(
            lines[0]
                .0
                .iter()
                .map(|(style, _)| *style)
                .collect::<Vec<_>>(),
            [Style::Accent, Style::Gray, Style::Accent],
            "accent but for the separators"
        );
        assert_eq!(ui.activity, None);
    }

    #[test]
    fn output_is_escaped_and_approval_shows_exact_bytes() {
        let mut ui = state();
        ui.update(Event::Text {
            content: "a\x1b[2J\u{202e}b\tc\n".into(),
        });
        assert_eq!(texts(&ui.take()), ["a\\u{1b}[2J\\u{202e}b    c"]);
        ui.ask(&ShellCall {
            tool_call_id: "one".into(),
            command: "echo \x1b[2J\u{200b}\n\t".into(),
            cwd: "/fixture".into(),
            shell: "/bin/sh".into(),
            timeout_ms: 1000,
        });
        assert!(
            ui.take().is_empty(),
            "the question stays out of the scrollback"
        );
        let (live, row, _) = ui.live(10);
        assert_eq!(
            texts(&live[..5]),
            [
                "",
                "",
                "? echo \\x1b[2J\\xe2\\x80\\x8b\\n\\t",
                "  cwd /fixture · shell /bin/sh · timeout 1s",
                "y runs it once · n declines · esc cancels the turn",
            ]
        );
        assert_eq!(row, 4);
        ui.answered();
        assert!(ui.take().is_empty());
        let (live, _, _) = ui.live(10);
        assert_eq!(
            texts(&live[..3]),
            ["", "", "› "],
            "no hint while the turn runs"
        );
        // Too tall for half the terminal: the scrollback keeps all of it.
        ui.height = 6;
        ui.ask(&ShellCall {
            tool_call_id: "two".into(),
            command: "echo two".into(),
            cwd: "/fixture".into(),
            shell: "/bin/sh".into(),
            timeout_ms: 1000,
        });
        assert_eq!(
            texts(&ui.take()),
            ["? echo two", "  cwd /fixture · shell /bin/sh · timeout 1s"]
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
        ui.meta.cost = Some(Cost {
            input_usd_per_million: 1.0,
            output_usd_per_million: 2.0,
            cache_read_usd_per_million: None,
            cache_write_usd_per_million: None,
        });
        ui.usage.add(Some(Usage {
            prompt_tokens: 1000,
            completion_tokens: 100,
            cached_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
            cost_usd: None,
        }));
        assert_eq!(ui.status(80).text(), "fast · 1.1k/10k ctx · ~$0.0012");
        ui.meta.head = "work high".into();
        ui.activity = Some("working");
        ui.meta.http = true;
        assert_eq!(
            ui.status(41).text(),
            "1.1k/10k ctx · working · HTTP allowed"
        );
        let status = ui.status(24);
        assert_eq!(status.text(), "working · HTTP allowed");
        assert_eq!(status.0[0], (Style::Accent, "working".into()));
        assert_eq!(status.0[1], (Style::Gray, " · ".into()));
        assert_eq!(ui.status(4).text(), "work");

        ui.width = 80;
        ui.user("hi");
        let rate = |tokens, ms, measured| Rate {
            tokens,
            ms,
            measured,
        };
        for speed in [
            Speed {
                encode: Some(rate(800, 1000, false)),
                decode: Some(rate(4, 1000, true)),
            },
            Speed {
                encode: None,
                decode: Some(rate(4, 500, false)),
            },
        ] {
            ui.update(Event::Attempt {
                attempt: 1,
                http_status: 200,
                error: None,
                bytes: 0,
                ms: 0,
                retry_ms: None,
                speed: Some(speed),
            });
        }
        ui.update(Event::Assistant {
            message: Message::text(Role::Assistant, "ok".into()),
            usage: Some(Usage {
                prompt_tokens: 850,
                completion_tokens: 2500,
                cached_tokens: None,
                cache_write_tokens: None,
                reasoning_tokens: None,
                cost_usd: None,
            }),
        });
        ui.finished(&Ok(Outcome::Completed), Duration::from_millis(3240));
        let end = "3.2s · 850 in, 2.5k out · 800/s enc, ~5.3/s dec · ~$0.00585";
        assert_eq!(texts(&ui.take()), ["› hi", "ok", end]);
        // Only turns are set apart.
        ui.user("again");
        ui.finished(&Err(Error::new("Timeout")), Duration::from_secs(75));
        let end = "failed: Timeout · 1m15s";
        assert_eq!(texts(&ui.take()), ["", "", "› again", end]);
        // A reply's outer blank lines go; runs of them inside become one.
        ui.update(Event::Text {
            content: "\n\na\n\n\n\nb\n\n".into(),
        });
        ui.update(Event::Assistant {
            message: Message::text(Role::Assistant, String::new()),
            usage: None,
        });
        assert_eq!(texts(&ui.take()), ["a", "", "b"]);
        ui.activity = Some("working");
        ui.since = Some(Instant::now());
        assert_eq!(
            ui.status(80).text(),
            "work high · working 0s · ctrl-c cancels · HTTP allowed"
        );
        ui.prompt.clear();
        let (live, _, _) = ui.live(10);
        assert_eq!(
            live[live.len() - 2].0[0],
            (Style::Gray, "› ".into()),
            "busy prompt"
        );
    }

    #[test]
    fn clocks_cut_to_their_unit() {
        let at = |ms| Duration::from_millis(ms);
        assert_eq!(clock(at(59_960), true), "59.9s");
        assert_eq!(clock(at(59_960), false), "59s");
        assert_eq!(clock(at(75_000), true), "1m15s");
        assert_eq!(clock(at(3_725_000), false), "1h02m");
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
            error: None,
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
    fn the_empty_prompt_hints_keys_until_the_first_send() {
        let mut ui = state();
        let (live, row, column) = ui.live(10);
        assert_eq!(
            live[0].text(),
            "› enter sends · esc edits in $EDITOR · :help"
        );
        assert_eq!((row, column), (0, 2));
        press(&mut ui, "hi\r");
        let (live, _, _) = ui.live(10);
        assert_eq!(live[0].text(), "› ");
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
        ui.rewound(2, "earlier".into(), UsageTotal::default());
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
        ui.replay(&messages, UsageTotal::default());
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
            let arguments = format!(r#"{{"command":"{command}","cwd":"."}}"#);
            reply.tool_calls.push(ToolCall::shell(id.into(), arguments));
        }
        let mut result = Message::text(Role::Tool, "exit 0".into());
        result.tool_call_id = Some("a".into());
        let messages = [Message::text(Role::User, "q".into()), reply, result];
        ui.replay(&messages, UsageTotal::default());
        let lines = ui.take();
        let pending = |text: &str| {
            let line = lines.iter().find(|line| line.text().starts_with(text));
            line.unwrap().text().contains("  no result")
        };
        assert!(pending("$ ls") && !pending("$ pwd"));
        assert!(lines.last().unwrap().text().starts_with("$ ls  no result"));
    }
}
