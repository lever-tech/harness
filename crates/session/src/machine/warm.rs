//! A warm request: the prefix the next turn would send, asked for the least
//! answer a provider takes, so that the provider keeps it.
//!
//! It is no turn. The conversation is not touched: no prompt enters it and
//! no reply does, and no `started` or `done` record is written. What the
//! provider metered is one `attempt` record, cost and usage as everywhere.
use super::{
    Effect, Interrupt, Machine, Now, Stage,
    compact::{AfterCompact, CompactMode},
    request::RequestMode,
};
use crate::record::Record;
use lh_core::{
    error::{Error, Result},
    model::Wire,
    record::Frame,
    status::Ledger,
};

impl Machine {
    /// Whether the session holds a prefix worth sending: a frame, and the
    /// conversation a turn has written so far. A context that ends with calls
    /// whose results are still to come is no prefix a provider takes: the turn
    /// goes on with them first.
    pub(super) fn warmable(&self) -> bool {
        self.state.frame().is_some()
            && !self.state.context().is_empty()
            && self.state.pending_calls().is_empty()
    }

    /// Sends the present prefix for the least answer a provider takes, in
    /// an idle session with something to send. Any other session is
    /// refused and left as it was: one at work has a request of its own
    /// out, and one whose conversation has not begun has no prefix to keep.
    pub(super) fn manual_warm(&mut self, now: Now) -> Result<()> {
        let error = if !self.is_idle() {
            Some(Error::new("SessionBusy"))
        } else if !self.warmable() {
            Some(self.refusal("NothingToWarm"))
        } else {
            None
        };

        if let Some(error) = error {
            self.effects.push(Effect::Refused(error));
            return Ok(());
        }

        // The session is at the provider, though no turn opened: the phase
        // says so to every view, and keeps it from being put away while the
        // prefix is on its way.
        let turn = self.state.turns();
        self.ledger = Some(Ledger::new(turn, now.at, now.wall.millis()));

        self.request(RequestMode::Warm.into(), now)
    }

    /// Ends the warm request: the exchange is in the log, the session is
    /// idle again, and whoever asked hears how it went. A prompt that came
    /// while the prefix went takes its turn now, unless the user stopped it.
    pub(super) fn warmed(&mut self, error: Option<Error>, now: Now) -> Result<()> {
        let steering = self.interrupt == Interrupt::Steer;
        let cancelled = error
            .as_ref()
            .is_some_and(|error| error.name() == Error::CANCELLED);

        let pending_compact = self.pending_compact.take();

        self.ledger = None;
        self.stage = Stage::Idle;
        self.interrupt = Interrupt::None;
        self.settle_settings()?;
        if let Some(error) = error {
            self.effects.push(Effect::Refused(error));
        }

        let waiting: Vec<u64> = self.state.queue().iter().map(|input| input.id).collect();
        if !waiting.is_empty() {
            if cancelled && !steering {
                return self.append(Record::Withdrawn { inputs: waiting });
            }

            self.pending_compact = pending_compact;
            return self.begin(now);
        }

        if (!cancelled || steering)
            && let Some(focus) = pending_compact
            && self.state.frame().is_some()
            && self.has_new_work()
        {
            self.start_turn(now)?;
            return self.start_compact(focus, CompactMode::Manual(AfterCompact::Finish), now);
        }

        Ok(())
    }
}

/// The session's frame adjusted to ask for the least answer its wire takes.
pub(super) fn frame(current: &Frame) -> Frame {
    let mut warm = current.clone();
    warm.max_tokens = Some(least(warm.wire));
    warm
}

/// The least answer a wire takes: a reply cut off at once is all a warm
/// reads of it. Responses takes no fewer than sixteen, and Claude takes zero
/// only of a request that does not stream, which no request of ours is: there
/// a warm spends the one token rather than carry a second reply path.
fn least(wire: Wire) -> u32 {
    match wire {
        Wire::ChatCompletions | Wire::AnthropicMessages | Wire::GeminiInteractions => 1,
        Wire::OpenaiResponses => 16,
    }
}

/// Whether the provider cut the reply at the budget, which is what a warm
/// asked for: the prompt reached it, and is kept.
pub(super) fn cut(error: &Error) -> bool {
    error.name() == "IncompleteResponse"
}
