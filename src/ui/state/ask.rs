//! Approvals: a call that asks waits here for y or n, behind a quiet guard,
//! with one notification each. `notify` is shared: the end of a turn posts
//! one through it too.
use super::*;

impl State {
    /// Ask about the full request above the prompt, at `now`, with `why`,
    /// the policy rule that asks; the answer goes to `reply`. A `child`'s
    /// request is labeled with its name. While another waits, it waits its
    /// turn. The text is kept raw: `request` escapes and wraps it.
    pub fn ask(
        &mut self,
        request: &Request,
        child: Option<&str>,
        why: &str,
        reply: SyncSender<Approval>,
        now: Instant,
    ) {
        let (id, command, details) = match request {
            Request::Shell(request) => {
                let timeout = Duration::from_secs(request.timeout_s.into());
                let environment = &request.environment;
                let argv: Vec<_> = (std::iter::once(environment.program.to_string_lossy()))
                    .chain(environment.args.iter().map(Into::into))
                    .map(|word| crate::text::shell_word(&safe(&word)))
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
                (&request.tool_call_id, request.command.clone(), details)
            }
            Request::Mcp(request) => {
                // The server and tool, then the arguments, one JSON line
                // each: the command's own newlines, not escaped ones.
                let tool = request.tool.as_deref().unwrap_or_default();
                let mut command = format!("{} {tool}", request.server);
                let arguments = Value::Object(request.arguments.clone().unwrap_or_default());
                let pretty = serde_json::to_string_pretty(&arguments).unwrap_or_default();
                for line in pretty.lines() {
                    command = command + "\n" + line;
                }
                let timeout = Duration::from_secs(request.timeout_s.into());
                let program = std::iter::once(request.program.as_os_str().as_encoded_bytes())
                    .chain(request.args.iter().map(|arg| arg.as_bytes()))
                    .map(|word| safe(&String::from_utf8_lossy(word)))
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
                        command = command + "\n" + line;
                    }
                }
                let details = "a child: it runs its own turns with its profile's policy".into();
                (&request.tool_call_id, command, details)
            }
        };
        let label = child.map_or(String::new(), |child| format!("child {} · ", safe(child)));
        let ask = Ask {
            id: id.to_owned(),
            child: child.map(str::to_owned),
            command,
            details: format!("{label}{details}"),
            why: crate::text::escape(why, &[]),
            live: true,
            reply,
            ready: now + GUARD,
        };
        self.asking.push_back(ask);
        if self.asking.len() == 1 {
            self.show(now);
        }
        if self.meta.notify {
            self.notify("approval waiting");
        }
    }
    /// Show the first call that waits, from `now`.
    pub(super) fn show(&mut self, now: Instant) {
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
    /// session and `event`, never the command: notification centers keep
    /// what they show, and a command can hold a secret. tmux passes the
    /// notification on only wrapped, with `allow-passthrough on`; the bell
    /// goes as it is.
    pub(super) fn notify(&mut self, event: &str) {
        let session = self.meta.name.as_deref().unwrap_or(&self.meta.id);
        // A `;` would end the body's field early.
        let osc = format!(
            "\x1b]777;notify;lh;{event} ({})\x07",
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
    /// `? command`, the call's details, and the rule that asks, each wrapped
    /// to the width and kept off the left edge, so a long call reads as a
    /// block.
    pub(super) fn request(&self, ask: &Ask) -> Vec<Line> {
        let width = self.limit();
        let (command, _, _) = layout(&ask.command, "? ", "  ", width, 0);
        let mut rows: Vec<Line> = (command.into_iter().enumerate())
            .map(|(index, text)| match index {
                0 => Line::raw(Style::Accent, "? ".into()).and(Style::Plain, text[2..].into()),
                _ => Line::raw(Style::Plain, text),
            })
            .collect();
        rows.extend(
            [
                layout(&ask.details, "  ", "  ", width, 0).0,
                layout(&ask.why, "  ", "  ", width, 0).0,
            ]
            .concat()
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
}
