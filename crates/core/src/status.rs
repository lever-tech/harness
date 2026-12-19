//! One foreground phase and one partition of a turn's elapsed time.
use crate::time::{Moment, Wall};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Queued,
    Requested,
    Thinking,
    Generating,
    Tool,
    Agents,
    Approval,
    Retrying,
    Offline,
    Compacting,
    Stopping,
}
impl Phase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Requested => "requested",
            Self::Thinking => "thinking",
            Self::Generating => "generating",
            Self::Tool => "tool",
            Self::Agents => "agents",
            Self::Approval => "approval",
            Self::Retrying => "retrying",
            Self::Offline => "offline",
            Self::Compacting => "compacting",
            Self::Stopping => "stopping",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Retry {
    pub in_ms: u64,
    pub attempt: u32,
}

/// The most bytes of a call a status carries.
const LABEL: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Status {
    pub run: u64,
    pub phase: Phase,
    pub phase_elapsed_ms: u64,
    pub turn_started_unix_ms: Wall,
    pub turn_elapsed_ms: u64,
    pub attempt: u32,
    pub retry: Option<Retry>,
    pub call: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Timing {
    pub total_ms: u64,
    pub ended_unix_ms: Wall,
    pub by_phase: BTreeMap<Phase, u64>,
}
impl Timing {
    pub fn valid(&self) -> bool {
        self.by_phase
            .values()
            .try_fold(0u64, |sum, ms| sum.checked_add(*ms))
            == Some(self.total_ms)
    }
}

/// A turn's time as it runs: the phase it is in, since when, and what every
/// phase before took. A [`Status`] is what it says at one moment.
pub struct Ledger {
    run: u64,
    started_wall: Wall,
    phase: Phase,
    call: Option<String>,
    attempt: u32,
    /// The attempt a retry waits for, and when it is due.
    retry: Option<(u32, Moment)>,
    at: Moment,
    phase_at: Moment,
    started: Moment,
    by_phase: BTreeMap<Phase, u64>,
}
impl Ledger {
    pub fn new(run: u64, now: Moment, wall: Wall) -> Self {
        Self {
            run,
            started_wall: wall,
            phase: Phase::Queued,
            call: None,
            attempt: 0,
            retry: None,
            at: now,
            phase_at: now,
            started: now,
            by_phase: BTreeMap::new(),
        }
    }

    pub fn snapshot(&self, now: Moment) -> Status {
        let now = now.max(self.at);

        Status {
            run: self.run,
            phase: self.phase,
            phase_elapsed_ms: now.since(self.phase_at),
            turn_started_unix_ms: self.started_wall,
            turn_elapsed_ms: now.since(self.started),
            attempt: self.attempt,
            retry: self.retry.map(|(attempt, due)| Retry {
                in_ms: due.since(now),
                attempt,
            }),
            call: self.call.clone(),
        }
    }

    pub fn transition(&mut self, now: Moment, phase: Phase, call: Option<&str>) -> bool {
        // A label cut short says so: a person may be asked to allow it.
        let call = call.map(|text| match text.len() > LABEL {
            true => format!("{}…", crate::text::prefix(text, LABEL - "…".len())),
            false => text.to_owned(),
        });
        if self.phase == Phase::Stopping && phase != Phase::Stopping {
            return false;
        }
        if self.phase == phase && self.call == call {
            return false;
        }
        self.accrue(now);
        if self.phase != phase {
            self.phase_at = self.at;
        }
        self.phase = phase;
        self.call = call;
        self.retry = None;
        true
    }

    /// A steer's interrupt is spent: the queued prompt goes, and the turn
    /// works again rather than stopping.
    pub fn resumed(&mut self, now: Moment) {
        if self.phase != Phase::Stopping {
            return;
        }
        self.accrue(now);
        self.phase = Phase::Queued;
        self.phase_at = self.at;
    }

    pub fn requested(&mut self, now: Moment, attempt: u32) {
        self.accrue(now);
        self.attempt = attempt;
        if self.phase != Phase::Compacting && self.phase != Phase::Stopping {
            self.phase = Phase::Requested;
            self.phase_at = self.at;
        }
        self.call = None;
        self.retry = None;
    }

    pub fn retrying(&mut self, now: Moment, retry: Retry) {
        if self.phase == Phase::Stopping {
            return;
        }
        self.transition(now, Phase::Retrying, None);
        self.retry = Some((retry.attempt, now.after(retry.in_ms)));
    }

    pub fn finish(mut self, now: Moment, ended_unix_ms: Wall) -> Timing {
        self.accrue(now);
        let total_ms = self.by_phase.values().sum();
        Timing {
            total_ms,
            ended_unix_ms,
            by_phase: self.by_phase,
        }
    }

    fn accrue(&mut self, now: Moment) {
        let now = now.max(self.at);
        *self.by_phase.entry(self.phase).or_default() += now.since(self.at);
        self.at = now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_bounded_attempts_reset_and_invalid_partitions_are_rejected() {
        let mut ledger = Ledger::new(1, Moment::from_millis(0), Wall::from_millis(0));
        ledger.requested(Moment::from_millis(0), 1);
        ledger.retrying(
            Moment::from_millis(1),
            Retry {
                in_ms: 10,
                attempt: 2,
            },
        );
        ledger.requested(Moment::from_millis(11), 2);
        assert_eq!(ledger.snapshot(Moment::from_millis(11)).attempt, 2);
        ledger.transition(Moment::from_millis(12), Phase::Tool, Some(&"é".repeat(200)));
        let status = ledger.snapshot(Moment::from_millis(12));
        let label = status.call.unwrap();
        assert_eq!((label.len(), label.ends_with("é…")), (199, true));
        ledger.requested(Moment::from_millis(13), 1);
        assert_eq!(ledger.snapshot(Moment::from_millis(13)).attempt, 1);
        let mut timing = ledger.finish(Moment::from_millis(14), Wall::from_millis(14));
        timing.total_ms += 1;
        assert!(!timing.valid());
        timing.by_phase = BTreeMap::from([(Phase::Tool, u64::MAX), (Phase::Queued, 1)]);
        assert!(!timing.valid());
    }

    #[test]
    fn every_millisecond_has_one_phase_and_reads_do_not_spend_it() {
        let mut ledger = Ledger::new(7, Moment::from_millis(0), Wall::from_millis(1000));
        let phases = [
            Phase::Requested,
            Phase::Thinking,
            Phase::Generating,
            Phase::Tool,
            Phase::Approval,
            Phase::Agents,
            Phase::Retrying,
            Phase::Compacting,
        ];
        for (index, phase) in phases.into_iter().enumerate() {
            let now = Moment::from_millis((index as u64 + 1) * 10);
            ledger.transition(now, phase, None);
            let attached = ledger.snapshot(now.after(5));
            assert_eq!(attached.phase, phase);
            assert_eq!(attached.phase_elapsed_ms, 5);
            assert_eq!(attached.turn_elapsed_ms, now.millis() + 5);
            assert_eq!(attached.turn_started_unix_ms, Wall::from_millis(1000));
            assert_eq!(ledger.snapshot(now.after(5)), attached);
        }
        let timing = ledger.finish(Moment::from_millis(90), Wall::from_millis(1090));
        assert!(timing.valid());
        assert_eq!(timing.total_ms, 90);
        assert_eq!(timing.ended_unix_ms, Wall::from_millis(1090));
        assert!(timing.by_phase.values().all(|ms| *ms == 10));
    }

    #[test]
    fn no_reasoning_parallel_tools_and_retry_countdown_need_no_extra_clock() {
        let mut ledger = Ledger::new(1, Moment::from_millis(0), Wall::from_millis(0));
        ledger.requested(Moment::from_millis(0), 1);
        ledger.transition(Moment::from_millis(25), Phase::Generating, None);
        ledger.transition(Moment::from_millis(30), Phase::Tool, Some("shell"));
        assert!(!ledger.transition(Moment::from_millis(40), Phase::Tool, Some("shell")));
        ledger.retrying(
            Moment::from_millis(50),
            Retry {
                in_ms: 100,
                attempt: 2,
            },
        );
        assert_eq!(
            ledger
                .snapshot(Moment::from_millis(75))
                .retry
                .unwrap()
                .in_ms,
            75
        );
        let timing = ledger.finish(Moment::from_millis(80), Wall::from_millis(80));
        assert_eq!(timing.by_phase[&Phase::Requested], 25);
        assert_eq!(timing.by_phase[&Phase::Tool], 20);
        assert_eq!(timing.total_ms, 80);
        assert!(timing.valid());
    }
}
