//! One in-process turn owner beneath the shared session authority. Output
//! callbacks publish to that authority without waiting for a view. This module
//! neither discovers owners nor exposes a control transport or approval deadline.
use crate::{
    cancel::{self, Flag},
    clock::Clock,
    config::Config,
    error::{Error, Result},
    mcp, policy,
    queue::Queue,
    session,
    turn::{self, Event, Request, Sink},
};
use std::{
    collections::BTreeMap,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicU8, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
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
    Event(Event),
    Approval {
        id: u64,
        request: Request,
        child: Option<String>,
        why: String,
        reply: SyncSender<policy::Approval>,
    },
    /// An approval is no longer answerable. Best effort, after its question
    /// callback returns, even if cancellation raced with publishing it.
    Resolved {
        id: u64,
    },
    Finished(Finished),
}

/// Reported only after `turn::run` releases the session writer lock.
pub struct Finished {
    pub result: Result<session::Outcome>,
    pub seen: Option<u64>,
    /// The captured `Record::Done`, never sent as an earlier Event notice.
    pub done: Option<Event>,
}

/// Called without control locks. The adapter owns delivery and backpressure;
/// dropping its receiver before dropping Owned must release blocked callbacks.
/// Resolved can run synchronously from handle operations, owner drop or unwind
/// cleanup. It must allow reentrancy and never block on its caller's consumer
/// or acquire a lock the caller holds. Other notices run on engine threads.
pub type Output = dyn Fn(Notice) -> Result<()> + Send + Sync;

pub struct Start {
    pub cfg: Config,
    pub path: PathBuf,
    pub sessions: Option<PathBuf>,
    pub origin: Option<session::Origin>,
    pub spawn: Arc<turn::Spawn>,
    pub interactive: bool,
    pub seen: Option<u64>,
    pub name: Option<String>,
    pub task: turn::Task,
    pub queue: Arc<Queue>,
    pub servers: Arc<mcp::Servers>,
    pub clock: Clock,
}

pub struct Owned {
    pub started: Instant,
    handle: Handle,
    thread: Option<JoinHandle<()>>,
}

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
    // Retain the receiver, not a sender: dropping the authority's reply
    // closes the request. Handle answers are arbitrated against that channel.
    reply: Receiver<policy::Approval>,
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
/// Close pending approvals even if the engine or adapter unwinds.
struct Cleanup(Handle);

impl Owned {
    pub fn start(start: Start, output: Arc<Output>) -> Result<Self> {
        let started = start.clock.now();
        let handle = Handle::new(&output);
        let running = handle.clone();
        let thread = thread::Builder::new().name("turn".into()).spawn(move || {
            let cleanup = Cleanup(running.clone());
            let Start {
                cfg,
                path,
                sessions,
                origin,
                spawn,
                interactive,
                mut seen,
                name,
                task,
                queue,
                servers,
                clock,
            } = start;
            let mut done = None;
            let mut emit = |event| {
                if matches!(&event, Event::Record(session::Record::Done { .. })) {
                    done = Some(event);
                    Ok(())
                } else {
                    output(Notice::Event(event))
                }
            };
            let mut approve = |request: &Request, why: &str| {
                running.approve(&output, request, None, why, &running.0.flag)
            };
            let result = turn::run(
                &cfg,
                &task,
                &path,
                name.as_deref(),
                &mut Sink {
                    origin,
                    spawn,
                    emit: &mut emit,
                    approve: interactive.then_some(&mut approve as &mut turn::Approve),

                    queued: Some(&queue),
                    servers: &servers,
                    sessions: sessions.as_deref(),
                    seen: seen.as_mut(),
                },
                &running.0.flag,
                &clock,
            );
            cleanup.0.close();
            let _ = output(Notice::Finished(Finished { result, seen, done }));
        })?;
        Ok(Self {
            started,
            handle,
            thread: Some(thread),
        })
    }

    /// Maintenance may join only after this says the worker has returned.
    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }
}
impl Drop for Owned {
    fn drop(&mut self) {
        self.handle.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Handle {
    fn new(output: &Arc<Output>) -> Self {
        Self(Arc::new(Shared {
            flag: Flag::new(false),
            waiting: Mutex::new(Waiting::default()),
            output: Arc::downgrade(output),
        }))
    }

    pub fn stop(&self) {
        self.0.flag.store(true, Ordering::Relaxed);
        self.close();
    }

    pub fn stopped(&self) -> bool {
        self.0.flag.load(Ordering::Relaxed)
    }

    /// First answer wins, including a UI answer already in its reply channel.
    /// A disconnected UI reply is cancellation, not permission to answer later.
    pub fn answer(&self, id: u64, choice: policy::Approval) -> bool {
        let (pending, result, accepted) = {
            let mut waiting = self.lock();
            let Some(pending) = waiting.entries.remove(&id) else {
                return false;
            };
            let (result, accepted) = if self.stopped() {
                (Err(Error::new("Cancelled")), false)
            } else {
                match pending.reply.try_recv() {
                    Ok(first) => (Ok(first), false),
                    Err(TryRecvError::Empty) => (Ok(choice), true),
                    Err(TryRecvError::Disconnected) => (Err(Error::new("Cancelled")), false),
                }
            };
            (pending, result, accepted)
        };
        pending.finish(result);
        accepted
    }

    fn approve(
        &self,
        output: &Arc<Output>,
        request: &Request,
        child: Option<&str>,
        why: &str,
        flag: &Flag,
    ) -> Result<policy::Approval> {
        cancel::check(flag)?;
        let (wait, reply) = self.register()?;
        let posted = output(Notice::Approval {
            id: wait.publication.id,
            request: request.clone(),
            child: child.map(str::to_owned),
            why: why.into(),
            reply,
        });
        wait.publication.mark(1);
        posted?;
        loop {
            cancel::check(&self.0.flag)?;
            cancel::check(flag)?;
            self.poll(wait.publication.id);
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

    fn register(&self) -> Result<(ApprovalWait, SyncSender<policy::Approval>)> {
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
        let (reply, receiver) = mpsc::sync_channel(1);
        let (result, received) = mpsc::sync_channel(1);
        waiting.entries.insert(
            id,
            Pending {
                reply: receiver,
                result,
                publication: Arc::clone(&publication),
            },
        );
        Ok((
            ApprovalWait {
                handle: self.clone(),
                publication,
                result: received,
            },
            reply,
        ))
    }

    /// Poll the UI channel without waiting under the control lock. Handle
    /// answers and cancellation wake the separate, single-use result channel.
    fn poll(&self, id: u64) {
        let ready = {
            let mut waiting = self.lock();
            let result = match waiting
                .entries
                .get(&id)
                .map(|pending| pending.reply.try_recv())
            {
                Some(Ok(choice)) => Ok(choice),
                Some(Err(TryRecvError::Disconnected)) => Err(Error::new("Cancelled")),
                _ => return,
            };
            waiting.entries.remove(&id).map(|pending| (pending, result))
        };
        if let Some((pending, result)) = ready {
            pending.finish(result);
        }
    }

    fn remove(&self, id: u64) {
        let pending = self.lock().entries.remove(&id);
        if let Some(pending) = pending {
            pending.finish(Err(Error::new("Cancelled")));
        }
    }

    fn close(&self) {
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
    next.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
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
impl Drop for Cleanup {
    fn drop(&mut self) {
        self.0.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{conversation::AgentAction, policy::Approval, test_support::HANG};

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
        let (a, _reply_a) = first.register().unwrap();
        let (b, _reply_b) = first.register().unwrap();
        let (c, _reply_c) = second.register().unwrap();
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
            let (wait, reply) = handle.register().unwrap();
            wait.publication.mark(1);
            pending.push((wait, reply));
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
        let previous = Arc::new(Mutex::new(None::<(u64, SyncSender<Approval>)>));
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
                    reply,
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
                    if let Some((old, stale)) = prior.lock().unwrap().take() {
                        assert!(old < id);
                        assert!(!handle.answer(old, Approval::AllowOnce));
                        assert!(stale.try_send(Approval::AllowOnce).is_err());
                    }
                    assert!(handle.answer(id, Approval::Deny));
                    assert!(!handle.answer(id, Approval::AllowOnce));
                    assert!(reply.try_send(Approval::AllowOnce).is_err());
                    *prior.lock().unwrap() = Some((id, reply));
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
    fn an_already_sent_ui_answer_beats_a_handle_answer() {
        let slot = Arc::new(Mutex::new(None::<Handle>));
        let owner = Arc::clone(&slot);
        let output: Arc<Output> = Arc::new(move |notice| {
            if let Notice::Approval { id, reply, .. } = notice {
                reply.send(Approval::Deny).unwrap();
                assert!(
                    !owner
                        .lock()
                        .unwrap()
                        .as_ref()
                        .unwrap()
                        .answer(id, Approval::AllowOnce)
                );
                assert!(reply.try_send(Approval::AllowOnce).is_err());
            }
            Ok(())
        });
        let handle = Handle::new(&output);
        *slot.lock().unwrap() = Some(handle.clone());
        assert_eq!(
            handle
                .approve(&output, &request("ui"), None, "ask", &Flag::new(false))
                .unwrap(),
            Approval::Deny
        );
        assert!(handle.lock().entries.is_empty());
    }

    #[test]
    fn the_waiter_takes_a_ui_answer_and_resolution_errors_do_not_mask_it() {
        let resolved = Arc::new(AtomicU64::new(0));
        let seen = Arc::clone(&resolved);
        let output: Arc<Output> = Arc::new(move |notice| {
            match notice {
                Notice::Approval { reply, .. } => reply.send(Approval::Deny).unwrap(),
                Notice::Resolved { .. } => {
                    seen.fetch_add(1, Ordering::Relaxed);
                    return Err(Error::new("ResolutionFailed"));
                }
                _ => panic!("unexpected notice"),
            }
            Ok(())
        });
        let handle = Handle::new(&output);
        assert_eq!(
            handle
                .approve(&output, &request("ui-only"), None, "ask", &Flag::new(false))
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
        let (wait, _reply) = handle.register().unwrap();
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
    fn callback_errors_and_ui_disconnect_remove_and_resolve_the_waiter() {
        for failed in [false, true] {
            let events = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&events);
            let output: Arc<Output> = Arc::new(move |notice| {
                match notice {
                    Notice::Approval { id, .. } => {
                        seen.lock().unwrap().push((id, false));
                        if failed {
                            return Err(Error::new("OutputFailed"));
                        }
                        // Drop the UI sender without answering.
                    }
                    Notice::Resolved { id } => {
                        seen.lock().unwrap().push((id, true));
                        return Err(Error::new("ResolutionFailed"));
                    }
                    _ => panic!("unexpected notice"),
                }
                Ok(())
            });
            let handle = Handle::new(&output);
            let error = handle
                .approve(&output, &request("gone"), None, "ask", &Flag::new(false))
                .unwrap_err();
            assert_eq!(
                error.name(),
                if failed { "OutputFailed" } else { "Cancelled" }
            );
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
                Notice::Approval { id, reply, .. } => {
                    seen.lock().unwrap().push((id, false));
                    let handle = owner.lock().unwrap().as_ref().unwrap().clone();
                    handle.stop();
                    assert_eq!(seen.lock().unwrap().len(), 1);
                    assert!(!handle.answer(id, Approval::AllowOnce));
                    assert!(reply.try_send(Approval::AllowOnce).is_err());
                }
                Notice::Resolved { id } => seen.lock().unwrap().push((id, true)),
                _ => panic!("unexpected notice"),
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
            let Notice::Approval { id, reply, .. } = notices.recv_timeout(HANG).unwrap() else {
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
            assert!(reply.try_send(Approval::AllowOnce).is_err());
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
            _ => panic!("unexpected notice"),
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
        let (pending, reply) = old.register().unwrap();
        pending.publication.mark(1);
        let old_id = pending.publication.id;
        old.close();
        assert!(old.lock().entries.is_empty());
        assert!(old.register().is_err());
        assert!(
            matches!(notices.recv_timeout(HANG).unwrap(), Notice::Resolved { id } if id == old_id)
        );
        assert!(reply.try_send(Approval::AllowOnce).is_err());
        let next = Handle::new(&output);
        let (fresh, _reply) = next.register().unwrap();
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
    fn owned_drop_cancels_approvals_and_joins_without_holding_the_control_lock() {
        let (output, notices) = channel();
        let handle = Handle::new(&output);
        let worker = handle.clone();
        let (ended, result) = mpsc::sync_channel(1);
        let thread = thread::spawn(move || {
            let result = worker.approve(&output, &request("owned"), None, "ask", &Flag::new(false));
            assert!(worker.0.waiting.try_lock().is_ok());
            ended.send(result).unwrap();
        });
        let owned = Owned {
            started: Clock::test(None).now(),
            handle: handle.clone(),
            thread: Some(thread),
        };
        let Notice::Approval { reply, .. } = notices.recv_timeout(HANG).unwrap() else {
            panic!("expected question");
        };
        drop(owned);
        assert!(handle.stopped());
        assert!(handle.lock().entries.is_empty());
        assert_eq!(
            result.recv_timeout(HANG).unwrap().unwrap_err().name(),
            "Cancelled"
        );
        assert!(reply.try_send(Approval::AllowOnce).is_err());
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
