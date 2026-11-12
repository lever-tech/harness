//! A summary is a request stage; only its successful edit changes context.
use super::{Effect, Machine, Now, Stage};
use crate::record::{Edit, EditKind, Entry, Outcome, Record};
use lh_core::{
    compaction::{Policy, estimate, overhead},
    conversation::{Message, PROMPT_LIMIT, Prompt, Role, TEXT_LIMIT},
    error::{Error, Fact, Result},
    record::Frame,
};

const INSTRUCTION: &str = "Summarize the conversation for continuation. Preserve the user's goal, instructions, decisions, important facts, work completed, failures and next steps. Be concise and concrete; do not continue the task.";

pub(super) struct Compacting {
    policy: Policy,
    original: Vec<Message>,
    kept: Vec<Entry>,
    prompt: Message,
    pub(super) frame: Frame,
    pub(super) messages: Vec<Message>,
    manual: bool,
    reduced: bool,
}

impl Machine {
    fn context_tokens(&self) -> u64 {
        let measured = self.state.measured();
        let start = measured.map_or(0, |_| self.state.measured_len());
        let additions = self.state.context()[start..]
            .iter()
            .fold(0_u64, |tokens, slot| {
                tokens.saturating_add(estimate(std::slice::from_ref(slot.message.as_ref())))
            });
        let base = measured.map_or_else(
            || {
                let frame = self.state.frame().expect("a turn has a frame");
                estimate(&[frame.system()]).saturating_add(overhead(frame))
            },
            |usage| usage.prompt_tokens,
        );
        base.saturating_add(additions)
    }

    fn window(&self) -> Option<u64> {
        self.config.context_tokens.map(|tokens| {
            tokens.saturating_sub(
                self.state
                    .frame()
                    .and_then(|frame| frame.max_tokens)
                    .map_or(0, u64::from),
            )
        })
    }

    pub(super) fn fits(&self) -> bool {
        self.window()
            .is_none_or(|window| self.context_tokens() < window)
    }

    fn fresh(&self) -> bool {
        let context = self.state.context();
        let checkpoint = context
            .iter()
            .filter(|slot| slot.message.prompt == Some(Prompt::Checkpoint))
            .map(|slot| slot.source.seq)
            .max();
        context
            .iter()
            .any(|slot| checkpoint.is_none_or(|seq| slot.source.seq > seq))
    }

    pub(super) fn should_compact(&self) -> bool {
        !self.summary_failed
            && self.fresh()
            && self
                .config
                .compact_threshold
                .is_some_and(|threshold| self.context_tokens() >= threshold)
    }

    pub(super) fn manual_compact(
        &mut self,
        client: String,
        key: u64,
        focus: Option<String>,
        now: Now,
    ) -> Result<()> {
        let error = if !matches!(self.stage, Stage::Idle) {
            Some(Error::new("SessionBusy"))
        } else if self.state.frame().is_none() || !self.fresh() {
            Some(Error::new("NothingToCompact"))
        } else {
            None
        };
        if let Some(error) = error {
            self.effects.push(Effect::Refused { client, key, error });
            return Ok(());
        }
        self.start_turn(now)?;
        self.start_compact(focus, true, now)
    }

    pub(super) fn start_compact(
        &mut self,
        focus: Option<String>,
        manual: bool,
        now: Now,
    ) -> Result<()> {
        let prepared = self.prepare_compact(focus, manual);
        match prepared {
            Ok(compacting) => self.compacting = Some(compacting),
            Err(error) if manual => return self.finish(Outcome::Failed, Some(error), now),
            Err(_) => {
                self.summary_failed = true;
                if !self.fits() {
                    return self.finish(Outcome::Failed, Some(paused()), now);
                }
                return self.step(now);
            }
        }
        if let Err(error) = self.summary_input(false) {
            return self.compact_failed(error, now);
        }
        self.request(1, Default::default(), now)
    }

    fn prepare_compact(&self, focus: Option<String>, manual: bool) -> Result<Compacting> {
        let policy = self.config.compaction.clone();
        policy.check()?;
        let mut instruction = self
            .config
            .compact_prompt
            .clone()
            .unwrap_or_else(|| INSTRUCTION.into());
        if let Some(focus) = focus.filter(|focus| !focus.trim().is_empty()) {
            instruction.push_str("\n\nAdditional focus from the user:\n");
            instruction.push_str(&focus);
        }
        if instruction.len() > PROMPT_LIMIT || instruction.trim().is_empty() {
            return Err(Error::new("SummaryPromptLimit"));
        }
        let mut frame = self.state.frame().expect("a turn has a frame").clone();
        let mut original = vec![frame.system()];
        original.extend(
            self.state
                .context()
                .iter()
                .map(|slot| (*slot.message).clone()),
        );
        let kept = policy
            .kept(&original)?
            .into_iter()
            .map(|index| Entry::Keep(self.state.context()[index - 1].source))
            .collect();
        if let Some(model) = &policy.summary_model {
            frame.model.clone_from(model);
        }
        Ok(Compacting {
            policy,
            original,
            kept,
            prompt: Message::text(Role::User, instruction),
            frame,
            messages: Vec::new(),
            manual,
            reduced: false,
        })
    }

    fn summary_input(&mut self, reduced: bool) -> Result<()> {
        let window = self.window();
        let compacting = self.compacting.as_mut().expect("summary stage");
        compacting.reduced = reduced;
        let mut input = compacting.policy.input(&compacting.original, reduced)?;
        if reduced && input == compacting.policy.input(&compacting.original, false)? {
            return Err(paused());
        }
        input.push(compacting.prompt.clone());
        let tokens = estimate(&input).saturating_add(overhead(&compacting.frame));
        if window.is_some_and(|window| tokens >= window) {
            if reduced {
                return Err(paused());
            }
            return self.summary_input(true);
        }
        compacting.messages = input.into_iter().skip(1).collect();
        Ok(())
    }

    pub(super) fn compact_failed(&mut self, error: Error, now: Now) -> Result<()> {
        let manual = self
            .compacting
            .as_ref()
            .is_none_or(|compact| compact.manual);
        let reduced = self
            .compacting
            .as_ref()
            .is_some_and(|compact| compact.reduced);
        if overflow(&error) && self.compacting.is_some() && !reduced {
            if self.summary_input(true).is_ok() {
                return self.request(1, Default::default(), now);
            }
            return self.finish(Outcome::Failed, Some(paused()), now);
        }
        self.compacting = None;
        self.summary_failed = true;
        if manual || reduced || !self.fits() {
            let error = if !self.fits() { paused() } else { error };
            return self.finish(Outcome::Failed, Some(error), now);
        }
        self.step(now)
    }

    pub(super) fn summarized(&mut self, summary: Message, now: Now) -> Result<()> {
        let valid = summary.role == Role::Assistant
            && summary.tool_calls.is_empty()
            && summary.content.as_ref().is_some_and(|content| {
                !content.trim().is_empty() && lh_core::text::valid(content, TEXT_LIMIT)
            });
        if !valid {
            return self.compact_failed(Error::new("InvalidSummary"), now);
        }
        let compacting = self.compacting.take().expect("summary stage");
        let mut checkpoint = Message::text(Role::Assistant, summary.content.unwrap());
        checkpoint.prompt = Some(Prompt::Checkpoint);
        let mut entries = vec![Entry::New(Box::new(checkpoint))];
        entries.extend(compacting.kept);
        self.append(Record::Edit(Edit {
            kind: EditKind::Compaction,
            entries,
            frame: None,
        }))?;
        if compacting.manual {
            self.finish(Outcome::Completed, None, now)
        } else {
            self.step(now)
        }
    }
}

pub(super) fn paused() -> Error {
    Error::new("ContextTooLarge").with(Fact::Reason(
        "context does not fit; reduce the input, edit the context, or select a larger-window profile before continuing".into(),
    ))
}

fn overflow(error: &Error) -> bool {
    matches!(error.name(), "ContextTooLarge" | "ContextLengthExceeded")
        || error.facts().iter().any(|fact| {
            let reason = match fact {
                Fact::Reason(reason) | Fact::Detail(_, reason) => reason.to_ascii_lowercase(),
                _ => return false,
            };
            reason.contains("context")
                && ["length", "window", "exceed", "too long"]
                    .iter()
                    .any(|word| reason.contains(word))
        })
}
