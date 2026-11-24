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
pub(super) const LIMIT: usize = 64;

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

pub(super) struct FsJobs {
    cancel: Arc<Flag>,
    jobs: Vec<JoinHandle<()>>,
}

impl FsJobs {
    pub(super) fn new() -> Self {
        Self {
            cancel: Arc::new(Flag::new(false)),
            jobs: Vec::new(),
        }
    }

    pub(super) fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    /// A thread for one job, taken before anything on disk changes: it runs
    /// what is sent, or ends when the sender is dropped unused. `Cancelled`
    /// once shutdown has started, `FsBusy` at `LIMIT`.
    pub(super) fn reserve(&mut self) -> Result<Sender<FsJob>> {
        self.jobs.retain(|job| !job.is_finished());

        if self.cancel.load(Ordering::Acquire) {
            return Err(Error::new("Cancelled"));
        }
        if self.jobs.len() >= LIMIT {
            let why = "too many filesystem operations in flight";

            return Err(Error::new("FsBusy").with(Fact::Reason(why.into())));
        }

        let (slot, job) = channel();
        let cancel = Arc::clone(&self.cancel);
        let thread = thread::Builder::new()
            .name("registry-fs".into())
            .spawn(move || {
                if let Ok(job) = job.recv() {
                    run_job(job, &cancel);
                }
            })?;

        self.jobs.push(thread);
        Ok(slot)
    }
}

impl Drop for FsJobs {
    fn drop(&mut self) {
        self.cancel();
        for job in self.jobs.drain(..) {
            let _ = job.join();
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
    use std::sync::{Barrier, atomic::AtomicBool, mpsc::Receiver};

    fn hook(
        jobs: &mut FsJobs,
        run: impl FnOnce(&Flag) + Send + 'static,
    ) -> Result<Receiver<Result<()>>> {
        let (reply, answer) = channel();
        let job = FsJob::Hook {
            run: Box::new(run),
            reply: reply.into(),
        };
        jobs.reserve()?.send(job).unwrap();

        Ok(answer)
    }

    #[test]
    fn refuses_past_the_limit_until_a_job_ends_and_once_cancelled() {
        let mut jobs = FsJobs::new();
        let release = Arc::new(Barrier::new(LIMIT + 1));

        let running: Vec<_> = (1..LIMIT)
            .map(|_| {
                let release = Arc::clone(&release);

                hook(&mut jobs, move |_| {
                    release.wait();
                })
                .unwrap()
            })
            .collect();

        // A finished job frees its slot.
        let quick = hook(&mut jobs, |_| {}).unwrap();
        assert!(quick.recv().unwrap().is_ok());
        assert!(lh_testkit::until(|| jobs
            .jobs
            .iter()
            .any(JoinHandle::is_finished)));
        let blocked = Arc::clone(&release);
        let last = hook(&mut jobs, move |_| {
            blocked.wait();
        });

        assert_eq!(hook(&mut jobs, |_| {}).unwrap_err().name(), "FsBusy");
        release.wait();
        for answer in running.into_iter().chain([last.unwrap()]) {
            assert!(answer.recv().unwrap().is_ok());
        }

        jobs.cancel();
        assert_eq!(hook(&mut jobs, |_| {}).unwrap_err().name(), "Cancelled");
    }

    #[test]
    fn drop_cancels_and_waits_for_a_running_job() {
        let mut jobs = FsJobs::new();
        let ended = Arc::new(AtomicBool::new(false));
        let end = Arc::clone(&ended);

        let _answer = hook(&mut jobs, move |cancel| {
            while !cancel.load(Ordering::Acquire) {
                thread::yield_now();
            }
            end.store(true, Ordering::Release);
        })
        .unwrap();
        drop(jobs);

        assert!(ended.load(Ordering::Acquire));
    }
}
