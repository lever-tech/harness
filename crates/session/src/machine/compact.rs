//! A refresh begins the context again from the record.
//!
//! The log holds everything said and done, so `State::refresh` leaves the
//! context a note of where that is, the last message somebody sent and the
//! newest messages as they were: whoever goes on with the work has what it
//! was at, and reads what else it needs. No model is asked:
//! the edit that writes it is the whole of a refresh, so it costs no
//! request, waits for nothing and cannot fail.
use super::{Effect, Machine, Now, Stage, request::RequestMode};
use lh_client::record::{Edit, EditKind, Entry, Outcome, Record};
use lh_core::{
    compaction::estimate,
    conversation::Message,
    error::{Error, Fact, Result},
};

/// The most tokens of the newest messages a refresh keeps, as `estimate`
/// counts them, which is a fifth to a half more than providers do.
/// Measured over 522 refreshes: 20,000 kept no reply at all in a third of
/// the sessions' refreshes, since the last batch alone was more; past 30,000
/// more room kept hardly more.
const KEPT: u64 = 30_000;

/// What a refresh somebody asked for is followed by.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum After {
    /// Nothing: the turn it began ends.
    Finish,
    /// The turn it interrupted goes on.
    Step,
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
    pub(super) fn context_tokens(&self) -> u64 {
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
        self.takes(self.context_tokens())
    }

    /// Whether the context would still fit with `tokens` more in it.
    pub(super) fn fits_with(&self, tokens: u64) -> bool {
        self.takes(self.context_tokens().saturating_add(tokens))
    }

    /// Whether the context has work a refresh has not seen: a message
    /// newer than the notes the last refresh wrote. What a refresh kept is
    /// older than they are, and a note is no work.
    pub(super) fn has_new_work(&self) -> bool {
        let context = self.state.context();
        let begins =
            |message: &Message| matches!(message, Message::Note(_) | Message::Checkpoint(_));
        let written = context
            .iter()
            .filter(|slot| slot.source.entry > 0 && begins(&slot.message));
        let refreshed = written.map(|slot| slot.source.seq).max();

        context
            .iter()
            .filter(|slot| !matches!(*slot.message, Message::Note(_)))
            .any(|slot| refreshed.is_none_or(|seq| slot.source.seq > seq))
    }

    /// Whether the context reached the threshold with work a refresh has
    /// not seen.
    pub(super) fn should_compact(&self) -> bool {
        let threshold = self.config.compact_threshold;
        let reached = threshold.is_some_and(|threshold| self.context_tokens() >= threshold);

        reached && self.has_new_work()
    }

    /// Whether `Input::Compact` can be accepted right now (immediately or deferred).
    pub(super) fn can_compact(&self) -> bool {
        if self.state.frame().is_none() || self.interrupt == super::Interrupt::Stop {
            return false;
        }

        match &self.stage {
            // A context that ends with calls whose results are still to
            // come is not one a request could send: where nothing runs to
            // answer them the refresh is refused, and where it is staged it
            // waits for the step that does.
            Stage::Idle => self.has_new_work() && self.state.pending_calls().is_empty(),

            Stage::Request(request) => match request.call.mode {
                RequestMode::Warm => self.has_new_work(),
                RequestMode::Reply => true,
            },
            Stage::Backoff(backoff) => match backoff.call.mode {
                RequestMode::Warm => self.has_new_work(),
                RequestMode::Reply => self.has_new_work() || !self.state.queue().is_empty(),
            },
            Stage::Freeze(..) | Stage::Consult(..) | Stage::Approval(..) | Stage::Run(_) => true,
        }
    }

    /// Refreshes at once when idle or waiting to retry a reply, and
    /// otherwise at the next step boundary.
    pub(super) fn manual_compact(&mut self, now: Now) -> Result<()> {
        if !self.can_compact() {
            let error = self.refusal("NothingToCompact");
            self.effects.push(Effect::Refused(error));
            return Ok(());
        }

        match &self.stage {
            Stage::Idle => {
                self.settle_settings()?;
                self.start_turn(now)?;
                self.compact(After::Finish, now)
            }

            Stage::Backoff(backoff) if matches!(backoff.call.mode, RequestMode::Reply) => {
                self.settle_settings()?;
                self.tell()?;
                self.deliver()?;
                self.compact(After::Step, now)
            }

            _ => {
                self.pending_compact = true;
                Ok(())
            }
        }
    }

    /// The context a refresh begins. The newest messages it keeps are at
    /// most a quarter of the context as it is, so that a refresh makes room;
    /// none are kept where they would bring it to the threshold again, or
    /// past the window.
    fn refreshed(&self) -> Vec<Entry> {
        let budget = KEPT.min(self.context_tokens() / 4);
        let entries = self.state.refresh(budget);

        let tokens = self.tokens_of(&entries);
        let threshold = self.config.compact_threshold;
        let below = threshold.is_none_or(|threshold| tokens < threshold);

        match below && self.takes(tokens) {
            true => entries,
            false => self.state.refresh(0),
        }
    }

    /// The refresh somebody asked for, then what follows it.
    pub(super) fn compact(&mut self, after: After, now: Now) -> Result<()> {
        self.pending_compact = false;
        self.begin_with(self.refreshed())?;

        match after {
            After::Finish => self.finish(Outcome::Completed, None, now),
            After::Step => self.step(now),
        }
    }

    /// The refresh the threshold asks for, where it helps. One that would
    /// leave the context at the threshold still, because the message it
    /// keeps is that large, would be made again at every step: it waits
    /// until the context no longer fits, and is made once then.
    pub(super) fn compact_at_threshold(&mut self) -> Result<()> {
        let entries = self.refreshed();
        let tokens = self.tokens_of(&entries);
        let threshold = self.config.compact_threshold;
        let helps = threshold.is_none_or(|threshold| tokens < threshold);

        if self.takes(tokens) && (helps || !self.fits()) {
            self.begin_with(entries)?;
        }

        Ok(())
    }

    /// The refresh a provider asks for by refusing the context as too
    /// large, then the reply again. Where even what a refresh leaves is
    /// more than the window takes, the context stays as it is and the turn
    /// ends: nothing here can make room.
    pub(super) fn compact_on_overflow(&mut self, now: Now) -> Result<()> {
        let entries = self.refreshed();

        if !self.takes(self.tokens_of(&entries)) {
            return self.finish(Outcome::Failed, Some(paused()), now);
        }

        self.begin_with(entries)?;
        self.step(now)
    }

    /// Whether a context of `tokens` leaves the window room for a reply.
    fn takes(&self, tokens: u64) -> bool {
        self.window().is_none_or(|window| tokens < window)
    }

    fn begin_with(&mut self, entries: Vec<Entry>) -> Result<()> {
        self.append(Record::Edit(Edit {
            kind: EditKind::Compaction,
            entries,
            frame: None,
        }))
    }

    /// What a context of `entries` would count, as `context_tokens` counts
    /// one no provider has measured.
    fn tokens_of(&self, entries: &[Entry]) -> u64 {
        let overhead = self.state.frame_overhead().expect("a turn has a frame");
        let tokens = |entry: &Entry| match entry {
            Entry::Keep(source) => self.state.tokens_at(*source),
            Entry::New(message) => estimate(std::slice::from_ref(&**message)),
        };

        entries
            .iter()
            .fold(overhead, |sum, entry| sum.saturating_add(tokens(entry)))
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
