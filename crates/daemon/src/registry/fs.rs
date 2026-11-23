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
        mpsc::{Receiver, Sender, SyncSender, sync_channel},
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
}

pub(super) struct FsWorker {
    cancel: Arc<Flag>,
    in_flight: Arc<AtomicUsize>,
    sender: Option<SyncSender<FsJob>>,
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

    pub(super) fn has_room(&self) -> bool {
        self.in_flight.load(Ordering::Acquire) < QUEUE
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
    /// Replies directly to the job's sink if the queue is full or the worker
    /// could not be started.
    pub(super) fn submit(&mut self, job: FsJob) {
        if !self.has_room() {
            fail_job(job, Self::busy_error());
            return;
        }
        if let Err(error) = self.ensure_started() {
            fail_job(job, error);
            return;
        }

        self.in_flight.fetch_add(1, Ordering::AcqRel);
        let sender = self.sender.as_ref().expect("worker started");
        if let Err(error) = sender.try_send(job) {
            self.in_flight.fetch_sub(1, Ordering::AcqRel);
            let job = match error {
                std::sync::mpsc::TrySendError::Full(job)
                | std::sync::mpsc::TrySendError::Disconnected(job) => job,
            };
            fail_job(job, Self::busy_error());
        }
    }

    fn ensure_started(&mut self) -> Result<()> {
        if self.sender.is_some() {
            return Ok(());
        }

        let (sender, receiver) = sync_channel(QUEUE + 1);
        let cancel = Arc::clone(&self.cancel);
        let in_flight = Arc::clone(&self.in_flight);
        let handle = thread::Builder::new()
            .name("registry-fs".into())
            .spawn(move || run(receiver, cancel, in_flight))?;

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

struct InFlight<'a>(&'a AtomicUsize);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn run(receiver: Receiver<FsJob>, cancel: Arc<Flag>, in_flight: Arc<AtomicUsize>) {
    while let Ok(job) = receiver.recv() {
        let _guard = InFlight(&in_flight);
        if cancel.load(Ordering::Acquire) {
            fail_job(job, Error::new("Cancelled"));
            break;
        }
        run_job(job, &cancel);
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_queue_refuses_when_at_capacity() {
        let mut worker = FsWorker::new();
        worker.in_flight.store(QUEUE, Ordering::Release);
        assert!(!worker.has_room());

        let (tx, rx) = std::sync::mpsc::channel();
        let job = FsJob::Delete {
            trash: PathBuf::from("/nonexistent"),
            reply: tx.into(),
        };
        worker.submit(job);
        let error = rx.recv().unwrap().unwrap_err();
        assert_eq!(error.name(), "FsBusy");
    }
}
