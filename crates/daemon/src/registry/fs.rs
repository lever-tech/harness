//! Bounded, tracked filesystem jobs owned by the registry.
//!
//! Runs `delete`, `fork`, and `restore`'s session scan off the registry thread,
//! one thread per job, cancels via a shared [`Flag`], and joins in [`Drop`]
//! before the registry exits and releases the daemon's state-directory lock.
use lh_core::error::{Error, Fact, Result};
use lh_host::cancel::Flag;
use std::{
    sync::{
        Arc,
        atomic::Ordering,
        mpsc::{Sender, channel},
    },
    thread::{self, JoinHandle},
};

/// Maximum running filesystem jobs before new requests are refused.
const LIMIT: usize = 64;

/// What a job thread runs, with the flag that cancels it; it answers its
/// own reply.
pub(super) type FsJob = Box<dyn FnOnce(&Flag) + Send>;

pub(super) struct FsJobs {
    cancel: Arc<Flag>,
    jobs: Vec<JoinHandle<()>>,
    /// Jobs at once, past which a request is refused.
    pub(super) most: usize,
}

impl FsJobs {
    pub(super) fn new() -> Self {
        Self {
            cancel: Arc::new(Flag::new(false)),
            jobs: Vec::new(),
            most: LIMIT,
        }
    }

    pub(super) fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    /// A thread for one job, taken before anything on disk changes: it runs
    /// what is sent, or ends when the sender is dropped unused. `Cancelled`
    /// once shutdown has started, `FsBusy` at [`Self::most`].
    pub(super) fn reserve(&mut self) -> Result<Sender<FsJob>> {
        self.jobs.retain(|job| !job.is_finished());

        if self.cancel.load(Ordering::Acquire) {
            return Err(Error::new("Cancelled"));
        }
        if self.jobs.len() >= self.most {
            let why = "too many filesystem operations in flight";

            return Err(Error::new("FsBusy").with(Fact::Reason(why.into())));
        }

        let (slot, job) = channel::<FsJob>();
        let cancel = Arc::clone(&self.cancel);
        let thread = thread::Builder::new()
            .name("registry-fs".into())
            .spawn(move || {
                if let Ok(job) = job.recv() {
                    job(&cancel);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::AtomicBool, mpsc::Receiver};

    fn hook(jobs: &mut FsJobs, run: impl FnOnce(&Flag) + Send + 'static) -> Result<Receiver<()>> {
        let (reply, answer) = channel();
        let job: FsJob = Box::new(move |cancel| {
            run(cancel);
            let _ = reply.send(());
        });
        jobs.reserve()?.send(job).unwrap();

        Ok(answer)
    }

    #[test]
    fn refuses_past_the_limit_until_a_job_ends_and_once_cancelled() {
        let mut jobs = FsJobs::new();
        jobs.most = 1;
        let (release, held) = channel::<()>();

        let running = hook(&mut jobs, move |_| {
            let _ = held.recv();
        })
        .unwrap();
        assert_eq!(hook(&mut jobs, |_| {}).unwrap_err().name(), "FsBusy");

        // A finished job frees its slot.
        drop(release);
        running.recv().unwrap();
        assert!(lh_testkit::until(|| jobs
            .jobs
            .iter()
            .all(JoinHandle::is_finished)));
        hook(&mut jobs, |_| {}).unwrap().recv().unwrap();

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
