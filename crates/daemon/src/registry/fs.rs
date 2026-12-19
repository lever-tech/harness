//! Bounded, tracked filesystem jobs owned by the registry.
//!
//! Runs `delete`, `fork`, and `restore`'s session scan off the registry thread,
//! one thread per job, cancels via a shared [`Flag`], and joins in [`Drop`]
//! before the registry exits and releases the daemon's state-directory lock.
//!
//! A slot is taken by [`FsJobs::reserve`] and handed back by a [`Freed`] its
//! thread posts last of all. So the registry learns that a slot is free as
//! mail, after whatever the job itself posted, and never has to look again
//! for a thread that said it was done and had not yet ended.
use super::Post;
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

/// One slot handed back. Only a job thread makes one, once, as it ends: by
/// running its job, by a panic in it, or because the slot was dropped unused.
pub struct Freed(());

/// Posts [`Freed`] when the thread that holds it ends, however it ends.
struct Slot(Sender<Post>);

impl Drop for Slot {
    fn drop(&mut self) {
        let _ = self.0.send(Post::FsFreed(Freed(())));
    }
}

pub(super) struct FsJobs {
    cancel: Arc<Flag>,
    /// Where a job thread posts [`Freed`].
    inbox: Sender<Post>,
    /// Threads to join before the registry exits.
    jobs: Vec<JoinHandle<()>>,
    /// Slots taken and not yet handed back.
    taken: usize,
    /// Jobs at once, past which a request is refused.
    pub(super) most: usize,
}

impl FsJobs {
    pub(super) fn new(inbox: Sender<Post>) -> Self {
        Self {
            cancel: Arc::new(Flag::new(false)),
            inbox,
            jobs: Vec::new(),
            taken: 0,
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
        if self.taken >= self.most {
            let why = "too many filesystem operations in flight";

            return Err(Error::new("FsBusy").with(Fact::Reason(why.into())));
        }

        let (slot, job) = channel::<FsJob>();
        let cancel = Arc::clone(&self.cancel);
        let inbox = self.inbox.clone();
        let thread = thread::Builder::new()
            .name("registry-fs".into())
            .spawn(move || {
                // Declared first, so dropped last: after the job and all it
                // posted.
                let _slot = Slot(inbox);

                if let Ok(job) = job.recv() {
                    job(&cancel);
                }
            })?;

        self.jobs.push(thread);
        self.taken += 1;
        Ok(slot)
    }

    /// Takes back the slot `freed` stands for.
    pub(super) fn release(&mut self, Freed(()): Freed) {
        self.taken -= 1;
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

    fn jobs(most: usize) -> (FsJobs, Receiver<Post>) {
        let (inbox, posts) = channel();
        let mut jobs = FsJobs::new(inbox);
        jobs.most = most;

        (jobs, posts)
    }

    fn hook(jobs: &mut FsJobs, run: impl FnOnce(&Flag) + Send + 'static) -> Result<Receiver<()>> {
        let (reply, answer) = channel();
        let job: FsJob = Box::new(move |cancel| {
            run(cancel);
            let _ = reply.send(());
        });
        jobs.reserve()?.send(job).unwrap();

        Ok(answer)
    }

    /// Hands back the one slot a thread said is free.
    fn freed(jobs: &mut FsJobs, posts: &Receiver<Post>) {
        let Ok(Post::FsFreed(freed)) = posts.recv_timeout(lh_testkit::HANG) else {
            panic!("a slot is never freed");
        };
        jobs.release(freed);
    }

    #[test]
    fn refuses_past_the_limit_until_a_slot_is_handed_back_and_once_cancelled() {
        let (mut jobs, posts) = jobs(1);
        let (release, held) = channel::<()>();

        let running = hook(&mut jobs, move |_| {
            let _ = held.recv();
        })
        .unwrap();
        assert_eq!(hook(&mut jobs, |_| {}).unwrap_err().name(), "FsBusy");

        // A job that answered still holds its slot until it is handed back.
        drop(release);
        running.recv().unwrap();
        assert_eq!(hook(&mut jobs, |_| {}).unwrap_err().name(), "FsBusy");
        freed(&mut jobs, &posts);
        hook(&mut jobs, |_| {}).unwrap().recv().unwrap();

        jobs.cancel();
        assert_eq!(hook(&mut jobs, |_| {}).unwrap_err().name(), "Cancelled");
    }

    #[test]
    fn a_slot_comes_back_after_all_its_job_posted_however_the_thread_ends() {
        let (mut jobs, posts) = jobs(1);

        // The job's own post is read before the slot's.
        let inbox = jobs.inbox.clone();
        let slot = jobs.reserve().unwrap();
        let job: FsJob = Box::new(move |_| inbox.send(Post::Tick).unwrap());
        slot.send(job).unwrap();
        let first = posts.recv_timeout(lh_testkit::HANG);
        assert!(matches!(first, Ok(Post::Tick)));
        freed(&mut jobs, &posts);

        // A slot nobody used.
        drop(jobs.reserve().unwrap());
        freed(&mut jobs, &posts);

        // A job that panics.
        let slot = jobs.reserve().unwrap();
        slot.send(Box::new(|_| panic!("a job that fails"))).unwrap();
        freed(&mut jobs, &posts);

        assert_eq!(jobs.taken, 0);
        assert!(posts.try_recv().is_err());
    }

    #[test]
    fn drop_cancels_and_waits_for_a_running_job() {
        let (mut jobs, _posts) = jobs(LIMIT);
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
