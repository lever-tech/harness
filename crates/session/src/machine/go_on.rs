//! Going on: a turn that did not end well is taken up with no new prompt.
use super::{Effect, Machine, Now, Stage, request::RequestMode};
use crate::{
    fold::Slot,
    record::{Record, Seq},
};
use lh_core::{
    conversation::Role,
    error::{Error, Result},
    model::Wire,
};

impl Machine {
    /// Asks the model again with the context as it is, as a retry would:
    /// what a failure, a stop or a restart cut short goes on, and the model
    /// reads no word it was not sent before. Calls that were killed or
    /// never ran stay as their results say: only they know what they did.
    ///
    /// A session waiting in non-`Retry-After` backoff wakes and sends its next
    /// attempt at once. Any other session at work, and a context that ends with
    /// an answer the model finished, are the sender's to hear of: nothing is
    /// written.
    pub(super) fn go_on(
        &mut self,
        client: String,
        key: u64,
        attended: bool,
        now: Now,
    ) -> Result<()> {
        if matches!(
            &self.stage,
            Stage::Backoff(backoff)
                if !backoff.retry_after && !matches!(backoff.mode, RequestMode::Warm)
        ) {
            self.attend(attended)?;
            let Stage::Backoff(mut backoff) = std::mem::replace(&mut self.stage, Stage::Idle)
            else {
                unreachable!()
            };

            if let Some(since) = backoff.offline_since.take() {
                backoff.retries.add_paused(now.at.since(since));
            }

            return self.request(backoff.mode, backoff.attempt, backoff.retries, now);
        }

        let error = match self.resumable() {
            _ if !self.is_idle() => Error::new("SessionBusy"),
            None => Error::new("NothingToContinue"),

            Some(back) => {
                self.attend(attended)?;

                if let Some(to) = back {
                    self.append(Record::Rewind { to })?;
                }

                return self.begin(now);
            }
        };

        self.effects.push(Effect::Refused { client, key, error });
        Ok(())
    }

    fn attend(&mut self, attended: bool) -> Result<()> {
        if attended && !self.grant().tree.attended {
            let mut grant = (**self.grant()).clone();

            grant.tree.attended = true;
            self.adopt(grant)?;
        }

        Ok(())
    }

    /// Whether the context waits for the model, and the record to go back
    /// to first. A prompt or a call's result waits for it. So does text a
    /// reply broke off at: most wires go on from it, and the one that would
    /// take it for words put in the model's mouth has it taken out.
    pub(super) fn resumable(&self) -> Option<Option<Seq>> {
        let frame = self.state.frame()?;
        let tail = self.state.context().last()?;

        match tail.message.role {
            Role::User | Role::Tool => Some(None),
            Role::Assistant if !self.state.broken(tail.source) => None,
            Role::Assistant if frame.wire != Wire::AnthropicMessages => Some(None),
            Role::Assistant => Some(self.before(tail)),
            Role::System => None,
        }
    }

    /// The record before the context's last message, if going back to it
    /// takes out that message and nothing else.
    fn before(&self, tail: &Slot) -> Option<Seq> {
        let to = tail.source.seq.checked_sub(1)?;
        let earlier = self.state.context_at(to)?;

        let kept = self.state.context().len() - 1;
        let same = earlier.len() == kept
            && (earlier.iter().zip(self.state.context())).all(|(a, b)| a.source == b.source);
        let waits = (earlier.last()).is_some_and(|slot| slot.message.role != Role::Assistant);

        (same && waits).then_some(to)
    }
}
