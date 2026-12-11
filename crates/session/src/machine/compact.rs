//! A summary is a request stage; only its successful edit changes context.
use super::{Effect, Machine, Now, Stage, request::RequestMode};
use crate::record::{Edit, EditKind, Entry, Outcome, Record};
use lh_core::{
    compaction::{Policy, estimate},
    conversation::{Message, PROMPT_LIMIT, Prompt, Role, TEXT_LIMIT},
    error::{Error, Fact, Result},
    record::Frame,
    text,
};

const INSTRUCTION: &str = concat!(
    "Summarize the conversation for continuation. Preserve the user's goal, ",
    "instructions, decisions, important facts, work completed, failures and next steps. ",
    "Mark which next steps the user asked for and which were only your own ideas. ",
    "Be concise and concrete; do not continue the task.",
);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AfterCompact {
    Finish,
    Step,
    Rest,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CompactMode {
    Auto,
    Forced,
    Manual(AfterCompact),
}

pub(super) struct Compacting {
    policy: Policy,
    original: Vec<Message>,
    kept: Vec<Entry>,
    prompt: Message,
    pub(super) frame: Frame,
    pub(super) messages: Vec<Message>,
    mode: CompactMode,
    reduced: bool,
    retried_invalid: bool,
}

impl Machine {
    /// The same numerator the automatic compaction check uses. A draft
    /// without a frame, or a profile without a threshold, has no gauge.
    pub fn compaction_context(&self) -> Option<u64> {
        self.config.compact_threshold?;
        self.state.frame()?;

        Some(self.context_tokens())
    }

    /// Counts the measured input plus local additions, or estimates the whole
    /// projection when no provider has measured it yet.
    fn context_tokens(&self) -> u64 {
        let measured = self.state.measured();
        let start = measured.map_or(0, |_| self.state.measured_len());
        let unmeasured = &self.state.context()[start..];

        let additions = unmeasured
            .iter()
            .fold(0_u64, |tokens, slot| tokens.saturating_add(slot.tokens));

        let base = match measured {
            Some(usage) => usage.prompt_tokens,
            None => self.state.frame_overhead().expect("a turn has a frame"),
        };

        base.saturating_add(additions)
    }

    /// Leaves room in the model window for the output reserved by the frame.
    fn window(&self) -> Option<u64> {
        self.config.context_tokens.map(|tokens| {
            let reservation = self.state.frame().and_then(|frame| frame.max_tokens);
            let output = reservation.map_or(0, u64::from);

            tokens.saturating_sub(output)
        })
    }

    /// Prevents a reply request from sending a projection known to be too large.
    pub(super) fn fits(&self) -> bool {
        let window = self.window();

        window.is_none_or(|window| self.context_tokens() < window)
    }

    /// Whether the context would still fit with `tokens` more in it.
    pub(super) fn fits_with(&self, tokens: u64) -> bool {
        let window = self.window();
        let total = self.context_tokens().saturating_add(tokens);

        window.is_none_or(|window| total < window)
    }

    /// New work has a source after the latest checkpoint. A retained tail
    /// predates that checkpoint and must not trigger summaries of itself;
    /// nor is a note work.
    pub(super) fn has_new_work(&self) -> bool {
        let context = self.state.context();
        let checkpoints = context
            .iter()
            .filter(|slot| slot.message.prompt == Some(Prompt::Checkpoint));
        let sources = checkpoints.map(|slot| slot.source.seq);
        let checkpoint = sources.max();

        context
            .iter()
            .filter(|slot| slot.message.prompt != Some(Prompt::Note))
            .any(|slot| checkpoint.is_none_or(|seq| slot.source.seq > seq))
    }

    /// Triggers at a step boundary, at most until a summary fails this turn.
    pub(super) fn should_compact(&self) -> bool {
        if self.summary_failed || !self.has_new_work() {
            return false;
        }

        let threshold = self.config.compact_threshold;

        threshold.is_some_and(|threshold| self.context_tokens() >= threshold)
    }

    /// Whether `Input::Compact` can be accepted right now (immediately or deferred).
    pub(super) fn can_compact(&self) -> bool {
        if self.state.frame().is_none() || self.interrupt == super::Interrupt::Stop {
            return false;
        }

        match &self.stage {
            // A summary is made of a context a provider could take, and one
            // that ends with calls whose results are still to come is not one:
            // where nothing runs to answer them, the compaction is refused, and
            // where it is staged it waits for the step that does.
            Stage::Idle | Stage::Rest(_) => self.has_new_work() && self.all_calls_answered(),

            Stage::Request(request) => match request.call.mode {
                RequestMode::Summary(_) => false,
                RequestMode::Warm => self.has_new_work(),
                RequestMode::Reply => true,
            },
            Stage::Backoff(backoff) => match backoff.call.mode {
                RequestMode::Summary(_) => false,
                RequestMode::Warm => self.has_new_work(),
                RequestMode::Reply => self.has_new_work() || !self.state.queue().is_empty(),
            },
            Stage::Freeze(_) | Stage::Consult(_) | Stage::Approval(_) | Stage::Run(_) => true,
        }
    }

    /// Whether every call the context ends with has a result: a summary made
    /// of a batch of calls needs them all.
    fn all_calls_answered(&self) -> bool {
        self.state.pending_calls().is_empty()
    }

    /// Validates `configured` + `focus` and builds the summary instruction within `PROMPT_LIMIT`.
    pub(super) fn check_compact_instruction(
        configured: Option<&str>,
        focus: Option<&str>,
    ) -> Result<String> {
        let mut instruction = configured.unwrap_or(INSTRUCTION).to_owned();
        let focus = focus.filter(|focus| !focus.trim().is_empty());

        if let Some(focus) = focus {
            instruction.push_str("\n\nAdditional focus from the user:\n");
            instruction.push_str(focus);
        }

        if instruction.len() > PROMPT_LIMIT || instruction.trim().is_empty() {
            return Err(Error::new("SummaryPromptLimit"));
        }

        Ok(instruction)
    }

    /// Validates `focus` against the effective `compact_prompt` (including any
    /// staged profile switch) and builds the summary instruction.
    fn compact_instruction(&self, focus: Option<&str>) -> Result<String> {
        let config = self.pending_settings.config().unwrap_or(&self.config);

        Self::check_compact_instruction(config.compact_prompt.as_deref(), focus)
    }

    /// Starts compaction immediately when idle, resting, or waiting to retry a
    /// reply, and otherwise stages it for the next step boundary.
    pub(super) fn manual_compact(&mut self, focus: Option<String>, now: Now) -> Result<()> {
        if !self.can_compact() {
            let error = self.refusal("NothingToCompact");
            self.effects.push(Effect::Refused(error));
            return Ok(());
        }

        let focus = focus.filter(|focus| !focus.trim().is_empty());
        if let Err(error) = self.compact_instruction(focus.as_deref()) {
            self.effects.push(Effect::Refused(error));
            return Ok(());
        }

        match &self.stage {
            Stage::Idle => {
                self.settle_settings()?;
                self.start_turn(now)?;
                self.start_compact(focus, CompactMode::Manual(AfterCompact::Finish), now)
            }

            Stage::Rest(_) => {
                self.settle_settings()?;
                self.start_compact(focus, CompactMode::Manual(AfterCompact::Rest), now)
            }

            Stage::Backoff(backoff) if matches!(backoff.call.mode, RequestMode::Reply) => {
                self.settle_settings()?;
                self.tell()?;
                self.deliver()?;
                self.start_compact(focus, CompactMode::Manual(AfterCompact::Step), now)
            }

            _ => {
                self.pending_compact = Some(focus);
                Ok(())
            }
        }
    }

    /// Freezes the policy and source selection, then asks for a summary.
    /// A preparation failure can fall back only to a fitting automatic reply.
    pub(super) fn start_compact(
        &mut self,
        focus: Option<String>,
        mode: CompactMode,
        now: Now,
    ) -> Result<()> {
        self.pending_compact = None;

        let mut compacting = match self.prepare_compact(focus, mode) {
            Ok(compacting) => Box::new(compacting),
            Err(error) if matches!(mode, CompactMode::Manual(_)) => {
                return self.finish(Outcome::Failed, Some(error), now);
            }
            Err(_) => {
                self.summary_failed = true;

                if mode == CompactMode::Forced || !self.fits() {
                    return self.finish(Outcome::Failed, Some(paused()), now);
                }

                return self.step(now);
            }
        };

        // After a reply already overflowed the same model without output masking,
        // an unreduced summary adds the instruction and cannot fit; start reduced.
        let start_reduced = mode == CompactMode::Forced
            && compacting.policy.summary_model.is_none()
            && !compacting.policy.mask_outputs;

        if let Err(error) = self.summary_input(&mut compacting, start_reduced) {
            return self.compact_failed(compacting, error, now);
        }

        self.request(RequestMode::Summary(compacting).into(), now)
    }

    /// Adds focus to the instruction and selects stable sources to retain.
    /// The synthetic system entry serves the policy, not the stored context.
    fn prepare_compact(&self, focus: Option<String>, mode: CompactMode) -> Result<Compacting> {
        let policy = self.config.compaction.clone();
        policy.check()?;

        let instruction = Self::check_compact_instruction(
            self.config.compact_prompt.as_deref(),
            focus.as_deref(),
        )?;

        let current = self.state.frame().expect("a turn has a frame");
        let mut frame = current.clone();
        let mut original = vec![frame.system()];
        let context = self.state.context();
        let messages = context.iter().map(|slot| (*slot.message).clone());
        original.extend(messages);

        let selected = policy.kept(&original)?;
        let entries = selected.into_iter().filter_map(|index| {
            index
                .checked_sub(1)
                .and_then(|at| context.get(at))
                .map(|slot| Entry::Keep(slot.source))
        });
        let kept = entries.collect();

        if let Some(model) = &policy.summary_model {
            frame.model.clone_from(model);
        }

        let prompt = Message::text(Role::User, instruction);

        Ok(Compacting {
            policy,
            original,
            kept,
            prompt,
            frame,
            messages: Vec::new(),
            mode,
            reduced: false,
            retried_invalid: false,
        })
    }

    /// Builds summary input without changing context. An oversized input gets
    /// one deterministic reduction, and an unchanged reduction is never sent.
    fn summary_input(&self, compacting: &mut Compacting, reduced: bool) -> Result<()> {
        let window = self.window();
        // What the provider counted, not the local estimate: opaque replay
        // weighs its sealed size here but fewer tokens there, and an estimate
        // above the window must not refuse input the provider would take.
        let used = self.context_tokens();
        compacting.reduced = reduced;

        let mut input = compacting.policy.input(&compacting.original, reduced)?;

        if reduced {
            let original = compacting.policy.input(&compacting.original, false)?;

            if input == original {
                return Err(paused());
            }
        }

        // The estimate only says what share of the counted context remains.
        let whole = estimate(&compacting.original).max(1);
        input.push(compacting.prompt.clone());
        let kept = estimate(&input);
        let tokens = used.saturating_mul(kept).div_ceil(whole);

        if window.is_some_and(|window| tokens >= window) {
            if reduced {
                return Err(paused());
            }

            return self.summary_input(compacting, true);
        }

        let messages = input.into_iter().skip(1);
        compacting.messages = messages.collect();

        Ok(())
    }

    /// Tries the single overflow recovery or ends the summary unchanged.
    /// Only an unreduced automatic failure may continue with fitting context.
    pub(super) fn compact_failed(
        &mut self,
        mut compacting: Box<Compacting>,
        error: Error,
        now: Now,
    ) -> Result<()> {
        if overflow(&error) && !compacting.reduced {
            if self.summary_input(&mut compacting, true).is_ok() {
                return self.request(RequestMode::Summary(compacting).into(), now);
            }

            return self.finish(Outcome::Failed, Some(paused()), now);
        }

        self.summary_failed = true;

        if compacting.mode != CompactMode::Auto || compacting.reduced || !self.fits() {
            let error = if compacting.mode == CompactMode::Forced || !self.fits() {
                paused()
            } else {
                error
            };

            return self.finish(Outcome::Failed, Some(error), now);
        }

        self.step(now)
    }

    /// Writes one checkpoint edit after a valid summary, discarding its
    /// reasoning and provider state, then completes or continues the turn.
    /// The context it begins says what the session works with as a
    /// conversation's first does, before its first prompt: of all that
    /// what it keeps does not say.
    pub(super) fn summarized(
        &mut self,
        mut compacting: Box<Compacting>,
        summary: Message,
        now: Now,
    ) -> Result<()> {
        let content_valid = summary
            .content
            .as_ref()
            .is_some_and(|content| !content.trim().is_empty() && text::valid(content, TEXT_LIMIT));
        let valid =
            summary.role == Role::Assistant && summary.tool_calls.is_empty() && content_valid;

        if !valid {
            if !compacting.retried_invalid {
                compacting.retried_invalid = true;
                return self.request(RequestMode::Summary(compacting).into(), now);
            }
            return self.compact_failed(compacting, Error::new("InvalidSummary"), now);
        }
        let mut checkpoint = Message::text(Role::Assistant, summary.content.unwrap());
        checkpoint.prompt = Some(Prompt::Checkpoint);

        let kept = compacting.kept.iter().filter_map(|entry| match entry {
            Entry::Keep(source) => Some(*source),
            Entry::New(_) => None,
        });
        let note = self.state.note_in(kept).map(Message::note);

        let mut entries = vec![Entry::New(Box::new(checkpoint))];
        entries.extend(note.map(|note| Entry::New(Box::new(note))));
        entries.extend(compacting.kept);

        let edit = Edit {
            kind: EditKind::Compaction,
            entries,
            frame: None,
        };
        self.append(Record::Edit(edit))?;

        match compacting.mode {
            CompactMode::Manual(AfterCompact::Finish) => self.finish(Outcome::Completed, None, now),
            CompactMode::Manual(AfterCompact::Rest) => {
                if !self.state.queue().is_empty() {
                    self.step(now)
                } else {
                    self.rest(now)
                }
            }
            CompactMode::Auto | CompactMode::Forced | CompactMode::Manual(AfterCompact::Step) => {
                self.step(now)
            }
        }
    }
}

/// Tells the caller how to make progress without sending oversized context.
pub(super) fn paused() -> Error {
    let reason = "context does not fit; reduce the input, edit the context, or select a larger-window profile before continuing";
    let error = Error::new(Error::CONTEXT_TOO_LARGE);

    error.with(Fact::Reason(reason.into()))
}

/// Recognizes explicit context errors and provider explanations of overflow.
pub(super) fn overflow(error: &Error) -> bool {
    if matches!(
        error.name(),
        Error::CONTEXT_TOO_LARGE | "ContextLengthExceeded"
    ) {
        return true;
    }

    error.facts().iter().any(|fact| match fact {
        Fact::Provider(provider) => provider.is_overflow(),
        Fact::Reason(reason) | Fact::Detail(_, reason) => {
            let reason = reason.to_ascii_lowercase();
            let words = ["length", "window", "exceed", "too long"];

            reason.contains("context") && words.iter().any(|word| reason.contains(word))
        }
        _ => false,
    })
}
