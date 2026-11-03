//! Exact authority questions, answered only after a flushed presentation,
//! with one notification per wait, which the core writes. These bridges give
//! it this view's width and clock.
use super::*;

impl State {
    /// Exercise the same checked presentation as the runtime, without I/O.
    #[cfg(test)]
    pub(crate) fn ask(
        &mut self,
        request: &lh_engine::tools::Request,
        child: Option<&str>,
        why: &str,
        now: Instant,
    ) {
        let id = self
            .view
            .core
            .asking
            .back()
            .map_or(0, |ask| ask.question.id + 1);
        self.ask_display(
            lh_runtime::question(id, 0, request, child.map(str::to_owned), why.into()),
            now,
        );
    }
    /// Show the checked presentation and retain its exact authority target.
    /// Closing this view cannot approve or cancel that question.
    pub(crate) fn ask_display(&mut self, question: lh_core::authority::Question, now: Instant) {
        let moment = self.clock.moment_at(now);
        self.view
            .core
            .ask_display(&self.view.local, question, moment)
    }
    /// Present the next question after any blocking answer call returns.
    pub(crate) fn show(&mut self, now: Instant) {
        let moment = self.clock.moment_at(now);
        self.view.core.show(&self.view.local, moment)
    }
    /// An answer in another view resolves this exact call. Keep unrelated
    /// descendant questions and redraw the next one without treating any
    /// buffered key as its answer.
    pub(crate) fn resolved(&mut self, run: u64, id: u64, now: Instant) {
        let moment = self.clock.moment_at(now);
        self.view.core.resolved(&self.view.local, run, id, moment)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ask_helper_allocates_ids_in_one_run_and_resolves_only_exact_targets() {
        let clock = Clock::test(None);
        let now = clock.now();
        let mut state = State::new(Meta::default(), Host::default(), clock);
        let request = lh_engine::tools::Request::Shell(lh_core::tool::ShellCall {
            tool_call_id: "call".into(),
            command: "true".into(),
            environment: vec!["/bin/sh".into(), "-c".into()].try_into().unwrap(),
            timeout: 1,
            input: None,
            output: None,
            view: false,
        });
        let targets = |state: &State| {
            state
                .asking
                .iter()
                .map(|ask| (ask.question.id, ask.question.run))
                .collect::<Vec<_>>()
        };
        state.ask(&request, None, "ask", now);
        state.ask(&request, Some("child"), "ask", now);
        assert_eq!(targets(&state), [(0, 0), (1, 0)]);
        // Matching ids in another run cannot resolve either question.
        for id in [0, 1] {
            state.resolved(1, id, now);
            assert_eq!(targets(&state), [(0, 0), (1, 0)]);
        }
        state.resolved(0, 0, now);
        assert_eq!(targets(&state), [(1, 0)]);
        assert_eq!(
            state.asking.front().unwrap().question.child.as_deref(),
            Some("child")
        );
        // A repeated resolution cannot consume the successor.
        state.resolved(0, 0, now);
        assert_eq!(targets(&state), [(1, 0)]);
        state.resolved(0, 1, now);
        assert!(!state.asking());
    }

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
        state.frame(80, 24);
        let presentation = state.view.presentation();
        assert!(
            presentation.is_some(),
            "the native frame captured the question"
        );
        state.view.presented(presentation);
        let choice = Approval::AllowOnce;
        assert_eq!(
            state.answer(&yes, now),
            Action::Answer {
                run: 7,
                id: 1,
                choice
            }
        );
        assert!(state.asking());
        state.resolved(7, 1, now);
        assert!(!state.asking());
        assert_eq!(state.answer(&yes, now), Action::None);
    }
}
