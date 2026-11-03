//! A child's native event sources, all registered before the engine's snapshot: no
//! engine policy, periodic timer, journal or owner-retaining kernel task.
use super::Turn;
use crate::owner::Signal;
use lh_core::{
    Moment,
    error::{Error, Result},
};
use lh_host::{
    cancel::{self, Flag},
    clock::{Clock, Wake},
    socket::{LockWatch, Watch},
};
use std::{collections::BTreeSet, os::fd::RawFd, sync::Arc, time::Duration};

pub(super) struct WaitSet {
    wake: Arc<Wake>,
    signals: Vec<(Arc<Signal>, u64)>,
    paths: Watch,
    locks: Vec<LockWatch>,
    covered: BTreeSet<String>,
    dirty: bool,
    cancelled: RawFd,
}
impl WaitSet {
    pub(super) fn new(turn: &Turn<'_, '_, '_>, names: &[String]) -> Result<Self> {
        let wake = Wake::new()?;
        // Cancellation registration must precede the final cancellation check.
        let cancelled = turn.flag.wake_fd()?;
        let mut signals = Vec::new();
        if let Some(mailbox) = &turn.channels.mailbox {
            subscribe(&mut signals, &wake, mailbox.child_signal())?;
        }
        #[cfg(test)]
        if let Some(commands) = turn.channels.commands {
            subscribe(&mut signals, &wake, commands.signal.clone())?;
        }
        if let Some(registry) = &turn.start.registry {
            // This covers direct owners created after our resident-only lookup.
            subscribe(&mut signals, &wake, registry.changes.clone())?;
        }
        let logs: Vec<_> = names
            .iter()
            .map(|name| {
                turn.path
                    .join("agents")
                    .join(name)
                    .join(lh_host::session::LOG)
            })
            .collect();
        let paths = Watch::paths(&logs)?;
        let mut locks = Vec::new();
        let mut covered = BTreeSet::new();
        let mut dirty = false;
        for (name, log) in names.iter().zip(&logs) {
            let path = log.parent().expect("child log has a parent");
            let resident = if let Some(registry) = &turn.start.registry {
                let canonical = lh_host::client::canonical(path)?;
                match registry.resident(&canonical) {
                    Ok(owner) => Some(owner),
                    Err(error) if error.name() == Error::UNKNOWN_SESSION => None,
                    Err(error) => return Err(error),
                }
            } else {
                None
            };
            let owner = turn.agents.owner(name).cloned().or(resident);
            if let Some(owner) = &owner {
                subscribe(&mut signals, &wake, owner.signal.clone())?;
                if owner.busy().is_some() || owner.owns_writer() {
                    covered.insert(name.clone());
                    continue;
                }
            }
            if lh_host::session::locked(path) {
                let Some(identity) = paths.identity(log) else {
                    dirty = true;
                    continue;
                };
                match LockWatch::new(log, identity) {
                    Ok(watch) => {
                        locks.push(watch);
                        covered.insert(name.clone());
                    }
                    // A replacement or removal arrives from the path watch or an uncovered Busy
                    // snapshot, and is never treated as idle.
                    Err(error)
                        if matches!(error.name(), Error::FILE_NOT_FOUND | "ChildChanged") =>
                    {
                        dirty = true;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(Self {
            wake,
            signals,
            paths,
            locks,
            covered,
            dirty,
            cancelled,
        })
    }
    pub(super) fn observe(&mut self, facts: &lh_engine::ChildActivity) {
        // A foreign writer can acquire an already-open idle log with no path event between
        // registration and capture, so an uncovered Busy fact MUST re-arm, even if that writer
        // unlocked before this poll.
        self.dirty |= facts
            .external
            .iter()
            .any(|name| !self.covered.contains(name));
    }
    pub(super) fn wait(
        &mut self,
        clock: &Clock,
        flag: Option<&Flag>,
        until: Option<Moment>,
        pending: impl Fn() -> bool,
    ) -> Result<()> {
        let fds: Vec<_> = (flag.map(|_| self.cancelled).into_iter())
            .chain(std::iter::once(self.paths.fd()))
            .chain(self.locks.iter().map(LockWatch::fd))
            .collect();
        loop {
            // Stale probe nudges are removed BEFORE the captured generations are checked: a
            // change after this drain either changes a generation or leaves the shared wake
            // readable when wait_on registers its poll.
            self.wake.wait_on(&[], Some(Duration::ZERO));
            if flag.is_some_and(|flag| cancel::check(flag).is_err())
                || self.dirty
                || pending()
                || self
                    .signals
                    .iter()
                    .any(|(signal, version)| signal.version() != *version)
                || !self.paths.valid()
                || until.is_some_and(|until| clock.moment() >= until)
            {
                return Ok(());
            }
            for watch in &mut self.locks {
                if watch.completed()? {
                    return Ok(());
                }
            }
            clock.wait_real_on(&self.wake, &fds, until);
        }
    }
}
fn subscribe(
    signals: &mut Vec<(Arc<Signal>, u64)>,
    wake: &Arc<Wake>,
    signal: Arc<Signal>,
) -> Result<()> {
    if signals.iter().any(|(other, _)| Arc::ptr_eq(other, &signal)) {
        return Ok(());
    }
    signal.subscribe(wake)?;
    let version = signal.version();
    signals.push((signal, version));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn registered(flag: &Flag, signals: &[Arc<Signal>]) -> WaitSet {
        let wake = Wake::new().unwrap();
        let cancelled = flag.wake_fd().unwrap();
        let mut captured = Vec::new();
        for signal in signals {
            subscribe(&mut captured, &wake, signal.clone()).unwrap();
        }
        WaitSet {
            wake,
            signals: captured,
            paths: Watch::paths(&[]).unwrap(),
            locks: Vec::new(),
            covered: BTreeSet::new(),
            dirty: false,
            cancelled,
        }
    }
    #[test]
    fn a_probe_only_nudge_does_not_create_a_snapshot_poll_or_a_timer_tick() {
        let flag = Flag::new(false);
        let clock = Clock::test(None);
        let signal = Signal::new(None);
        let mut set = registered(&flag, std::slice::from_ref(&signal));
        signal.nudge();
        // A child's completion is real, so its wait takes real time and stays short.
        let deadline = Moment::from_millis(50);
        set.wait(&clock, Some(&flag), Some(deadline), || false)
            .unwrap();
        assert_eq!(
            clock.moment(),
            deadline,
            "only the explicit deadline ends this wait"
        );
    }
    #[test]
    fn a_late_snapshot_chunk_cannot_lose_an_earlier_registered_child_change() {
        let flag = Flag::new(false);
        let clock = Clock::test(None);
        let signals: Vec<_> = (0..33).map(|_| Signal::new(None)).collect();
        let mut set = registered(&flag, &signals);
        // The first two 16-name chunks were captured before the last child
        // changed. Registration covered that final child from the start.
        signals[32].bump();
        set.wait(
            &clock,
            Some(&flag),
            Some(Moment::from_millis(2_000)),
            || false,
        )
        .unwrap();
        assert_eq!(clock.moment(), Moment::from_millis(0));
    }
    #[test]
    fn direct_owner_creation_after_resident_lookup_is_a_change_not_a_historical_open() {
        let tmp = lh_testkit::tempdir();
        let flag = Flag::new(false);
        let clock = Clock::test(None);
        let registry = crate::registry::Registry::new(None, clock.clone(), true).unwrap();
        let path = tmp.path().join("direct-child");
        let mut set = registered(&flag, std::slice::from_ref(&registry.changes));
        assert!(registry.resident(&path).is_err());
        assert!(
            registry.snapshot().is_empty(),
            "registration/lookup did not create an owner"
        );
        let owner = registry.session(&path).unwrap();
        set.wait(
            &clock,
            Some(&flag),
            Some(Moment::from_millis(2_000)),
            || false,
        )
        .unwrap();
        assert_eq!(clock.moment(), Moment::from_millis(0));
        assert_eq!(registry.snapshot().len(), 1);
        drop(owner);
    }
    #[test]
    fn an_uncovered_foreign_busy_snapshot_rearms_even_if_unlock_preceded_its_poll() {
        let flag = Flag::new(false);
        let clock = Clock::test(None);
        let mut set = registered(&flag, &[]);
        set.observe(&lh_engine::ChildActivity {
            external: ["foreign".into()].into(),
            ..Default::default()
        });
        set.wait(
            &clock,
            Some(&flag),
            Some(Moment::from_millis(2_000)),
            || false,
        )
        .unwrap();
        assert_eq!(clock.moment(), Moment::from_millis(0));
        assert!(
            set.dirty,
            "Busy cannot sleep on an absent unlock registration"
        );
    }
    #[test]
    fn fixture_admission_and_cancellation_wake_the_registered_boundary_without_advancing_time() {
        let clock = Clock::test(None);
        let flag = Flag::new(false);
        let commands = super::super::FixtureCommands::default();
        let mut set = registered(&flag, std::slice::from_ref(&commands.signal));
        commands.push("new ordinary input").unwrap();
        set.wait(
            &clock,
            Some(&flag),
            Some(Moment::from_millis(2_000)),
            || commands.pending(),
        )
        .unwrap();
        assert_eq!(clock.moment(), Moment::from_millis(0));
        assert_eq!(commands.drain()[0].text, "new ordinary input");
        let mut set = registered(&flag, &[]);
        flag.store(true, std::sync::atomic::Ordering::Release);
        set.wait(
            &clock,
            Some(&flag),
            Some(Moment::from_millis(2_000)),
            || false,
        )
        .unwrap();
        assert_eq!(clock.moment(), Moment::from_millis(0));
    }
}
