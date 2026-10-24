//! What a turn adds to the scrollback: streamed text, messages, calls and
//! their results, and the records a turn writes.
use super::*;

impl State {
    /// Streamed text is printed a whole line at a time, so the terminal wraps
    /// it and re-wraps it on resize. The unfinished line stays live. Blank
    /// lines at the start and end of a block are dropped, and runs of them
    /// kept as one.
    pub(super) fn stream(&mut self, style: Style, text: &str) {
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
    pub(super) fn line(&mut self, text: String) {
        if text.trim().is_empty() {
            self.blank |= self.begun;
            return;
        }
        let Some(line) = markdown::line(&text, self.stream_style, &mut self.fence) else {
            return;
        };
        if std::mem::take(&mut self.blank) {
            self.out.push(Line(Vec::new()));
        }
        self.begun = true;
        self.block_row(Row::Text, line);
    }
    pub(super) fn flush(&mut self) {
        let text = std::mem::take(&mut self.stream);
        self.line(text);
        (self.begun, self.blank) = (false, false);
        self.fence = markdown::Open::default();
    }
    /// Reasoning streams in: the activity says so, and the trace stays in
    /// the log, for the editor, never on the screen.
    pub(super) fn think(&mut self) {
        if !self.streamed {
            self.activity = Some(if self.compacting {
                self.working()
            } else {
                "thinking"
            });
        }
    }
    pub(super) fn message(&mut self, message: &Message) {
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
                self.model_stopped();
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
    pub(super) fn result(&mut self, call: &Call, message: &Message) {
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
        let line = self.call(call, note, "$ ");
        self.block_row(Row::Text, line);
    }
    /// One logical line: prefix, tool label, description (or command), and
    /// metadata. Scrollback wrapping belongs to the terminal, not the log.
    pub(super) fn call(&self, call: &Call, note: Option<Line>, prefix: &str) -> Line {
        let mut text = match call.tool {
            "shell" => String::new(),
            tool => format!("{tool} "),
        };
        if self.meta.described && !call.description.is_empty() {
            text.push_str(&call.description);
        } else {
            // A literal command shows its first line, with an ellipsis for more.
            text.push_str(call.command.lines().next().unwrap_or(""));
            if call.command.contains('\n') {
                text.push_str(" …");
            }
        }
        let mut line = Line::raw(Style::Secondary, format!("{prefix}{}", safe(&text)));
        if let Some(note) = note {
            line.0.extend(note.0);
        }
        line
    }
    /// A prompt waiting for the turn's next pause: its first line in secondary.
    pub(super) fn waiting(&self, text: &str) -> Line {
        let mut first = text.lines().next().unwrap_or("").to_owned();
        if text.contains('\n') {
            first.push_str(" …");
        }
        Line::raw(Style::Secondary, "» ".into())
            .and(Style::Secondary, safe(&first))
            .clip(self.limit())
    }
    /// The activity while a turn makes progress.
    pub(super) fn working(&self) -> &'static str {
        if self.compacting {
            "compacting"
        } else {
            "working"
        }
    }
    pub fn update(&mut self, event: Event) {
        match event {
            Event::Record(record) => self.record_event(record),
            Event::Requested => {
                if self.activity.is_some()
                    && !matches!(self.activity, Some("cancelling" | "interrupting"))
                {
                    self.model_activity = Some(ModelActivity::Requested);
                    self.streamed = false;
                }
            }
            Event::Generating => {
                if self.model_activity.is_some() {
                    self.model_activity = Some(ModelActivity::Generating);
                }
            }
            Event::Text { content } => {
                self.activity = Some(self.working());
                self.streamed = true;
                self.stream(Style::Plain, &content);
            }
            Event::Reasoning { .. } => self.think(),
            // Only the web client receives these: the terminal UI shows a
            // command's effect on its status line, and asks through its own
            // channel.
            Event::Note { content } => self.note(&content),
            Event::Approval { .. }
            | Event::Control { .. }
            | Event::Resolved { .. }
            | Event::Returned { .. } => {}
            Event::Reset => {
                self.model_stopped();
                self.flush();
                self.streamed = false;
                self.calls.clear();
                self.answered();
            }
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
                        self.alert(&format!("compaction failed: {error}"));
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
    pub(super) fn record_event(&mut self, record: Record) {
        let live = !self.replaying;
        match record {
            Record::Started { .. } => {
                self.model_stopped();
                self.turn = UsageTotal::default();
                if live {
                    self.activity = Some(self.working());
                }
            }
            Record::Attempt(attempt) => {
                self.model_stopped();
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
                self.model_stopped();
                self.flush();
                self.end(outcome, error.as_deref(), ms);
                // The shared owner sends typed failure details in Done;
                // there is no in-process Error with facts to print later.
                if let Some(detail) = detail {
                    self.note(&detail);
                }
            }
            Record::Edit { .. }
            | Record::Policy(_)
            | Record::Settings(_)
            | Record::Trace(_)
            | Record::Frame(_)
            | Record::Child { .. } => {}
        }
    }
}
