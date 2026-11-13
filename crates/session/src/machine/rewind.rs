//! Going back: the context becomes what it was at an earlier record.
use super::{Effect, Machine, Stage};
use crate::record::{Record, Seq};
use lh_core::error::{Error, Result};

impl Machine {
    /// Restores the context as it was after record `to`. No request can
    /// send a context from inside a batch of calls, so a point there means
    /// the start of its batch. The log keeps everything: a later rewind
    /// can go forward again.
    ///
    /// A session at work, a point the log does not hold and a point whose
    /// context is the one in force are the sender's to hear of: nothing is
    /// written.
    pub(super) fn rewind(&mut self, client: String, key: u64, to: Seq) -> Result<()> {
        let error = match self.rewind_point(to) {
            _ if !matches!(self.stage, Stage::Idle) => Error::new("SessionBusy"),
            None => Error::new("NothingToRewind"),

            Some(to) => {
                self.append(Record::Rewind { to })?;
                self.effects.push(Effect::Sync);
                return Ok(());
            }
        };

        self.effects.push(Effect::Refused { client, key, error });
        Ok(())
    }

    /// The last record at or before `to` whose context a request could
    /// send, unless that context is the one in force.
    fn rewind_point(&self, to: Seq) -> Option<Seq> {
        if to >= self.state.next() {
            return None;
        }

        let (to, slots) = (0..=to)
            .rev()
            .find_map(|to| Some((to, self.state.context_at(to)?)))?;

        let sources = |slots: &[crate::fold::Slot]| -> Vec<_> {
            slots.iter().map(|slot| slot.source).collect()
        };

        (sources(&slots) != sources(self.state.context())).then_some(to)
    }
}
