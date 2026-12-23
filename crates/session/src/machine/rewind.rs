//! Going back: the context becomes what it was at an earlier record.
use super::{Effect, Machine};
use crate::fold::Slot;
use lh_client::record::{Record, Seq};
use lh_core::error::{Error, Result};

/// The messages a context would send, by the record each came from.
fn sources(slots: &[Slot]) -> Vec<lh_client::record::Source> {
    slots.iter().map(|slot| slot.source).collect()
}

impl Machine {
    /// Restores the context as it was after record `to`: everything up to
    /// `to` is kept. The log keeps everything: a later rewind can go forward
    /// again.
    ///
    /// The point is the one named or nothing: a record whose context no turn
    /// can go on from is refused rather than moved to the nearest record that
    /// could be. A point inside a batch of calls is one a turn does go on
    /// from — the calls still to come run again when it goes on — and a
    /// session at work, a record the log does not hold and a point whose
    /// context is the one in force are the sender's to hear of, nothing
    /// written.
    pub(super) fn rewind(&mut self, to: Seq) -> Result<()> {
        let error = match (self.is_idle(), self.state.context_at(to)) {
            (false, _) => Error::new("SessionBusy"),
            (true, None) if to >= self.state.next() => Error::new("NothingToRewind"),
            // A record of the log whose context no turn goes on from: what
            // the log says of it does not make a transcript.
            (true, None) => Error::new("NotAPoint"),
            (true, Some(slots)) if sources(&slots) == sources(self.state.context()) => {
                Error::new("NothingToRewind")
            }

            (true, Some(_)) => {
                self.append(Record::Rewind { to })?;
                self.effects.push(Effect::Sync);
                return Ok(());
            }
        };

        self.effects.push(Effect::Refused(error));
        Ok(())
    }

    /// Replaces the active context with manually edited entries, refusing if
    /// a turn is running or if new records landed since `base_seq`.
    pub(super) fn edit(
        &mut self,
        base_seq: Seq,
        entries: Vec<lh_client::record::Entry>,
    ) -> Result<()> {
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
        let record = Record::Edit(lh_client::record::Edit {
            kind: lh_client::record::EditKind::Manual,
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
