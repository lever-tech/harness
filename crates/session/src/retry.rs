//! Which failures of a request are worth another attempt, and how long to
//! wait for it. A transient fault is retried inside one elapsed budget, long
//! enough to ride out a provider outage of minutes; a permanent one fails at
//! once, with the provider's own words.
use lh_core::{error::Error, time::Moment};

/// Faults that left no reply and may leave one on a repeat: network faults,
/// an empty reply, provider errors, retryable HTTP statuses, and tool calls
/// that cannot be answered. Malformed data, authorization, and a reply the
/// provider ended itself are final: the same request gets the same answer.
pub fn transient(error: &Error, status: u16) -> bool {
    network_fault(error)
        || match error.name() {
            Error::EMPTY_RESPONSE
            | "ProviderError"
            | "InvalidToolCall"
            | "DuplicateToolCall"
            | "ToolLimit" => true,

            "HttpStatus" => matches!(status, 408 | 425 | 429 | 500..=599),

            _ => false,
        }
}

/// Transient faults of the path to the provider rather than the provider.
/// `Suspended` is a connection the machine's sleep cut.
pub fn network_fault(error: &Error) -> bool {
    matches!(
        error.name(),
        "LookupFailed"
            | "ConnectFailed"
            | "ConnectLimit"
            | "TransportFailed"
            | "RequestTimeout"
            | "IncompleteStream"
            | "Suspended"
    )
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
            elapsed_ms: 10 * 60 * 1000,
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
    /// A connection the machine's sleep cut was retried for free.
    slept: bool,
}

impl Retries {
    pub fn remaining_offline_ms(&self, budget: &Budget) -> u64 {
        budget.offline_ms.saturating_sub(self.paused_ms)
    }

    /// True the first time only: one sleep's cut is retried at once and
    /// uncounted, and a machine that keeps waking to sleep again waits.
    pub fn first_sleep(&mut self) -> bool {
        !std::mem::replace(&mut self.slept, true)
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
    }
}
