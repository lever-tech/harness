//! Bounded, tracked filesystem jobs owned by the registry.
//!
//! Runs `delete`, `fork`, and `restore`'s session scan off the registry thread,
//! one thread per job, cancels via a shared [`Flag`], and joins in [`Drop`]
//! before the registry exits and releases the daemon's state-directory lock.
use super::{Post, beside, fork, scan};
use crate::actor::Sink;
use lh_core::error::{Error, Fact, Result};
use lh_host::cancel::Flag;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::Ordering,
        mpsc::{Sender, channel},
    },
    thread::{self, JoinHandle},
};

/// Maximum running filesystem jobs before new requests are refused.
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

pub(super) struct FsWorker {
    cancel: Arc<Flag>,
    jobs: Vec<JoinHandle<()>>,
}

impl FsWorker {
    pub(super) fn new() -> Self {
        Self {
            cancel: Arc::new(Flag::new(false)),
            jobs: Vec::new(),
        }
    }

    /// Whether a new job would be taken, checked before mutating disk:
    /// `Cancelled` once shutdown has started, `FsBusy` at capacity.
    pub(super) fn check_ready(&mut self) -> Result<()> {
        self.jobs.retain(|job| !job.is_finished());

        if self.cancel.load(Ordering::Acquire) {
            return Err(Error::new("Cancelled"));
        }
        if self.jobs.len() >= QUEUE {
            let why = "too many filesystem operations in flight";

            return Err(Error::new("FsBusy").with(Fact::Reason(why.into())));
        }
        Ok(())
    }

    pub(super) fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    /// Runs `job` on its own thread, or answers its sink with why not.
    pub(super) fn submit(&mut self, job: FsJob) {
        if let Err(error) = self.check_ready() {
            fail_job(job, error);
            return;
        }

        // The job travels by channel so a failed spawn hands it back.
        let (sender, receiver) = channel();
        let cancel = Arc::clone(&self.cancel);
        let spawned = thread::Builder::new()
            .name("registry-fs".into())
            .spawn(move || {
                if let Ok(job) = receiver.recv() {
                    run_job(job, &cancel);
                }
            });

        match spawned {
            Ok(handle) => {
                let _ = sender.send(job);
                self.jobs.push(handle);
            }
            Err(error) => fail_job(job, error.into()),
        }
    }
}

impl Drop for FsWorker {
    fn drop(&mut self) {
        self.cancel();
        for job in self.jobs.drain(..) {
            let _ = job.join();
        }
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
    use std::sync::{Barrier, mpsc::Receiver};

    fn hook(
        worker: &mut FsWorker,
        run: impl FnOnce(&Flag) + Send + 'static,
    ) -> Receiver<Result<()>> {
        let (reply, answer) = channel();
        worker.submit(FsJob::Hook {
            run: Box::new(run),
            reply: reply.into(),
        });
        answer
    }

    #[test]
    fn refuses_when_full_and_cancel_reaches_running_jobs() {
        let mut worker = FsWorker::new();
        let release = Arc::new(Barrier::new(QUEUE + 1));

        let running: Vec<_> = (0..QUEUE)
            .map(|_| {
                let release = Arc::clone(&release);

                hook(&mut worker, move |cancel| {
                    release.wait();
                    assert!(cancel.load(Ordering::Acquire));
                })
            })
            .collect();

        let overflow = hook(&mut worker, |_| {});
        assert_eq!(overflow.recv().unwrap().unwrap_err().name(), "FsBusy");

        worker.cancel();
        let after = hook(&mut worker, |_| {});
        assert_eq!(after.recv().unwrap().unwrap_err().name(), "Cancelled");

        release.wait();
        for answer in running {
            assert!(answer.recv().unwrap().is_ok());
        }
        drop(worker);
    }
}
