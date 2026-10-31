//! Approvals: a call that asks waits here for y or n, behind a quiet guard,
//! with one notification per wait, which the core writes. These bridges give
//! it this view's width and clock.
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
            crate::runtime::question(0, 0, request, child.map(str::to_owned), why.into()),
            now,
        );
    }
    /// Show the checked presentation and retain its exact authority target.
    /// Closing this view cannot approve or cancel that question.
    pub fn ask_display(&mut self, question: lh_core::authority::Question, now: Instant) {
        let moment = self.clock.moment_at(now);
        self.core.ask_display(&self.local, question, moment)
    }
    /// Present the next question after any blocking answer call returns.
    pub fn show(&mut self, now: Instant) {
        let moment = self.clock.moment_at(now);
        self.core.show(&self.local, moment)
    }
    /// An answer in another view resolves this exact call. Keep unrelated
    /// descendant questions and redraw the next one without treating any
    /// buffered key as its answer.
    pub fn resolved(&mut self, run: u64, id: u64, now: Instant) {
        let moment = self.clock.moment_at(now);
        self.core.resolved(&self.local, run, id, moment)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_resolution_keeps_other_children_with_the_same_call_id() {
        let clock = Clock::test(None);
        let now = clock.now();
        let mut state = State::new(Meta::default(), Host::default(), clock);
        for (run, id, child) in [(7, 1, None), (8, 1, Some("child"))] {
            state.ask_display(
                lh_core::authority::Question {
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
            state.answer(&yes, now + Duration::from_millis(GUARD)),
            Action::Answer {
                run: 7,
                id: 1,
                choice: Approval::AllowOnce,
            }
        );
        assert!(!state.asking());
        assert_eq!(
            state.answer(&yes, now + Duration::from_millis(GUARD)),
            Action::None
        );
    }
}
