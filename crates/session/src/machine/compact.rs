//! A summary is a request stage; only its successful edit changes context.
use super::{Effect, Machine, Now, Stage};
use crate::record::{Edit, EditKind, Entry, Outcome, Record};
use lh_core::{
    compaction::{Policy, estimate, overhead},
    conversation::{Message, PROMPT_LIMIT, Prompt, Role, TEXT_LIMIT},
    error::{Error, Fact, Result},
    record::Frame,
    text,
};
use std::slice;

const INSTRUCTION: &str = concat!(
    "Summarize the conversation for continuation. Preserve the user's goal, ",
    "instructions, decisions, important facts, work completed, failures and next steps. ",
    "Be concise and concrete; do not continue the task.",
);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CompactMode {
    Auto,
    Forced,
    Manual,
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

        let additions = unmeasured.iter().fold(0_u64, |tokens, slot| {
            let message = slice::from_ref(slot.message.as_ref());
            let estimate = estimate(message);

            tokens.saturating_add(estimate)
        });

        let base = match measured {
            Some(usage) => usage.prompt_tokens,
            None => {
                let frame = self.state.frame().expect("a turn has a frame");
                let system = estimate(&[frame.system()]);

                system.saturating_add(overhead(frame))
            }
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

    /// Starts an idle, compaction-only turn. A busy or empty session echoes
    /// the sender's identity without taking a prompt or writing a record.
    pub(super) fn manual_compact(
        &mut self,
        client: String,
        key: u64,
        focus: Option<String>,
        now: Now,
    ) -> Result<()> {
        let error = if !matches!(self.stage, Stage::Idle) {
            Some(Error::new("SessionBusy"))
        } else if self.state.frame().is_none() || !self.has_new_work() {
            Some(Error::new("NothingToCompact"))
        } else {
            None
        };

        if let Some(error) = error {
            self.effects.push(Effect::Refused { client, key, error });
            return Ok(());
        }

        self.start_turn(now)?;
        self.start_compact(focus, CompactMode::Manual, now)
    }

    /// Freezes the policy and source selection, then asks for a summary.
    /// A preparation failure can fall back only to a fitting automatic reply.
    pub(super) fn start_compact(
        &mut self,
        focus: Option<String>,
        mode: CompactMode,
        now: Now,
    ) -> Result<()> {
        let prepared = self.prepare_compact(focus, mode);

        match prepared {
            Ok(compacting) => self.compacting = Some(compacting),
            Err(error) if mode == CompactMode::Manual => {
                return self.finish(Outcome::Failed, Some(error), now);
            }
            Err(_) => {
                self.summary_failed = true;

                if mode == CompactMode::Forced || !self.fits() {
                    return self.finish(Outcome::Failed, Some(paused()), now);
                }

                return self.step(now);
            }
        }

        // After a reply already overflowed the same model without output masking,
        // an unreduced summary adds the instruction and cannot fit; start reduced.
        let start_reduced = mode == CompactMode::Forced
            && self
                .compacting
                .as_ref()
                .is_some_and(|c| c.policy.summary_model.is_none() && !c.policy.mask_outputs);

        if let Err(error) = self.summary_input(start_reduced) {
            return self.compact_failed(error, now);
        }

        self.request(1, Default::default(), now)
    }

    /// Adds focus to the instruction and selects stable sources to retain.
    /// The synthetic system entry serves the policy, not the stored context.
    fn prepare_compact(&self, focus: Option<String>, mode: CompactMode) -> Result<Compacting> {
        let policy = self.config.compaction.clone();
        policy.check()?;

        let configured = self.config.compact_prompt.clone();
        let mut instruction = configured.unwrap_or_else(|| INSTRUCTION.into());
        let focus = focus.filter(|focus| !focus.trim().is_empty());

        if let Some(focus) = focus {
            instruction.push_str("\n\nAdditional focus from the user:\n");
            instruction.push_str(&focus);
        }

        if instruction.len() > PROMPT_LIMIT || instruction.trim().is_empty() {
            return Err(Error::new("SummaryPromptLimit"));
        }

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
        })
    }

    /// Builds summary input without changing context. An oversized input gets
    /// one deterministic reduction, and an unchanged reduction is never sent.
    fn summary_input(&mut self, reduced: bool) -> Result<()> {
        let window = self.window();
        // What the provider counted, not the local estimate: opaque replay
        // weighs its sealed size here but fewer tokens there, and an estimate
        // above the window must not refuse input the provider would take.
        let used = self.context_tokens();
        let compacting = self.compacting.as_mut().expect("summary stage");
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

            return self.summary_input(true);
        }

        let messages = input.into_iter().skip(1);
        compacting.messages = messages.collect();

        Ok(())
    }

    /// Tries the single overflow recovery or ends the summary unchanged.
    /// Only an unreduced automatic failure may continue with fitting context.
    pub(super) fn compact_failed(&mut self, error: Error, now: Now) -> Result<()> {
        let compacting = self.compacting.as_ref();
        let mode = compacting.map_or(CompactMode::Manual, |compact| compact.mode);
        let reduced = compacting.is_some_and(|compact| compact.reduced);

        if overflow(&error) && self.compacting.is_some() && !reduced {
            if self.summary_input(true).is_ok() {
                return self.request(1, Default::default(), now);
            }

            return self.finish(Outcome::Failed, Some(paused()), now);
        }

        self.compacting = None;
        self.summary_failed = true;

        if mode != CompactMode::Auto || reduced || !self.fits() {
            let error = if mode == CompactMode::Forced || !self.fits() {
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
    pub(super) fn summarized(&mut self, summary: Message, now: Now) -> Result<()> {
        let content_valid = summary
            .content
            .as_ref()
            .is_some_and(|content| !content.trim().is_empty() && text::valid(content, TEXT_LIMIT));
        let valid =
            summary.role == Role::Assistant && summary.tool_calls.is_empty() && content_valid;

        if !valid {
            return self.compact_failed(Error::new("InvalidSummary"), now);
        }

        let compacting = self.compacting.take().expect("summary stage");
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

        if compacting.mode == CompactMode::Manual {
            self.finish(Outcome::Completed, None, now)
        } else {
            self.step(now)
        }
    }
}

/// Tells the caller how to make progress without sending oversized context.
pub(super) fn paused() -> Error {
    let reason = "context does not fit; reduce the input, edit the context, or select a larger-window profile before continuing";
    let error = Error::new("ContextTooLarge");

    error.with(Fact::Reason(reason.into()))
}

/// Recognizes explicit context errors and provider explanations of overflow.
pub(super) fn overflow(error: &Error) -> bool {
    if matches!(error.name(), "ContextTooLarge" | "ContextLengthExceeded") {
        return true;
    }

    error.facts().iter().any(|fact| {
        let reason = match fact {
            Fact::Reason(reason) | Fact::Detail(_, reason) => reason.to_ascii_lowercase(),
            _ => return false,
        };
        let words = ["length", "window", "exceed", "too long"];

        reason.contains("context") && words.iter().any(|word| reason.contains(word))
    })
}
