//! Going on when a limit resets: a turn that failed on a plan's limit is
//! taken up by itself once the limit is over, where the person asked for it.
//!
//! The wait is a record, so a daemon that ends does not lose it, and the next
//! turn ends it, whoever begins that. A turn that fails on the limit again
//! therefore stops there: nothing goes on twice for one yes.
use super::{Effect, Machine, Now};
use lh_client::record::Record;
use lh_core::{
    error::{Error, Result},
    time::Wall,
};

/// How far off a reset may be and still be waited for: a month's plan, and
/// a day over. A provider that names a later one names none.
const FURTHEST_MS: u64 = 32 * 24 * 60 * 60 * 1000;

/// The context, in tokens, that is worth sending again in full. More than
/// this is refreshed first once the provider no longer has it: a refresh
/// costs no request, and leaves half of this at most of what was said.
const RESENT: u64 = 60_000;

/// When the limit a request failed on resets: the wait the provider named
/// with the refusal, else what it last said of the plan's windows.
pub(super) fn resets(
    status: u16,
    retry_after_ms: Option<u64>,
    window: Option<Wall>,
    now: Wall,
) -> Option<Wall> {
    if status != 429 {
        return None;
    }

    let named = retry_after_ms.filter(|ms| *ms > 0).map(|ms| now.after(ms));

    named
        .or(window)
        .filter(|at| *at > now && at.since(now) <= FURTHEST_MS)
}

impl Machine {
    /// Has the session go on by itself when the limit resets, or takes that
    /// back. A session whose last turn failed on no limit has nothing to
    /// wait for.
    pub(super) fn go_on_at_reset(&mut self, on: bool) -> Result<()> {
        let ended = self.state.ended();
        let resets = ended.and_then(|ended| ended.resets_ms);
        let waits = self.state.resumes();

        if !on {
            return match waits {
                Some(_) => self.append(Record::Resume { at_ms: None }),
                None => Ok(()),
            };
        }

        match resets {
            Some(_) if waits.is_some() => Ok(()),
            Some(at) if self.is_idle() && self.resumable() => {
                self.append(Record::Resume { at_ms: Some(at) })
            }
            _ => {
                let error = Error::new("NothingToResume");
                self.effects.push(Effect::Refused(error));

                Ok(())
            }
        }
    }

    /// Goes on, if the session still waits and its time came. A context the
    /// provider has let go of is refreshed first where it is large, rather
    /// than sent again whole at the full price.
    pub(super) fn due(&mut self, now: Now) -> Result<()> {
        let came = self.state.resumes().is_some_and(|at| at <= now.wall);
        if !came || !self.is_idle() {
            return Ok(());
        }
        if !self.resumable() {
            return self.append(Record::Resume { at_ms: None });
        }

        self.pending_compact = self.cold(now) && self.context_tokens() > RESENT;
        self.begin(now)
    }

    /// Whether the provider has let go of the prefix it was last sent. One
    /// that does not say how long it keeps it is taken to do so for an hour,
    /// the longest any does.
    fn cold(&self, now: Now) -> bool {
        let ttl = self.state.frame().and_then(|frame| frame.cache_ttl);
        let kept = ttl.unwrap_or_default().millis();

        self.state
            .accepted_at()
            .is_none_or(|last| now.wall.since(last) >= kept)
    }
}
