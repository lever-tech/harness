//! One tracked, bounded filesystem worker owned by the registry.
//!
//! Runs `delete`, `fork`, and `restore`'s session scan off the registry thread,
//! cancels via a shared [`Flag`], and joins in [`Drop`] before the registry
//! exits and releases the daemon's state-directory lock.
use super::{Post, beside, fork, scan};
use crate::actor::Sink;
use lh_core::error::{Error, Fact, Result};
use lh_host::cancel::Flag;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{Receiver, Sender, SyncSender, TrySendError, sync_channel},
    },
    thread::{self, JoinHandle},
};

/// Maximum queued + running filesystem jobs before new requests are refused.
pub(super) const QUEUE: usize = 64;

pub(super) enum FsJob {
    Delete {
        trash: PathBuf,
        reply: Sink<Result<()>>,
    },
    Fork {
        root: PathBuf,
        from: PathBuf,
        new: String,
        inbox: Sender<Post>,
        reply: Sink<Result<String>>,
    },
    Restore {
        root: PathBuf,
        name: String,
        inbox: Sender<Post>,
        reply: Sink<Result<()>>,
    },
    #[cfg(test)]
    Hook {
        run: Box<dyn FnOnce(&Flag) + Send>,
        reply: Sink<Result<()>>,
    },
}

struct InFlight(Arc<AtomicUsize>);

impl InFlight {
    fn acquire(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(Arc::clone(counter))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct QueuedJob {
    job: FsJob,
    _in_flight: InFlight,
}

pub(super) struct FsWorker {
    cancel: Arc<Flag>,
    in_flight: Arc<AtomicUsize>,
    sender: Option<SyncSender<QueuedJob>>,
    thread: Option<JoinHandle<()>>,
}

impl FsWorker {
    pub(super) fn new() -> Self {
        Self {
            cancel: Arc::new(Flag::new(false)),
            in_flight: Arc::new(AtomicUsize::new(0)),
            sender: None,
            thread: None,
        }
    }

    /// Checks whether the worker can accept a new job right now without
    /// mutating disk. Fails with `Cancelled` once shutdown has started and
    /// `FsBusy` when the bounded queue is full.
    pub(super) fn check_ready(&self) -> Result<()> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(Error::new("Cancelled"));
        }
        if self.in_flight.load(Ordering::Acquire) >= QUEUE {
            return Err(Self::busy_error());
        }
        Ok(())
    }

    pub(super) fn busy_error() -> Error {
        Error::new("FsBusy").with(Fact::Reason(
            "too many filesystem operations in flight".into(),
        ))
    }

    pub(super) fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    /// Submits `job` to the worker without blocking the registry thread.
    /// Replies directly to the job's sink if cancelled, at capacity, or if
    /// the worker could not be started.
    pub(super) fn submit(&mut self, mut job: FsJob) {
        if let Err(error) = self.check_ready() {
            fail_job(job, error);
            return;
        }

        for attempt in 0..2 {
            if let Err(error) = self.ensure_started() {
                fail_job(job, error);
                return;
            }

            let queued = QueuedJob {
                job,
                _in_flight: InFlight::acquire(&self.in_flight),
            };
            let sender = self.sender.as_ref().expect("worker started");
            match sender.try_send(queued) {
                Ok(()) => return,
                Err(TrySendError::Full(returned)) => {
                    fail_job(returned.job, Self::busy_error());
                    return;
                }
                Err(TrySendError::Disconnected(returned)) => {
                    job = returned.job;
                    drop(returned._in_flight);
                    self.sender = None;
                    if let Some(thread) = self.thread.take() {
                        let _ = thread.join();
                    }
                    if self.cancel.load(Ordering::Acquire) {
                        fail_job(job, Error::new("Cancelled"));
                        return;
                    }
                    if attempt == 1 {
                        fail_job(job, Error::new("FsWorkerStopped"));
                        return;
                    }
                }
            }
        }
    }

    fn ensure_started(&mut self) -> Result<()> {
        if self.sender.is_some() {
            return Ok(());
        }

        let (sender, receiver) = sync_channel(QUEUE);
        let cancel = Arc::clone(&self.cancel);
        let handle = thread::Builder::new()
            .name("registry-fs".into())
            .spawn(move || run(receiver, cancel))?;

        self.sender = Some(sender);
        self.thread = Some(handle);
        Ok(())
    }
}

impl Drop for FsWorker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        drop(self.sender.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(receiver: Receiver<QueuedJob>, cancel: Arc<Flag>) {
    while let Ok(queued) = receiver.recv() {
        let _guard = queued._in_flight;
        if cancel.load(Ordering::Acquire) {
            fail_job(queued.job, Error::new("Cancelled"));
            continue;
        }
        run_job(queued.job, &cancel);
    }
}

fn fail_job(job: FsJob, error: Error) {
    match job {
        FsJob::Delete { mut reply, .. } | FsJob::Restore { mut reply, .. } => {
            let _ = reply.send(Err(error));
        }
        FsJob::Fork { mut reply, .. } => {
            let _ = reply.send(Err(error));
        }
        #[cfg(test)]
        FsJob::Hook { mut reply, .. } => {
            let _ = reply.send(Err(error));
        }
    }
}

fn run_job(job: FsJob, cancel: &Flag) {
    match job {
        FsJob::Delete { trash, mut reply } => {
            let done = beside::remove(&trash).map_err(|error| {
                error.with(Fact::Reason("the rest is removed at the next start".into()))
            });
            let _ = reply.send(done);
        }
        FsJob::Fork {
            root,
            from,
            new,
            inbox,
            mut reply,
        } => {
            let made = fork::copied(&root, &from, &new, &inbox, cancel);
            let _ = reply.send(made.map(|()| new));
        }
        FsJob::Restore {
            root,
            name,
            inbox,
            mut reply,
        } => {
            let done = scan::session_until(&root, &name, &inbox, cancel).readable();
            let _ = reply.send(done);
        }
        #[cfg(test)]
        FsJob::Hook { run, mut reply } => {
            run(cancel);
            let _ = reply.send(Ok(()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Barrier, mpsc::channel};

    #[test]
    fn bounded_queue_refuses_when_full_and_cancel_drains_all_queued_jobs() {
        let mut worker = FsWorker::new();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));

        let (first_tx, first_rx) = channel();
        let entered_job = Arc::clone(&entered);
        let release_job = Arc::clone(&release);
        worker.submit(FsJob::Hook {
            run: Box::new(move |_| {
                entered_job.wait();
                release_job.wait();
            }),
            reply: first_tx.into(),
        });
        // Wait until the first job is executing on the worker thread.
        entered.wait();

        // Fill the remaining QUEUE - 1 slots with real queued jobs.
        let mut queued = Vec::new();
        for _ in 1..QUEUE {
            let (tx, rx) = channel();
            worker.submit(FsJob::Hook {
                run: Box::new(|_| {}),
                reply: tx.into(),
            });
            queued.push(rx);
        }

        // The (QUEUE + 1)-th job is refused immediately with FsBusy.
        let (overflow_tx, overflow_rx) = channel();
        worker.submit(FsJob::Hook {
            run: Box::new(|_| {}),
            reply: overflow_tx.into(),
        });
        assert_eq!(overflow_rx.recv().unwrap().unwrap_err().name(), "FsBusy");

        // Cancel before releasing the active job: every queued job must be
        // drained with Cancelled, and `in_flight` must return to 0.
        worker.cancel();
        let (after_tx, after_rx) = channel();
        worker.submit(FsJob::Hook {
            run: Box::new(|_| {}),
            reply: after_tx.into(),
        });
        assert_eq!(after_rx.recv().unwrap().unwrap_err().name(), "Cancelled");

        release.wait();
        assert!(first_rx.recv().unwrap().is_ok());
        for rx in queued {
            assert_eq!(rx.recv().unwrap().unwrap_err().name(), "Cancelled");
        }
        let in_flight = Arc::clone(&worker.in_flight);
        drop(worker);
        assert_eq!(in_flight.load(Ordering::Acquire), 0);
    }

    #[test]
    fn cancel_before_submit_never_spawns_worker() {
        let mut worker = FsWorker::new();
        worker.cancel();

        let (tx, rx) = channel();
        worker.submit(FsJob::Hook {
            run: Box::new(|_| {}),
            reply: tx.into(),
        });
        assert_eq!(rx.recv().unwrap().unwrap_err().name(), "Cancelled");
        assert!(worker.thread.is_none());
    }

    #[test]
    fn worker_respawns_after_panic() {
        let mut worker = FsWorker::new();

        let (panic_tx, panic_rx) = channel();
        worker.submit(FsJob::Hook {
            run: Box::new(|_| panic!("boom")),
            reply: panic_tx.into(),
        });
        // Sender dropped on panic -> recv returns Err(RecvError).
        assert!(panic_rx.recv().is_err());

        // Subsequent job respawns the worker cleanly instead of reporting FsBusy.
        let (ok_tx, ok_rx) = channel();
        worker.submit(FsJob::Hook {
            run: Box::new(|_| {}),
            reply: ok_tx.into(),
        });
        assert!(ok_rx.recv().unwrap().is_ok());
    }

    #[test]
    fn panic_with_queued_jobs_releases_all_in_flight_slots() {
        let mut worker = FsWorker::new();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));

        let (panic_tx, panic_rx) = channel();
        let entered_job = Arc::clone(&entered);
        let release_job = Arc::clone(&release);
        worker.submit(FsJob::Hook {
            run: Box::new(move |_| {
                entered_job.wait();
                release_job.wait();
                panic!("boom with queued jobs");
            }),
            reply: panic_tx.into(),
        });
        entered.wait();

        // Queue several additional jobs behind the panicking job.
        let mut queued = Vec::new();
        for _ in 0..8 {
            let (tx, rx) = channel();
            worker.submit(FsJob::Hook {
                run: Box::new(|_| {}),
                reply: tx.into(),
            });
            queued.push(rx);
        }
        assert_eq!(worker.in_flight.load(Ordering::Acquire), 9);

        // Release the active job so it panics and unwinds the worker thread,
        // dropping the receiver and all queued jobs.
        release.wait();
        assert!(panic_rx.recv().is_err());
        for rx in queued {
            assert!(rx.recv().is_err());
        }

        // All 9 slots (active + 8 queued) must be released before respawn.
        if let Some(thread) = worker.thread.take() {
            let _ = thread.join();
        }
        worker.sender = None;
        assert_eq!(worker.in_flight.load(Ordering::Acquire), 0);

        // Worker respawns cleanly with full capacity.
        let (ok_tx, ok_rx) = channel();
        worker.submit(FsJob::Hook {
            run: Box::new(|_| {}),
            reply: ok_tx.into(),
        });
        assert!(ok_rx.recv().unwrap().is_ok());
    }
}
