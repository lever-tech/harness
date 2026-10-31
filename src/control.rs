//! Run-specific cancellation and approval waiting beneath the session worker.
//! Callbacks publish without waiting for a view; no thread or transport lives here.
use crate::{
    cancel::{self, Flag},
    error::{Error, Result},
    policy,
    turn::Request,
};
use std::{
    collections::BTreeMap,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicU8, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    },
    time::Duration,
};

/// Per-owner pending-waiter cap. Runtime owners additionally share one
/// bounded question-presentation budget across their registry. Excess asks
/// fail, never imply permission.
const PENDING: usize = 65;
/// Cancellation polling, not an approval or whole-task deadline.
const POLL: Duration = Duration::from_millis(33);
static NEXT_APPROVAL: AtomicU64 = AtomicU64::new(0);

// Each notice is transferred once; keep the concrete adapter payloads inline.
#[allow(clippy::large_enum_variant)]
pub enum Notice {
    Approval {
        id: u64,
        request: Request,
        child: Option<String>,
        why: String,
    },
    /// An approval is no longer answerable. Best effort, after its question
    /// callback returns, even if cancellation raced with publishing it.
    Resolved { id: u64 },
}

/// Called without control locks. The adapter owns delivery and backpressure.
/// Resolved can run synchronously from handle operations or unwind cleanup.
/// It must allow reentrancy and never wait on its caller's consumer or acquire
/// a lock the caller holds. Other notices run on the session worker.
pub type Output = dyn Fn(Notice) -> Result<()> + Send + Sync;

/// A handle belongs to exactly one run. Keeping it cannot retarget a later run.
#[derive(Clone)]
pub struct Handle(Arc<Shared>);
struct Shared {
    flag: Flag,
    waiting: Mutex<Waiting>,
    // A stale handle must not keep an adapter's output channel connected
    // after the worker returns or panics.
    output: Weak<Output>,
}
#[derive(Default)]
struct Waiting {
    closed: bool,
    entries: BTreeMap<u64, Pending>,
}
struct Pending {
    result: SyncSender<Result<policy::Approval>>,
    publication: Arc<Publication>,
}
struct Publication {
    id: u64,
    // Bit 1: the Approval callback returned; bit 2: the waiter was removed.
    state: AtomicU8,
    output: Weak<Output>,
}
/// Removes the waiter on every return path, including callback panics.
struct ApprovalWait {
    handle: Handle,
    publication: Arc<Publication>,
    result: Receiver<Result<policy::Approval>>,
}
impl Handle {
    pub(crate) fn new(output: &Arc<Output>) -> Self {
        Self(Arc::new(Shared {
            flag: Flag::new(false),
            waiting: Mutex::new(Waiting::default()),
            output: Arc::downgrade(output),
        }))
    }

    pub(crate) fn flag(&self) -> &Flag {
        &self.0.flag
    }

    pub fn stop(&self) {
        self.0.flag.store(true, Ordering::Relaxed);
        self.close();
    }

    pub fn stopped(&self) -> bool {
        self.0.flag.load(Ordering::Relaxed)
    }

    /// First answer wins unless the run has already been cancelled.
    pub fn answer(&self, id: u64, choice: policy::Approval) -> bool {
        let (pending, accepted) = {
            let mut waiting = self.lock();
            let Some(pending) = waiting.entries.remove(&id) else {
                return false;
            };
            (pending, !self.stopped())
        };
        pending.finish(if accepted {
            Ok(choice)
        } else {
            Err(Error::new("Cancelled"))
        });
        accepted
    }

    pub(crate) fn approve(
        &self,
        output: &Arc<Output>,
        request: &Request,
        child: Option<&str>,
        why: &str,
        flag: &Flag,
    ) -> Result<policy::Approval> {
        cancel::check(flag)?;
        let wait = self.register()?;
        let posted = output(Notice::Approval {
            id: wait.publication.id,
            request: request.clone(),
            child: child.map(str::to_owned),
            why: why.into(),
        });
        wait.publication.mark(1);
        posted?;
        loop {
            cancel::check(&self.0.flag)?;
            cancel::check(flag)?;
            // An external flag can change without closing the result channel.
            match wait.result.recv_timeout(POLL) {
                Ok(result) => {
                    cancel::check(&self.0.flag)?;
                    cancel::check(flag)?;
                    return result;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(Error::new("Cancelled")),
            }
        }
    }

    fn register(&self) -> Result<ApprovalWait> {
        let mut waiting = self.lock();
        cancel::check(&self.0.flag)?;
        if waiting.closed {
            return Err(Error::new("Cancelled"));
        }
        if waiting.entries.len() == PENDING {
            return Err(Error::new("ApprovalLimit"));
        }
        let id = allocate(&NEXT_APPROVAL)?;
        let publication = Arc::new(Publication {
            id,
            state: AtomicU8::new(0),
            output: self.0.output.clone(),
        });
        let (result, received) = mpsc::sync_channel(1);
        waiting.entries.insert(
            id,
            Pending {
                result,
                publication: Arc::clone(&publication),
            },
        );
        Ok(ApprovalWait {
            handle: self.clone(),
            publication,
            result: received,
        })
    }

    fn remove(&self, id: u64) {
        let pending = self.lock().entries.remove(&id);
        if let Some(pending) = pending {
            pending.finish(Err(Error::new("Cancelled")));
        }
    }

    pub(crate) fn close(&self) {
        let pending = {
            let mut waiting = self.lock();
            waiting.closed = true;
            std::mem::take(&mut waiting.entries)
        };
        for (_, pending) in pending {
            pending.finish(Err(Error::new("Cancelled")));
        }
    }

    fn lock(&self) -> MutexGuard<'_, Waiting> {
        self.0
            .waiting
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

fn allocate(next: &AtomicU64) -> Result<u64> {
    next.try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .map(|previous| previous + 1)
        .map_err(|_| Error::new("ApprovalIdLimit"))
}
impl Pending {
    fn finish(self, result: Result<policy::Approval>) {
        // Do not let a woken worker finish and release its output before the
        // adapter has been told that this request is no longer pending.
        self.publication.mark(2);
        let _ = self.result.try_send(result);
    }
}
impl Publication {
    fn mark(&self, bit: u8) {
        if self.state.fetch_or(bit, Ordering::AcqRel) == 3 - bit
            && let Some(output) = self.output.upgrade()
        {
            // Resolution is best effort, including while another callback
            // unwinds. A broken resolution callback must not mask that error
            // or strand other approvals during cleanup.
            let _ = catch_unwind(AssertUnwindSafe(|| {
                output(Notice::Resolved { id: self.id })
            }));
        }
    }
}
impl Drop for ApprovalWait {
    fn drop(&mut self) {
        self.handle.remove(self.publication.id);
        self.publication.mark(1);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{policy::Approval, turn};
    use lh_core::conversation::AgentAction;
    use lh_testkit::HANG;
    use std::{sync::mpsc::TryRecvError, thread};

    fn request(id: &str) -> Request {
        Request::Agent(turn::AgentCall {
            tool_call_id: id.into(),
            action: AgentAction::Send {
                name: "child".into(),
                profile: Some("fixture".into()),
                prompt: format!("prompt for {id}"),
                input: Some("saved".into()),
            },
            description: format!("describe {id}"),
            output: Some(format!("output-{id}")),
        })
    }

    fn channel() -> (Arc<Output>, Receiver<Notice>) {
        let (sender, receiver) = mpsc::channel();
        let output: Arc<Output> =
            Arc::new(move |notice| sender.send(notice).map_err(|_| Error::new("OutputFailed")));
        (output, receiver)
    }

    #[test]
    fn ids_are_fresh_across_handles_and_allocation_never_wraps() {
        let (output, _) = channel();
        let first = Handle::new(&output);
        let second = Handle::new(&output);
        let a = first.register().unwrap();
        let b = first.register().unwrap();
        let c = second.register().unwrap();
        assert!(a.publication.id < b.publication.id);
        assert!(b.publication.id < c.publication.id);
        let next = AtomicU64::new(u64::MAX - 1);
        assert_eq!(allocate(&next).unwrap(), u64::MAX);
        for _ in 0..2 {
            assert_eq!(allocate(&next).unwrap_err().name(), "ApprovalIdLimit");
            assert_eq!(next.load(Ordering::Relaxed), u64::MAX);
        }
    }

    #[test]
    fn pending_limit_minus_one_limit_plus_one_and_reclaimed_slot() {
        let (output, notices) = channel();
        let handle = Handle::new(&output);
        let mut pending = Vec::new();
        for count in 1..=PENDING {
            let wait = handle.register().unwrap();
            wait.publication.mark(1);
            pending.push(wait);
            assert_eq!(handle.lock().entries.len(), count);
            if count == PENDING - 1 {
                assert_eq!(count, 64);
            }
        }
        let error = handle.register().err().unwrap();
        assert_eq!(error.name(), "ApprovalLimit");
        let error = handle
            .approve(
                &output,
                &request("overflow"),
                None,
                "ask",
                &Flag::new(false),
            )
            .unwrap_err();
        assert_eq!(error.name(), "ApprovalLimit");
        assert!(matches!(notices.try_recv(), Err(TryRecvError::Empty)));
        assert_eq!(handle.lock().entries.len(), PENDING);
        drop(pending.pop());
        assert_eq!(handle.lock().entries.len(), PENDING - 1);
        let replacement = handle.register().unwrap();
        assert_eq!(handle.lock().entries.len(), PENDING);
        drop(replacement);
        drop(pending);
        assert!(handle.lock().entries.is_empty());
        assert_eq!(notices.try_iter().count(), PENDING + 1);
    }

    #[test]
    fn reentrant_answers_are_request_bound_first_only_and_callbacks_hold_no_lock() {
        let slot = Arc::new(Mutex::new(None::<Handle>));
        let captured = Arc::new(Mutex::new(Vec::new()));
        let previous = Arc::new(Mutex::new(None::<u64>));
        let (owner, ids, prior) = (
            Arc::clone(&slot),
            Arc::clone(&captured),
            Arc::clone(&previous),
        );
        let output: Arc<Output> = Arc::new(move |notice| {
            let handle = owner.lock().unwrap().as_ref().unwrap().clone();
            assert!(handle.0.waiting.try_lock().is_ok());
            match notice {
                Notice::Approval {
                    id,
                    request: Request::Agent(call),
                    child,
                    why,
                } => {
                    assert_eq!(child.as_deref(), Some("child/nested"));
                    assert_eq!(why, "fixture rule");
                    assert_eq!(call.description, format!("describe {}", call.tool_call_id));
                    assert_eq!(call.output, Some(format!("output-{}", call.tool_call_id)));
                    assert_eq!(
                        call.action,
                        AgentAction::Send {
                            name: "child".into(),
                            profile: Some("fixture".into()),
                            prompt: format!("prompt for {}", call.tool_call_id),
                            input: Some("saved".into()),
                        }
                    );
                    if let Some(old) = prior.lock().unwrap().take() {
                        assert!(old < id);
                        assert!(!handle.answer(old, Approval::AllowOnce));
                    }
                    assert!(handle.answer(id, Approval::Deny));
                    assert!(!handle.answer(id, Approval::AllowOnce));
                    *prior.lock().unwrap() = Some(id);
                    ids.lock().unwrap().push((id, false));
                }
                Notice::Resolved { id } => {
                    assert!(!handle.answer(id, Approval::AllowOnce));
                    ids.lock().unwrap().push((id, true));
                }
                _ => panic!("unexpected notice"),
            }
            Ok(())
        });
        let handle = Handle::new(&output);
        *slot.lock().unwrap() = Some(handle.clone());
        for id in ["first", "second"] {
            assert_eq!(
                handle
                    .approve(
                        &output,
                        &request(id),
                        Some("child/nested"),
                        "fixture rule",
                        &Flag::new(false)
                    )
                    .unwrap(),
                Approval::Deny
            );
        }
        let ids = captured.lock().unwrap();
        assert_eq!(ids.len(), 4);
        assert_eq!(ids[0], (ids[1].0, false));
        assert!(ids[1].1);
        assert_eq!(ids[2], (ids[3].0, false));
        assert!(ids[3].1);
        assert!(handle.lock().entries.is_empty());
    }

    #[test]
    fn cancellation_after_an_answer_still_refuses_permission() {
        for child_only in [false, true] {
            let slot = Arc::new(Mutex::new(None::<Handle>));
            let flag = Arc::new(Flag::new(false));
            let (owner, child) = (Arc::clone(&slot), Arc::clone(&flag));
            let output: Arc<Output> = Arc::new(move |notice| {
                if let Notice::Approval { id, .. } = notice {
                    let handle = owner.lock().unwrap().as_ref().unwrap().clone();
                    assert!(handle.answer(id, Approval::AllowOnce));
                    if child_only {
                        child.store(true, Ordering::Relaxed);
                    } else {
                        handle.stop();
                    }
                    assert!(!handle.answer(id, Approval::AllowOnce));
                }
                Ok(())
            });
            let handle = Handle::new(&output);
            *slot.lock().unwrap() = Some(handle.clone());
            assert_eq!(
                handle
                    .approve(&output, &request("answered"), None, "ask", &flag)
                    .unwrap_err()
                    .name(),
                "Cancelled"
            );
            assert!(handle.lock().entries.is_empty());
            assert_eq!(handle.stopped(), !child_only);
        }
    }

    #[test]
    fn handle_answer_survives_resolution_errors() {
        let slot = Arc::new(Mutex::new(None::<Handle>));
        let owner = Arc::clone(&slot);
        let resolved = Arc::new(AtomicU64::new(0));
        let seen = Arc::clone(&resolved);
        let output: Arc<Output> = Arc::new(move |notice| {
            match notice {
                Notice::Approval { id, .. } => {
                    assert!(
                        owner
                            .lock()
                            .unwrap()
                            .as_ref()
                            .unwrap()
                            .answer(id, Approval::Deny)
                    );
                }
                Notice::Resolved { .. } => {
                    seen.fetch_add(1, Ordering::Relaxed);
                    return Err(Error::new("ResolutionFailed"));
                }
            }
            Ok(())
        });
        let handle = Handle::new(&output);
        *slot.lock().unwrap() = Some(handle.clone());
        assert_eq!(
            handle
                .approve(
                    &output,
                    &request("answered"),
                    None,
                    "ask",
                    &Flag::new(false)
                )
                .unwrap(),
            Approval::Deny
        );
        assert!(handle.lock().entries.is_empty());
        assert_eq!(resolved.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn concurrent_handle_answers_have_exactly_one_winner() {
        let (output, notices) = channel();
        let handle = Handle::new(&output);
        let wait = handle.register().unwrap();
        wait.publication.mark(1);
        let id = wait.publication.id;
        let ready = Arc::new(std::sync::Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (handle, ready) = (handle.clone(), Arc::clone(&ready));
                thread::spawn(move || {
                    ready.wait();
                    handle.answer(id, Approval::Deny)
                })
            })
            .collect();
        let winners = threads
            .into_iter()
            .map(|thread| usize::from(thread.join().unwrap()))
            .sum::<usize>();
        assert_eq!(winners, 1);
        assert_eq!(
            wait.result.recv_timeout(HANG).unwrap().unwrap(),
            Approval::Deny
        );
        assert!(
            matches!(notices.recv_timeout(HANG).unwrap(), Notice::Resolved { id: resolved } if id == resolved)
        );
        assert!(matches!(notices.try_recv(), Err(TryRecvError::Empty)));
        assert!(handle.lock().entries.is_empty());
    }

    #[test]
    fn callback_errors_remove_and_resolve_even_an_answered_waiter() {
        for answered in [false, true] {
            let slot = Arc::new(Mutex::new(None::<Handle>));
            let events = Arc::new(Mutex::new(Vec::new()));
            let (owner, seen) = (Arc::clone(&slot), Arc::clone(&events));
            let output: Arc<Output> = Arc::new(move |notice| match notice {
                Notice::Approval { id, .. } => {
                    seen.lock().unwrap().push((id, false));
                    if answered {
                        assert!(
                            owner
                                .lock()
                                .unwrap()
                                .as_ref()
                                .unwrap()
                                .answer(id, Approval::AllowOnce)
                        );
                    }
                    Err(Error::new("OutputFailed"))
                }
                Notice::Resolved { id } => {
                    seen.lock().unwrap().push((id, true));
                    Err(Error::new("ResolutionFailed"))
                }
            });
            let handle = Handle::new(&output);
            *slot.lock().unwrap() = Some(handle.clone());
            let error = handle
                .approve(&output, &request("gone"), None, "ask", &Flag::new(false))
                .unwrap_err();
            assert_eq!(error.name(), "OutputFailed");
            assert!(handle.lock().entries.is_empty());
            let events = events.lock().unwrap();
            assert_eq!(
                events.as_slice(),
                [(events[0].0, false), (events[0].0, true)]
            );
            assert!(!handle.answer(events[0].0, Approval::AllowOnce));
        }
    }

    #[test]
    fn cancellation_waits_to_publish_resolution_until_the_question_returns() {
        let slot = Arc::new(Mutex::new(None::<Handle>));
        let events = Arc::new(Mutex::new(Vec::new()));
        let (owner, seen) = (Arc::clone(&slot), Arc::clone(&events));
        let output: Arc<Output> = Arc::new(move |notice| {
            match notice {
                Notice::Approval { id, .. } => {
                    seen.lock().unwrap().push((id, false));
                    let handle = owner.lock().unwrap().as_ref().unwrap().clone();
                    handle.stop();
                    assert_eq!(seen.lock().unwrap().len(), 1);
                    assert!(!handle.answer(id, Approval::AllowOnce));
                }
                Notice::Resolved { id } => seen.lock().unwrap().push((id, true)),
            }
            Ok(())
        });
        let handle = Handle::new(&output);
        *slot.lock().unwrap() = Some(handle.clone());
        assert_eq!(
            handle
                .approve(
                    &output,
                    &request("cancelled"),
                    None,
                    "ask",
                    &Flag::new(false)
                )
                .unwrap_err()
                .name(),
            "Cancelled"
        );
        assert!(handle.lock().entries.is_empty());
        let events = events.lock().unwrap();
        assert_eq!(
            events.as_slice(),
            [(events[0].0, false), (events[0].0, true)]
        );
    }

    #[test]
    fn root_and_child_cancellation_unblock_a_waiting_approval() {
        for child_only in [false, true] {
            let (output, notices) = channel();
            let handle = Handle::new(&output);
            let flag = Arc::new(Flag::new(false));
            let (worker, child) = (handle.clone(), Arc::clone(&flag));
            let (ended, result) = mpsc::sync_channel(1);
            let thread = thread::spawn(move || {
                let result =
                    worker.approve(&output, &request("waiting"), Some("child"), "ask", &child);
                ended.send(result).unwrap();
            });
            let Notice::Approval { id, .. } = notices.recv_timeout(HANG).unwrap() else {
                panic!("expected question");
            };
            assert!(handle.lock().entries.contains_key(&id));
            if child_only {
                flag.store(true, Ordering::Relaxed);
            } else {
                handle.stop();
            }
            assert_eq!(
                result.recv_timeout(HANG).unwrap().unwrap_err().name(),
                "Cancelled"
            );
            thread.join().unwrap();
            assert!(
                matches!(notices.recv_timeout(HANG).unwrap(), Notice::Resolved { id: resolved } if id == resolved)
            );
            assert!(handle.lock().entries.is_empty());
            assert!(!handle.answer(id, Approval::AllowOnce));
            assert_eq!(handle.stopped(), !child_only);
        }
    }

    #[test]
    fn callback_panics_clean_up_and_resolution_panics_do_not_mask_them() {
        let resolutions = Arc::new(AtomicU64::new(0));
        let seen = Arc::clone(&resolutions);
        let output: Arc<Output> = Arc::new(move |notice| match notice {
            Notice::Approval { .. } => panic!("question panic"),
            Notice::Resolved { .. } => {
                seen.fetch_add(1, Ordering::Relaxed);
                panic!("resolution panic");
            }
        });
        let handle = Handle::new(&output);
        let panic = catch_unwind(AssertUnwindSafe(|| {
            handle.approve(&output, &request("panic"), None, "ask", &Flag::new(false))
        }))
        .unwrap_err();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"question panic"));
        assert_eq!(resolutions.load(Ordering::Relaxed), 1);
        assert!(handle.lock().entries.is_empty());
        assert!(handle.register().is_ok());
    }

    #[test]
    fn completion_clears_pending_and_a_stale_handle_cannot_stop_or_answer_the_next_run() {
        let (output, notices) = channel();
        let old = Handle::new(&output);
        let pending = old.register().unwrap();
        pending.publication.mark(1);
        let old_id = pending.publication.id;
        old.close();
        assert_eq!(
            pending
                .result
                .recv_timeout(HANG)
                .unwrap()
                .unwrap_err()
                .name(),
            "Cancelled"
        );
        assert!(old.lock().entries.is_empty());
        assert!(old.register().is_err());
        assert!(
            matches!(notices.recv_timeout(HANG).unwrap(), Notice::Resolved { id } if id == old_id)
        );
        let next = Handle::new(&output);
        let fresh = next.register().unwrap();
        assert!(fresh.publication.id > old_id);
        old.stop();
        assert!(!next.stopped());
        assert!(!old.answer(fresh.publication.id, Approval::AllowOnce));
        assert!(next.answer(fresh.publication.id, Approval::Deny));
        assert_eq!(
            fresh.result.recv_timeout(HANG).unwrap().unwrap(),
            Approval::Deny
        );
    }

    #[test]
    fn stopping_a_run_cancels_approvals_and_allows_join_without_the_control_lock() {
        let (output, notices) = channel();
        let handle = Handle::new(&output);
        let worker = handle.clone();
        let (ended, result) = mpsc::sync_channel(1);
        let thread = thread::spawn(move || {
            let result = worker.approve(&output, &request("owned"), None, "ask", &Flag::new(false));
            assert!(worker.0.waiting.try_lock().is_ok());
            ended.send(result).unwrap();
        });
        let Notice::Approval { id, .. } = notices.recv_timeout(HANG).unwrap() else {
            panic!("expected question");
        };
        handle.stop();
        thread.join().unwrap();
        assert!(handle.stopped());
        assert!(!handle.answer(id, Approval::AllowOnce));
        assert!(handle.lock().entries.is_empty());
        assert_eq!(
            result.recv_timeout(HANG).unwrap().unwrap_err().name(),
            "Cancelled"
        );
    }

    #[test]
    fn a_stale_handle_does_not_hold_output_open_after_the_worker() {
        let (output, notices) = channel();
        let handle = Handle::new(&output);
        drop(output);
        assert!(matches!(
            notices.try_recv(),
            Err(TryRecvError::Disconnected)
        ));
        handle.stop();
    }
}
