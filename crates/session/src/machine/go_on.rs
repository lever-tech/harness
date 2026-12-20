//! Going on: a turn that did not end well is taken up with no new prompt.
use super::{Effect, Machine, Now, Stage};
use lh_core::{
    conversation::Role,
    error::{Error, Result},
};

impl Machine {
    /// Asks the model again with the context as it is, as a retry would:
    /// what a failure, a stop or a restart cut short goes on from the reply it
    /// kept, and the note the request adds says so. Calls that were killed or
    /// never ran stay as their results say: only they know what they did.
    ///
    /// A session waiting in non-`Retry-After` backoff wakes and sends its next
    /// attempt at once. Any other session at work, and a context that ends with
    /// an answer the model finished, are the sender's to hear of: nothing is
    /// written.
    pub(super) fn go_on(&mut self, attended: bool, now: Now) -> Result<()> {
        if matches!(
            &self.stage,
            Stage::Backoff(backoff) if !backoff.retry_after
        ) {
            self.attend(attended)?;
            let Stage::Backoff(backoff) = std::mem::replace(&mut self.stage, Stage::Idle) else {
                unreachable!()
            };

            return self.retry(backoff.resume(now), now);
        }

        let error = match self.resumable() {
            _ if !self.is_idle() => Error::new("SessionBusy"),
            false => Error::new("NothingToContinue"),

            true => {
                self.attend(attended)?;

                return self.begin(now);
            }
        };

        self.effects.push(Effect::Refused(error));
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

    /// Whether the context goes on: a prompt, a call's result, a reply that
    /// stopped before it was complete, or a reply whose calls have results
    /// still to come. The request that follows a reply adds the note that
    /// goes on from it, so nothing is rewound; the calls a rewind left
    /// unanswered run again, and the request reads what they said.
    pub(super) fn resumable(&self) -> bool {
        if self.state.frame().is_none() {
            return false;
        }
        let Some(tail) = self.state.context().last() else {
            return false;
        };

        // A note a refresh wrote ends a context that goes on only where
        // the refresh kept the message the work is for.
        let written = tail.source.entry > 0;
        let kept = || self.state.context().iter().any(|slot| slot.message.typed());

        match tail.message.role() {
            Role::User => !written || kept(),
            Role::Tool => true,
            Role::Assistant => {
                self.state.broken(tail.source) || !self.state.pending_calls().is_empty()
            }
            Role::System => false,
        }
    }
}
