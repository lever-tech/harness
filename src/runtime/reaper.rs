//! One cleanup worker per registry. Admission reserves queue plus in-flight
//! capacity before replacing a set; only this worker takes its server map.
use super::owner::Session;
use crate::{
    clock::Clock,
    error::{Error, Result},
    mcp::Servers,
};
use std::{
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread::{self, JoinHandle},
    time::Duration,
};

const SETS: usize = 32;
struct Pending {
    sets: Vec<Arc<Servers>>,
    outstanding: usize,
    closing: bool,
    owners: usize,
    // Final ownership transfer, bounded by Registry's existing session cap.
    // These remain live owners until they can reserve retirement normally.
    sessions: Vec<Arc<Session>>,
    #[cfg(test)]
    pause: Option<(
        std::sync::mpsc::SyncSender<()>,
        std::sync::mpsc::Receiver<()>,
    )>,
}
struct Shared {
    pending: Mutex<Pending>,
    changed: Condvar,
    #[cfg(test)]
    idle_reads: std::sync::atomic::AtomicUsize,
}
pub(super) struct Reaper {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}
impl Reaper {
    pub fn new(clock: Clock) -> Result<Arc<Self>> {
        let shared = Arc::new(Shared {
            pending: Mutex::new(Pending {
                sets: Vec::new(),
                outstanding: 0,
                closing: false,
                owners: 0,
                sessions: Vec::new(),
                #[cfg(test)]
                pause: None,
            }),
            changed: Condvar::new(),
            #[cfg(test)]
            idle_reads: std::sync::atomic::AtomicUsize::new(0),
        });
        let cleanup = shared.clone();
        let worker = thread::Builder::new()
            .name("runtime-cleanup".into())
            .spawn(move || run(cleanup, clock))?;
        Ok(Arc::new(Self {
            shared,
            worker: Some(worker),
        }))
    }
    /// Reserve before the caller changes anything. Failure neither takes a
    /// server map nor signals a process; the old set remains fully usable.
    pub fn try_retire(&self, servers: &Arc<Servers>) -> Result<()> {
        let mut pending = lock(&self.shared.pending);
        if pending.outstanding >= SETS || self.worker.as_ref().is_none_or(JoinHandle::is_finished) {
            return Err(Error::new("RuntimeResourceLimit"));
        }
        pending.outstanding += 1;
        pending.sets.push(servers.clone());
        self.shared.changed.notify_one();
        Ok(())
    }
    pub fn idle(&self) -> bool {
        #[cfg(test)]
        self.shared
            .idle_reads
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let pending = lock(&self.shared.pending);
        pending.outstanding == 0 && pending.owners == 0
    }
    pub fn drain(&self) {
        let mut pending = lock(&self.shared.pending);
        while pending.outstanding != 0 || pending.owners != 0 {
            pending = self
                .shared
                .changed
                .wait(pending)
                .unwrap_or_else(|error| error.into_inner());
        }
    }
    pub fn close(&self, sessions: Vec<Arc<Session>>) {
        let mut pending = lock(&self.shared.pending);
        debug_assert!(!pending.closing);
        pending.closing = true;
        pending.owners = sessions.len();
        pending.sessions = sessions;
        self.shared.changed.notify_one();
    }
    #[cfg(test)]
    pub fn observations(&self) -> usize {
        self.shared
            .idle_reads
            .load(std::sync::atomic::Ordering::Acquire)
    }
    #[cfg(test)]
    pub fn pause(
        &self,
    ) -> (
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::SyncSender<()>,
    ) {
        let (entered, waiting) = std::sync::mpsc::sync_channel(1);
        let (release, blocked) = std::sync::mpsc::sync_channel(1);
        let mut pending = lock(&self.shared.pending);
        assert!(pending.pause.is_none());
        pending.pause = Some((entered, blocked));
        (waiting, release)
    }
}
impl Drop for Reaper {
    fn drop(&mut self) {
        lock(&self.shared.pending).closing = true;
        self.shared.changed.notify_one();
        // Normal exit has already drained. An exceptional teardown transfers
        // ownership to the worker; never turn a bounded authority return into
        // a join of blocked trusted host/kernel cleanup (or a self-join).
        if let Some(worker) = self.worker.take()
            && worker.is_finished()
        {
            let _ = worker.join();
        }
    }
}
fn run(shared: Arc<Shared>, clock: Clock) {
    let mut closing = Vec::new();
    loop {
        let mut pending = lock(&shared.pending);
        while pending.sets.is_empty() && pending.sessions.is_empty() && !pending.closing {
            pending = shared
                .changed
                .wait(pending)
                .unwrap_or_else(|error| error.into_inner());
        }
        closing.append(&mut pending.sessions);
        if !pending.sets.is_empty() {
            let sets = std::mem::take(&mut pending.sets);
            #[cfg(test)]
            let pause = pending.pause.take();
            drop(pending);
            #[cfg(test)]
            if let Some((entered, blocked)) = pause {
                let _ = entered.send(());
                let _ = blocked.recv();
            }
            Servers::stop_batch(&sets, &clock);
            let count = sets.len();
            drop(sets); // maps were emptied above, on this worker only
            lock(&shared.pending).outstanding -= count;
            shared.changed.notify_all();
            continue;
        }
        if closing.is_empty() && pending.closing {
            return;
        }
        drop(pending);
        // Registry destruction is also off-loop. Do not wait for capacity
        // here: drain queued sets first if a final owner cannot yet retire.
        closing.retain(|session| {
            session.interrupt();
            session.maintain();
            !session.retire()
        });
        lock(&shared.pending).owners = closing.len();
        shared.changed.notify_all();
        if !closing.is_empty() {
            thread::park_timeout(Duration::from_millis(20));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::HANG;

    #[test]
    fn capacity_counts_inflight_and_queued_sets_and_refuses_without_touching_owner() {
        let reaper = Reaper::new(Clock::test(None)).unwrap();
        let (entered, release) = reaper.pause();
        let first = Arc::new(Servers::new(Clock::test(None)));
        reaper.try_retire(&first).unwrap();
        entered.recv_timeout(HANG).unwrap();
        for _ in 1..SETS {
            reaper
                .try_retire(&Arc::new(Servers::new(Clock::test(None))))
                .unwrap();
        }
        let unchanged = Arc::new(Servers::new(Clock::test(None)));
        assert_eq!(
            reaper.try_retire(&unchanged).unwrap_err().name(),
            "RuntimeResourceLimit"
        );
        assert_eq!(Arc::strong_count(&unchanged), 1);
        assert!(!reaper.idle());
        release.send(()).unwrap();
        reaper.drain();
        assert!(reaper.idle());
        assert_eq!(Arc::strong_count(&first), 1);
    }
}
