//! Going back: the context becomes what it was at an earlier record.
use super::{Effect, Machine};
use crate::record::{Record, Seq};
use lh_core::error::{Error, Result};

impl Machine {
    /// Restores the context as it was after record `to`: everything up to
    /// `to` is kept. No request can send a context from inside a batch of
    /// calls, so a batch `to` is in is kept whole. The log keeps
    /// everything: a later rewind can go forward again.
    ///
    /// A session at work, a point the log does not hold and a point whose
    /// context is the one in force are the sender's to hear of: nothing is
    /// written.
    pub(super) fn rewind(&mut self, to: Seq) -> Result<()> {
        let error = match self.rewind_point(to) {
            _ if !self.is_idle() => Error::new("SessionBusy"),
            None => Error::new("NothingToRewind"),

            Some(to) => {
                self.append(Record::Rewind { to })?;
                self.effects.push(Effect::Sync);
                return Ok(());
            }
        };

        self.effects.push(Effect::Refused(error));
        Ok(())
    }

    /// The first record from `to` on whose context a request could send,
    /// unless that context is the one in force.
    fn rewind_point(&self, to: Seq) -> Option<Seq> {
        let (to, slots) =
            (to..self.state.next()).find_map(|to| Some((to, self.state.context_at(to)?)))?;

        let sources = |slots: &[crate::fold::Slot]| -> Vec<_> {
            slots.iter().map(|slot| slot.source).collect()
        };

        (sources(&slots) != sources(self.state.context())).then_some(to)
    }

    /// Replaces the active context with manually edited entries, refusing if
    /// a turn is running or if new records landed since `base_seq`.
    pub(super) fn edit(&mut self, base_seq: Seq, entries: Vec<crate::record::Entry>) -> Result<()> {
        if !self.is_idle() {
            self.effects
                .push(Effect::Refused(Error::new("SessionBusy")));
            return Ok(());
        }
        if self.state.next() != base_seq {
            self.effects
                .push(Effect::Refused(Error::new("SessionChanged")));
            return Ok(());
        }
        let record = Record::Edit(crate::record::Edit {
            kind: crate::record::EditKind::Manual,
            entries,
            frame: None,
        });
        if let Err(error) = self.append(record) {
            self.effects.push(Effect::Refused(error));
            return Ok(());
        }
        self.effects.push(Effect::Sync);
        Ok(())
    }
}
