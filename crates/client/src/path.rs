//! Which records of a log the conversation passed through to stand where it
//! does.
//!
//! A log only grows, and a rewind takes nothing out of it: it says after
//! which record the conversation goes on. So the way to any place is read
//! back from it, and going forward again is going back to a later record.
use crate::record::Seq;
use std::ops::Range;

/// The rewinds of a log, or of a window of it, in the order they came.
#[derive(Clone, Debug, Default)]
pub struct Rewinds(Vec<(Seq, Seq)>);

impl Rewinds {
    /// Record `seq` went back to where record `to` left the conversation.
    pub fn push(&mut self, seq: Seq, to: Seq) {
        self.0.push((seq, to));
    }

    /// The records on the way to the state before record `next`, the oldest
    /// first. Between one span and the one after it a rewind stands.
    pub fn path(&self, next: Seq) -> Vec<Range<Seq>> {
        let mut spans = Vec::new();
        let mut rest = self.0.as_slice();
        let mut end = next;

        loop {
            rest = &rest[..rest.partition_point(|(seq, _)| *seq < end)];

            let Some((seq, to)) = rest.last() else {
                spans.push(0..end);
                break;
            };

            spans.push(seq + 1..end);
            // A rewind goes back: `to` is before it, so this ends.
            end = (to + 1).min(*seq);
        }

        spans.retain(|span| !span.is_empty());
        spans.reverse();
        spans
    }
}

#[cfg(test)]
mod tests {
    use super::{Rewinds, Seq};

    fn path(rewinds: &Rewinds, next: Seq) -> Vec<(Seq, Seq)> {
        let spans = rewinds.path(next).into_iter();

        spans.map(|span| (span.start, span.end)).collect()
    }

    #[test]
    fn a_path_goes_back_and_forward_and_back_to_a_rewind() {
        let mut rewinds = Rewinds::default();
        assert_eq!(path(&rewinds, 8), [(0, 8)]);

        // Back: what came after record 3 is off the way.
        rewinds.push(8, 3);
        assert_eq!(path(&rewinds, 9), [(0, 4)]);
        assert_eq!(path(&rewinds, 12), [(0, 4), (9, 12)]);

        // Forward again: the whole of what was left is on it.
        rewinds.push(12, 7);
        assert_eq!(path(&rewinds, 13), [(0, 8)]);

        // To the other way, and to a rewind, which is where that one went.
        rewinds.push(13, 11);
        assert_eq!(path(&rewinds, 14), [(0, 4), (9, 12)]);
        rewinds.push(14, 12);
        assert_eq!(path(&rewinds, 15), [(0, 8)]);
    }
}
