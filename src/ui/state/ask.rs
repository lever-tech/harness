//! Approvals: a call that asks waits here for y or n, behind a quiet guard,
//! with one notification per wait. `notify` is shared: the end of a turn
//! posts one through it too.
use super::*;

impl State {
    /// Exercise the same checked presentation as the runtime, without I/O.
    #[cfg(test)]
    pub fn ask(
        &mut self,
        request: &crate::turn::Request,
        child: Option<&str>,
        why: &str,
        now: Instant,
    ) {
        self.ask_display(
            crate::runtime::Question::new(0, 0, request, child.map(str::to_owned), why.into()),
            now,
        );
    }
    /// Show the checked presentation and retain its exact authority target.
    /// Closing this view cannot approve or cancel that question.
    pub fn ask_display(&mut self, mut question: crate::runtime::Question, now: Instant) {
        let label = question
            .child
            .as_deref()
            .map_or(String::new(), |child| format!("child {} · ", safe(child)));
        question.details = format!("{label}{}", question.details);
        question.why = crate::text::escape(&question.why, &[]);
        self.asking.push_back(Ask {
            question,
            live: true,
            ready: now + GUARD,
        });
        // Only the first question is a new call for the user's attention:
        // the rest wait behind it, already shown beside it as queued calls.
        if self.asking.len() == 1 {
            self.show(now);
            if self.meta.notify {
                self.notify("approval waiting");
            }
        }
    }
    /// Present the next question after any blocking answer call returns.
    pub fn show(&mut self, now: Instant) {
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
    /// `? command`, the call's description when the user reads them, its
    /// details, and the rule that asks, each wrapped to the width and kept
    /// off the left edge, so a long call reads as a block.
    pub(super) fn request(&self, ask: &Ask) -> Vec<Line> {
        let width = self.limit();
        let (command, _, _) = layout(&ask.question.call, "? ", "  ", width, 0);
        let mut rows: Vec<Line> = (command.into_iter().enumerate())
            .map(|(index, text)| match index {
                0 => Line::raw(Style::Accent, "? ".into()).and(Style::Plain, text[2..].into()),
                _ => Line::raw(Style::Plain, text),
            })
            .collect();
        // What the call is for, before the facts every call shares: a call
        // with no description, or one the user does not read, adds no row.
        let intent = if self.meta.described && !ask.question.description.is_empty() {
            layout(&ask.question.description, "  ", "  ", width, 0).0
        } else {
            Vec::new()
        };
        rows.extend(
            [
                intent,
                layout(&ask.question.details, "  ", "  ", width, 0).0,
                layout(&ask.question.why, "  ", "  ", width, 0).0,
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
    /// pasted text included, restarts the guard. After `Answer`, the caller
    /// must `show` the next question once the authority call returns.
    pub fn answer(&mut self, input: &Input, now: Instant) -> Action {
        // Empty send cancels this approval along with the run; it never
        // answers yes or skips the approval gate for the next request.
        if let Input::Key(key) = input
            && !self.asking.is_empty()
            && self.confirm.is_none()
            && self.pick.is_none()
            && self.prompt.text.trim().is_empty()
            && !self.pending.is_empty()
            && self
                .keys
                .chain(*key)
                .iter()
                .any(|entry| !entry.twice && entry.bound == Bound::PromptSend)
        {
            return Action::SendNow;
        }
        let Some(ask) = self.asking.front_mut() else {
            return Action::None;
        };
        let mut choice = None;
        if let Input::Key(key) = input {
            let control = key.control;
            let ready = !control && !key.alt && now >= ask.ready;
            match key.code {
                Code::Char('d') if control => return Action::Quit,
                Code::Char('c') if control => return Action::Cancel,
                Code::Esc => return Action::Cancel,
                Code::Char('y') if ready => choice = Some(Approval::AllowOnce),
                Code::Char('n') if ready => choice = Some(Approval::Deny),
                _ => {}
            }
        }
        let Some(choice) = choice else {
            ask.ready = now + GUARD;
            return Action::None;
        };
        let question = self.asking.pop_front().unwrap().question;
        Action::Answer {
            run: question.run,
            id: question.id,
            choice,
        }
    }
    /// An answer in another view resolves this exact call. Keep unrelated
    /// descendant questions and redraw the next one without treating any
    /// buffered key as its answer.
    pub fn resolved(&mut self, run: u64, id: u64, now: Instant) {
        let matches = |ask: &Ask| ask.question.run == run && ask.question.id == id;
        let first = self.asking.front().is_some_and(matches);
        self.asking.retain(|ask| !matches(ask));
        if first {
            self.show(now);
        }
    }
    /// The questions are gone once the turn stops; the calls' results show
    /// what happened. This clears presentation only, never execution permission.
    pub fn answered(&mut self) {
        self.asking.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_resolution_keeps_other_children_with_the_same_call_id() {
        let now = Instant::now();
        let mut state = State::new(Meta::default(), Clock::test(None));
        for (run, id, child) in [(7, 1, None), (8, 1, Some("child"))] {
            state.ask_display(
                crate::runtime::Question {
                    id,
                    run,
                    tool_call_id: "call".into(),
                    call: "true".into(),
                    description: String::new(),
                    details: "details".into(),
                    child: child.map(str::to_owned),
                    why: "ask".into(),
                },
                now,
            );
        }
        state.resolved(8, 1, now);
        assert_eq!(state.asking.len(), 1);
        assert_eq!(state.asking.front().unwrap().question.child, None);
        state.resolved(9, 1, now);
        assert_eq!(state.asking.len(), 1);
        let yes = Input::Key(Key::new(Code::Char('y')));
        assert_eq!(
            state.answer(&yes, now + GUARD),
            Action::Answer {
                run: 7,
                id: 1,
                choice: Approval::AllowOnce,
            }
        );
        assert!(!state.asking());
        assert_eq!(state.answer(&yes, now + GUARD), Action::None);
    }
}
