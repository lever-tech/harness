//! Which failures of a request are worth another attempt, and how long to
//! wait for it. A transient fault is retried inside one elapsed budget, long
//! enough to ride out a provider outage of minutes; a permanent one fails at
//! once, with the provider's own words.
use lh_core::{
    error::{Error, Fact},
    time::Moment,
};
use std::ops::Range;

/// Faults that left no reply and may leave one on a repeat: those of the
/// path to the provider, where `Suspended` is a connection the machine's
/// sleep cut, and those of the provider: an empty reply, its errors, and
/// tool calls that cannot be answered. Malformed data, authorization, and a
/// reply the provider ended itself are final: the same request gets the
/// same answer. A reply held open without progress (`Stalled`) is not
/// unboundedly retried as transient, but gets up to [`STALLS`] bounded
/// retries inside the elapsed budget.
pub const NETWORK: [&str; 7] = [
    Error::LOOKUP_FAILED,
    Error::CONNECT_FAILED,
    Error::CONNECT_LIMIT,
    Error::TRANSPORT_FAILED,
    Error::REQUEST_TIMEOUT,
    Error::INCOMPLETE_STREAM,
    Error::SUSPENDED,
];

pub const PROVIDER: [&str; 5] = [
    Error::EMPTY_RESPONSE,
    Error::PROVIDER_ERROR,
    Error::INVALID_TOOL_CALL,
    Error::DUPLICATE_TOOL_CALL,
    Error::TOOL_LIMIT,
];

/// HTTP statuses worth a repeat: every server fault, and a request the far
/// side refused too early or too often.
pub const SERVER: Range<u16> = 500..600;
pub const RETRYABLE_STATUS: [u16; 3] = [408, 425, 429];

/// Free retries of connections a sleep cut, one per wake, before they count.
const WAKES: u32 = 32;

/// Bounded retries of a stream that stopped making progress (`Stalled`) within
/// one model call, still subject to `Budget::elapsed_ms`.
pub const STALLS: u32 = 2;

pub fn transient(error: &Error, status: u16) -> bool {
    match error.name() {
        Error::HTTP_STATUS => RETRYABLE_STATUS.contains(&status) || SERVER.contains(&status),
        name => NETWORK.contains(&name) || PROVIDER.contains(&name),
    }
}

/// Transient faults of the path to the provider rather than the provider.
pub fn network_fault(error: &Error) -> bool {
    NETWORK.contains(&error.name())
}

/// How often a session paused offline asks whether the network is back.
pub const PROBE_MS: u64 = 3_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    /// From the first failure of a request to the last moment a retry may
    /// start, excluding time paused while offline.
    pub elapsed_ms: u64,
    pub base_ms: u64,
    pub ceiling_ms: u64,
    /// Maximum cumulative time spent paused while offline before failing.
    pub offline_ms: u64,
    /// Spreads the waits of sessions that failed together. Zero adds none,
    /// which keeps a test's times exact.
    pub seed: u64,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            elapsed_ms: 5 * 60 * 1000,
            base_ms: 500,
            ceiling_ms: 30 * 1000,
            offline_ms: 30 * 60 * 1000,
            seed: 0,
        }
    }
}

/// The retries of one model call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Retries {
    /// When the call first failed.
    since: Option<Moment>,
    count: u32,
    /// Cumulative milliseconds paused while offline, excluded from `elapsed_ms`
    /// and bounded by `Budget::offline_ms`.
    paused_ms: u64,
    /// The machine's sleep, as `Suspended` read it, last retried for free.
    slept: Option<u64>,
    wakes: u32,
    /// Stalled streams already retried within this call, capped by [`STALLS`].
    stalls: u32,
    /// Whether this call has already gone on from a reply that ended inside
    /// its reasoning: a second one is final.
    continued: bool,
}

impl Retries {
    pub fn remaining_offline_ms(&self, budget: &Budget) -> u64 {
        budget.offline_ms.saturating_sub(self.paused_ms)
    }

    /// Whether `error` is a connection a new wake cut: retried at once and
    /// uncounted, once per wake and `WAKES` times at most, so a machine that
    /// keeps waking to sleep again waits.
    pub fn woke(&mut self, error: &Error) -> bool {
        let slept = error.facts().iter().find_map(|fact| match fact {
            Fact::Detail("slept ms", ms) => ms.parse().ok(),
            _ => None,
        });
        let woke = error.name() == "Suspended"
            && slept.is_some()
            && slept != self.slept
            && self.wakes < WAKES;

        if woke {
            self.slept = slept;
            self.wakes += 1;
        }
        woke
    }

    /// Retries a stalled stream up to [`STALLS`] times inside `budget`, so a
    /// wedged upstream worker recovers automatically while a persistently
    /// broken provider still fails promptly.
    pub fn stalled(&mut self, budget: &Budget, now: Moment) -> Option<u64> {
        if self.stalls >= STALLS {
            return None;
        }
        let wait = self.next(budget, now, None)?;
        self.stalls += 1;
        Some(wait)
    }

    /// Takes the one automatic continue a call may have from a reply that
    /// ended inside its reasoning. False once it has had it.
    pub fn continue_once(&mut self) -> bool {
        let taken = std::mem::replace(&mut self.continued, true);

        !taken
    }

    pub fn add_paused(&mut self, ms: u64) {
        self.paused_ms = self.paused_ms.saturating_add(ms);
    }

    /// How long to wait before the next attempt, or `None` when the budget
    /// cannot hold it. `asked_ms` is the provider's `Retry-After`: it is
    /// honoured inside the budget, and ends the call when it reaches past it.
    pub fn next(&mut self, budget: &Budget, now: Moment, asked_ms: Option<u64>) -> Option<u64> {
        let since = *self.since.get_or_insert(now);

        let doubled = budget.base_ms.saturating_mul(1 << self.count.min(16));
        let backoff = doubled.min(budget.ceiling_ms);
        let spread = jitter(budget.seed, self.count) % (backoff / 4 + 1);
        let wait = (backoff + spread).max(asked_ms.unwrap_or(0));

        let spent = now.since(since).saturating_sub(self.paused_ms);
        if spent.saturating_add(wait) > budget.elapsed_ms {
            return None;
        }

        self.count += 1;
        Some(wait)
    }
}

fn jitter(seed: u64, count: u32) -> u64 {
    if seed == 0 {
        return 0;
    }

    let mut x = seed ^ (u64::from(count) + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    x
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ms: u64) -> Moment {
        Moment::from_millis(ms)
    }

    #[test]
    fn waits_double_to_the_ceiling_inside_the_budget() {
        let budget = Budget {
            elapsed_ms: 10_000,
            base_ms: 500,
            ceiling_ms: 2_000,
            ..Budget::default()
        };
        let mut retries = Retries::default();
        let mut now = 0;
        let mut waits = Vec::new();

        while let Some(wait) = retries.next(&budget, at(now), None) {
            waits.push(wait);
            now += wait;
        }

        assert_eq!(waits, [500, 1_000, 2_000, 2_000, 2_000, 2_000]);
    }

    #[test]
    fn the_providers_wait_counts_unless_it_reaches_past_the_budget() {
        let budget = Budget {
            elapsed_ms: 60_000,
            ..Budget::default()
        };

        let mut retries = Retries::default();
        assert_eq!(retries.next(&budget, at(0), Some(20_000)), Some(20_000));
        assert_eq!(retries.next(&budget, at(20_000), Some(50_000)), None);
    }

    #[test]
    fn a_seed_spreads_a_wait_by_at_most_a_quarter() {
        let budget = Budget {
            seed: 7,
            ..Budget::default()
        };

        let wait = Retries::default().next(&budget, at(0), None).unwrap();
        assert!((500..=625).contains(&wait));
    }

    #[test]
    fn only_faults_a_repeat_may_cure_are_transient() {
        assert!(transient(&Error::new("ConnectLimit"), 0));
        assert!(transient(&Error::new("IncompleteStream"), 200));
        assert!(transient(&Error::new("HttpStatus"), 503));
        assert!(!transient(&Error::new("HttpStatus"), 400));
        assert!(!transient(&Error::new("HttpStatus"), 401));
        assert!(!transient(&Error::new("ResponseLimit"), 200));
        // A provider that held a reply open without progress is failing,
        // and the person hears of it now rather than after a repeat.
        assert!(!transient(&Error::new(Error::STALLED), 200));
        assert!(network_fault(&Error::new("Suspended")));
        assert!(!network_fault(&Error::new(Error::EMPTY_RESPONSE)));
    }

    #[test]
    fn each_wake_frees_one_retry_up_to_a_cap() {
        let cut = |ms: u64| Error::new("Suspended").with(Fact::Detail("slept ms", ms.to_string()));
        let mut retries = Retries::default();

        assert!(!retries.woke(&Error::new("Suspended")));
        assert!(retries.woke(&cut(1)));
        assert!(!retries.woke(&cut(1)));
        assert!((2..=WAKES).all(|ms| retries.woke(&cut(ms.into()))));
        assert!(!retries.woke(&cut(99)));
    }

    #[test]
    fn stalls_retry_up_to_a_tight_cap_inside_the_budget() {
        let budget = Budget::default();
        let mut retries = Retries::default();

        assert_eq!(retries.stalled(&budget, at(0)), Some(500));
        assert_eq!(retries.stalled(&budget, at(500)), Some(1_000));
        assert_eq!(retries.stalled(&budget, at(1_500)), None);

        // Also respects the elapsed budget when already spent.
        let tight = Budget {
            elapsed_ms: 400,
            ..Budget::default()
        };
        assert_eq!(Retries::default().stalled(&tight, at(0)), None);
    }
}
