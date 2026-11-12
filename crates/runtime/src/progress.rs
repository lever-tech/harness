//! The owner's foreground clock. Native adapters report transitions, never durations.
use crate::live::Live;
use lh_core::{
    Event, lock,
    record::Record,
    status::{Ledger, Phase, Retry, Status, Timing},
};
use lh_host::clock::Clock;
use std::sync::Mutex;

pub(crate) struct Progress {
    clock: Clock,
    live: Option<Live>,
    state: Mutex<Option<Running>>,
}
struct Running {
    run: u64,
    ledger: Ledger,
}
impl Progress {
    pub(crate) fn new(clock: Clock, live: Option<Live>) -> Self {
        Self {
            clock,
            live,
            state: Mutex::new(None),
        }
    }

    pub(crate) fn begin(&self, run: u64) {
        *lock(&self.state) = Some(Running {
            run,
            ledger: Ledger::new(run, self.clock.moment(), self.clock.wall_ms()),
        });
        self.publish();
    }

    pub(crate) fn snapshot(&self) -> Option<Status> {
        lock(&self.state)
            .as_ref()
            .map(|running| running.ledger.snapshot(self.clock.moment()))
    }

    pub(crate) fn publish(&self) {
        if let Some(live) = &self.live {
            live.append(lh_core::Live::Status {
                status: self.snapshot(),
            });
        }
    }

    pub(crate) fn phase(&self, run: u64, phase: Phase, call: Option<&str>) {
        let mut state = lock(&self.state);
        let Some(running) = state.as_mut().filter(|running| running.run == run) else {
            return;
        };
        let changed = running.ledger.transition(self.clock.moment(), phase, call);
        drop(state);
        if changed {
            self.publish();
        }
    }

    pub(crate) fn observe(&self, run: u64, event: &Event, retry_of: u32) {
        let mut state = lock(&self.state);
        let Some(running) = state.as_mut().filter(|running| running.run == run) else {
            return;
        };
        let now = self.clock.moment();
        let current = running.ledger.snapshot(now).phase;
        let changed = match event {
            Event::Requested => {
                running.ledger.requested(now);
                true
            }
            Event::Reasoning { .. } if current != Phase::Compacting => {
                running.ledger.transition(now, Phase::Thinking, None)
            }
            Event::Text { .. } | Event::Generating if current != Phase::Compacting => {
                running.ledger.transition(now, Phase::Generating, None)
            }
            Event::Compacting => running.ledger.transition(now, Phase::Compacting, None),
            Event::Compacted { .. } => running.ledger.transition(now, Phase::Requested, None),
            Event::Record(Record::Attempt(attempt)) if attempt.retry_ms.is_some() => {
                running.ledger.retrying(
                    now,
                    Retry {
                        in_ms: attempt.retry_ms.unwrap_or(0),
                        attempt: attempt.attempt.saturating_add(1),
                        of: retry_of,
                    },
                );
                true
            }
            _ => false,
        };
        drop(state);
        if changed {
            self.publish();
        }
    }

    pub(crate) fn finish(&self, run: u64) -> Timing {
        let mut state = lock(&self.state);
        let Some(running) = state.take() else {
            return Timing::default();
        };
        if running.run != run {
            *state = Some(running);
            return Timing::default();
        }
        let timing = running
            .ledger
            .finish(self.clock.moment(), self.clock.wall_ms());
        drop(state);
        self.publish();
        timing
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn owner_transitions_publish_one_status_and_partition_the_test_clock() {
        let clock = Clock::test(None);
        let live = Live::new(None);
        live.begin(7, 0);
        let progress = Progress::new(clock.clone(), Some(live.clone()));
        progress.begin(7);
        let advance = || clock.advance(Duration::from_millis(10));
        advance();
        progress.observe(7, &Event::Requested, 5);
        advance();
        progress.observe(
            7,
            &Event::Reasoning {
                content: String::new(),
                elapsed_ms: 0,
            },
            5,
        );
        advance();
        progress.observe(7, &Event::Generating, 5);
        advance();
        progress.phase(7, Phase::Tool, Some("shell"));
        advance();
        progress.phase(7, Phase::Approval, Some("shell"));
        advance();
        progress.phase(7, Phase::Agents, Some("agent"));
        advance();
        progress.observe(
            7,
            &Event::Record(Record::Attempt(lh_core::record::Attempt {
                attempt: 1,
                retry_ms: Some(100),
                ..Default::default()
            })),
            5,
        );
        advance();
        let attached = progress.snapshot().unwrap();
        assert_eq!(attached.turn_elapsed_ms, 80);
        assert_eq!(attached.phase_elapsed_ms, 10);
        assert_eq!(attached.turn_started_unix_ms, lh_host::clock::TEST_START_MS);
        assert_eq!(attached.retry.unwrap().in_ms, 90);
        progress.observe(7, &Event::Compacting, 5);
        advance();
        let timing = progress.finish(7);
        assert_eq!(timing.total_ms, 90);
        assert_eq!(timing.ended_unix_ms, lh_host::clock::TEST_START_MS + 90);
        assert!(timing.valid());
        assert!(timing.by_phase.values().all(|ms| *ms == 10));
        assert!(progress.snapshot().is_none());
        let phases: Vec<_> = live
            .lines()
            .into_iter()
            .map(|line| {
                let lh_core::Live::Status { status } = line.kind else {
                    panic!("status")
                };
                status.map(|status| status.phase)
            })
            .collect();
        assert_eq!(
            phases,
            vec![
                Some(Phase::Queued),
                Some(Phase::Requested),
                Some(Phase::Thinking),
                Some(Phase::Generating),
                Some(Phase::Tool),
                Some(Phase::Approval),
                Some(Phase::Agents),
                Some(Phase::Retrying),
                Some(Phase::Compacting),
                None
            ]
        );
    }

    #[test]
    fn stale_runs_and_parallel_call_labels_cannot_reset_or_double_spend_a_phase() {
        let clock = Clock::test(None);
        let progress = Progress::new(clock.clone(), None);
        progress.begin(1);
        progress.observe(1, &Event::Requested, 5);
        clock.advance(Duration::from_millis(25));
        progress.observe(1, &Event::Generating, 5);
        clock.advance(Duration::from_millis(5));
        progress.phase(1, Phase::Tool, Some("one"));
        clock.advance(Duration::from_millis(10));
        progress.phase(1, Phase::Tool, Some("two"));
        progress.phase(9, Phase::Approval, None);
        assert_eq!(progress.snapshot().unwrap().phase_elapsed_ms, 10);
        assert_eq!(progress.finish(9), Timing::default());
        clock.advance(Duration::from_millis(10));
        let timing = progress.finish(1);
        assert_eq!(timing.by_phase[&Phase::Requested], 25);
        assert_eq!(timing.by_phase[&Phase::Tool], 20);
        assert_eq!(timing.total_ms, 50);
        assert!(timing.valid());
    }

    #[test]
    fn stopping_cannot_be_replaced_by_late_adapter_events() {
        let clock = Clock::test(None);
        let progress = Progress::new(clock, None);
        progress.begin(1);
        progress.phase(1, Phase::Stopping, None);
        progress.observe(1, &Event::Requested, 5);
        progress.observe(1, &Event::Generating, 5);
        progress.observe(
            1,
            &Event::Record(Record::Attempt(lh_core::record::Attempt {
                retry_ms: Some(100),
                ..Default::default()
            })),
            5,
        );
        let status = progress.snapshot().unwrap();
        assert_eq!(status.phase, Phase::Stopping);
        assert!(status.retry.is_none());
    }
}
