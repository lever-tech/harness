//! What a turn adds to the transcript: streamed text, messages, calls and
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
            let part = safe(part);
            self.streamed_text.push_str(&part);
            self.stream.push_str(&part);
        }
    }
    pub(super) fn line(&mut self, text: String) {
        let blank = text.trim().is_empty();
        let rows = self.blocks.push(&text, self.stream_style, self.limit());
        for line in rows {
            self.text_row(line);
        }
        if blank {
            self.blank |= self.begun;
        }
    }
    /// One row of reply text, with the blank row a block's end asked for.
    fn text_row(&mut self, line: Line) {
        if std::mem::take(&mut self.blank) {
            self.out.push(Line(Vec::new()));
        }
        self.begun = true;
        self.block_row(Row::Text, line);
    }
    pub(super) fn flush(&mut self) {
        let text = std::mem::take(&mut self.stream);
        self.line(text);
        for line in self.blocks.flush() {
            self.text_row(line);
        }
        (self.begun, self.blank) = (false, false);
        self.blocks = markdown::Blocks::default();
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
                let streamed = std::mem::take(&mut self.streamed_text);
                match message.content.as_deref() {
                    Some(text) if !self.streamed => self.stream(Style::Plain, text),
                    // The record is what the turn kept. What the stream did
                    // not reach — a line that failed to land, a reader that
                    // joined as the turn closed — follows what it did,
                    // instead of being dropped with the stream.
                    Some(text) => {
                        if let Some(rest) = text.strip_prefix(streamed.as_str())
                            && !rest.is_empty()
                        {
                            self.stream(Style::Plain, rest);
                        }
                    }
                    None => {}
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
        // The row a click opens this call's output from: the file is named on
        // the row, and the row keeps no other mark of it.
        if let Some(output) = &call.output {
            if self.outputs.len() >= OUTPUTS {
                self.outputs.clear();
            }
            self.outputs.insert(line.text(), output.clone());
        }
        self.call_row(call, line, result.and_then(|r| r.elapsed_ms), !fine);
    }
    /// What a call shows as itself: the model's one sentence when
    /// descriptions are on, else the command's first line, with an ellipsis
    /// for more. Escaped by the rows that show it, never here.
    pub(super) fn label(&self, call: &Call) -> String {
        if self.meta.described && !call.description.is_empty() {
            return call.description.clone();
        }
        let mut text = call.command.lines().next().unwrap_or("").to_owned();
        if call.command.contains('\n') {
            text.push_str(" …");
        }
        text
    }
    /// One logical line: prefix, tool label, description (or command), and
    /// metadata. Scrollback wrapping belongs to the terminal, not the log.
    pub(super) fn call(&self, call: &Call, note: Option<Line>, prefix: &str) -> Line {
        let mut text = match call.tool {
            "shell" => String::new(),
            tool => format!("{tool} "),
        };
        text.push_str(&self.label(call));
        let mut line = Line::raw(Style::Secondary, format!("{prefix}{}", safe(&text)));
        if let Some(note) = note {
            line.0.extend(note.0);
        }
        line
    }
    /// A prompt waiting for the turn's next pause: the `»` of the input's
    /// frame in the accent, its place in the queue when several wait, and its
    /// own first line as the prompt's.
    pub(super) fn waiting(&self, number: Option<&str>, text: &str) -> Line {
        let mut first = text.lines().next().unwrap_or("").to_owned();
        if text.contains('\n') {
            first.push_str(" …");
        }
        let mut line = Line::raw(Style::Accent, "» ".into());
        if let Some(number) = number {
            line = line.and(Style::Secondary, number.to_owned());
        }
        line.and(Style::Plain, safe(&first)).clip(self.limit())
    }
    /// The activity while a turn makes progress.
    pub(super) fn working(&self) -> &'static str {
        if self.compacting {
            "compacting"
        } else {
            "working"
        }
    }
    /// Apply an event a reader took from the session's files: a turn this
    /// view did not start shows as running here, timed from the clock the
    /// record carries.
    pub fn followed(&mut self, event: Event) {
        if let Event::Record(Record::Started { at_ms }) = &event
            && self.since.is_none()
            && !self.following
        {
            self.running(*at_ms);
        }
        self.update(event);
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
                self.streamed_text.clear();
                self.streamed = false;
                self.calls.clear();
                self.answered();
            }
            Event::Warning { content } => self.message = safe(&content),
            Event::Dropped => {
                self.flush();
                self.streamed_text.clear();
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
                // What the model reasoned before its answer began: it reads
                // between the calls, and folds with them.
                if attempt.error.is_none()
                    && let Some(ms) = attempt.thinking()
                {
                    self.flush();
                    let text = format!("Thinking {}", duration(Duration::from_millis(ms), false));
                    self.think_row(Line::raw(Style::Secondary, text));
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
                if live {
                    // The end of a turn makes an unanswered call one that may
                    // have run; only then is its row drawn.
                    self.unanswered();
                    self.unfollowed();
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
