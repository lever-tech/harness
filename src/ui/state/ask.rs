//! Approvals: a call that asks waits here for y or n, behind a quiet guard,
//! with one notification each. `notify` is shared: the end of a turn posts
//! one through it too.
use super::*;

impl State {
    /// Exercise the same checked presentation as the runtime, without I/O.
    #[cfg(test)]
    pub fn ask(
        &mut self,
        request: &crate::turn::Request,
        child: Option<&str>,
        why: &str,
        reply: SyncSender<Approval>,
        now: Instant,
    ) {
        let question =
            crate::runtime::Question::new(0, 0, request, child.map(str::to_owned), why.into());
        self.ask_display(
            &question.tool_call_id,
            question.call,
            question.details,
            child,
            why,
            reply,
            now,
        );
    }
    /// Show the runtime's checked presentation, not an executable request.
    /// The reply belongs only to this view; closing it cannot approve or
    /// cancel the authority's request.
    #[allow(clippy::too_many_arguments)]
    pub fn ask_display(
        &mut self,
        id: &str,
        command: String,
        details: String,
        child: Option<&str>,
        why: &str,
        reply: SyncSender<Approval>,
        now: Instant,
    ) {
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
    /// An answer in another view resolves this exact call. Keep unrelated
    /// descendant questions and redraw the next one without treating any
    /// buffered key as its answer.
    pub fn resolved(&mut self, id: &str, child: Option<&str>, now: Instant) {
        let matches = |ask: &Ask| ask.id == id && ask.child.as_deref() == child;
        let first = self.asking.front().is_some_and(matches);
        self.asking.retain(|ask| !matches(ask));
        if first {
            self.show(now);
        }
    }
    /// The questions are gone once the turn stops; the calls' results show
    /// what happened. Dropping their replies refuses calls not answered.
    pub fn answered(&mut self) {
        self.asking.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn remote_resolution_keeps_other_children_with_the_same_call_id() {
        let now = Instant::now();
        let mut state = State::new(Meta::default(), Clock::test(None));
        let (root, root_answer) = mpsc::sync_channel(1);
        let (child, child_answer) = mpsc::sync_channel(1);
        state.ask_display(
            "call",
            "root".into(),
            "details".into(),
            None,
            "ask",
            root,
            now,
        );
        state.ask_display(
            "call",
            "child".into(),
            "details".into(),
            Some("child"),
            "ask",
            child,
            now,
        );
        state.resolved("call", Some("child"), now);
        assert_eq!(state.asking.len(), 1);
        assert_eq!(state.asking.front().unwrap().child, None);
        assert!(matches!(
            child_answer.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
        assert!(matches!(
            root_answer.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        state.resolved("absent", None, now);
        assert_eq!(state.asking.len(), 1);
        state.resolved("call", None, now);
        assert!(!state.asking());
        assert!(matches!(
            root_answer.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }
}
