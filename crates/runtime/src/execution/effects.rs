//! One bounded foreground effect worker handles every effect. It never receives
//! History, a journal, a view controller or an engine callback. Raw transport
//! backpressure is separate from the admission and control wake; the session thread
//! alone decodes and writes.
use super::{ActiveFlag, Connection};
use lh_core::error::{Error, Result};
use lh_core::lock;
use lh_core::wire::stream::Head;
use lh_host::{cancel::Flag, http::Request};
use std::sync::atomic::Ordering;
use std::{
    collections::VecDeque,
    io::Read,
    sync::{
        Arc, Condvar, Mutex,
        mpsc::{SyncSender, sync_channel},
    },
    thread::Scope,
};

/// What an attempt's producer gave: its head, then bytes, then its end.
pub(super) enum Fact {
    Head(Head),
    Bytes(Vec<u8>),
    End,
}
const CHUNKS: usize = 8;
const CHUNK: usize = 8 * 1024;
#[derive(Default)]
struct State {
    facts: VecDeque<Result<Fact>>,
    abandoned: bool,
    finished: bool,
    #[cfg(test)]
    producer_waiting: bool,
}
#[derive(Default)]
pub(super) struct Raw {
    state: Mutex<State>,
    cancelled: Flag,
    changed: Condvar,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}
impl Raw {
    fn push(&self, fact: Result<Fact>) -> bool {
        let mut state = lock(&self.state);
        while state.facts.len() == CHUNKS && !state.abandoned {
            #[cfg(test)]
            {
                state.producer_waiting = true;
                self.changed.notify_all();
            }
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(|error| error.into_inner());
            #[cfg(test)]
            {
                state.producer_waiting = false;
            }
        }
        if state.abandoned {
            return false;
        }
        state.facts.push_back(fact);
        drop(state);
        self.notify();
        true
    }
    fn finish(&self) {
        lock(&self.state).finished = true;
        self.notify();
    }
    fn notify(&self) {
        self.changed.notify_all();
        if let Some(wake) = &self.wake {
            wake();
        }
    }
    pub(super) fn poll(&self) -> Option<Result<Fact>> {
        let mut state = lock(&self.state);
        let fact = state
            .facts
            .pop_front()
            .or_else(|| state.finished.then_some(Ok(Fact::End)));
        drop(state);
        self.changed.notify_all();
        fact
    }
    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let mut state = lock(&self.state);
        state.abandoned = true;
        state.facts.clear();
        drop(state);
        self.changed.notify_all();
    }
    /// Test synchronization observes the actual producer wait under its mutex,
    /// not merely that a peer wrote enough bytes to a socket.
    #[cfg(test)]
    pub(super) fn wait_full(&self) {
        let mut state = lock(&self.state);
        while !(state.producer_waiting && state.facts.len() == CHUNKS) {
            let (next, timeout) = self.changed.wait_timeout(state, lh_testkit::HANG).unwrap();
            assert!(
                !timeout.timed_out(),
                "producer never blocked on the full raw queue"
            );
            state = next;
        }
    }
    pub(super) fn wait(&self) {
        let mut state = lock(&self.state);
        while state.facts.is_empty() && !state.finished {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(|error| error.into_inner());
        }
    }
}
/// Only the engine owns this end: a producer's Arc must not keep an abandoned
/// bounded queue alive while the enclosing thread scope joins.
pub(super) struct Consumer(Arc<Raw>);
impl std::ops::Deref for Consumer {
    type Target = Raw;
    fn deref(&self) -> &Raw {
        &self.0
    }
}
impl Drop for Consumer {
    fn drop(&mut self) {
        self.0.cancel();
    }
}
/// A task keeps the current native run flag, and this guard signals it before the
/// scope joins on unwind, including the first credential wait before a Turn exists.
pub(super) struct CancelOnUnwind<'a>(pub(crate) &'a Flag);
impl Drop for CancelOnUnwind<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.store(true, Ordering::Release);
        }
    }
}
struct PostJob<'a> {
    connection: Arc<Connection>,
    endpoint: String,
    bytes: Vec<u8>,
    headers: Vec<(String, String)>,
    chatgpt: bool,
    flag: ActiveFlag<'a>,
    raw: Arc<Raw>,
}
enum Job<'a> {
    Post(PostJob<'a>),
    Task(Box<dyn FnOnce() + Send + 'a>),
}
pub(super) struct Pending<T> {
    state: Arc<PendingState<T>>,
}
struct PendingState<T> {
    result: Mutex<Option<Result<T>>>,
    changed: Condvar,
}
impl<T> Pending<T> {
    pub(super) fn poll(&self) -> Option<Result<T>> {
        lock(&self.state.result).take()
    }
    pub(super) fn wait(&self) {
        let mut result = lock(&self.state.result);
        while result.is_none() {
            result = self
                .state
                .changed
                .wait(result)
                .unwrap_or_else(|error| error.into_inner());
        }
    }
}
pub(super) struct Effects<'a> {
    send: SyncSender<Job<'a>>,
}
impl<'scope> Effects<'scope> {
    pub(super) fn new<'env>(scope: &'scope Scope<'scope, 'env>) -> Result<Self> {
        let (send, receive) = sync_channel::<Job<'scope>>(1);
        std::thread::Builder::new()
            .name("session-effect".into())
            .spawn_scoped(scope, move || {
                while let Ok(job) = receive.recv() {
                    let Job::Post(job) = job else {
                        if let Job::Task(run) = job {
                            run();
                        }
                        continue;
                    };
                    let raw = job.raw.clone();
                    let result =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| post(job)));
                    if result.is_err() {
                        let _ = raw.push(Err(Error::new("RuntimeEffectFailed")));
                    }
                    raw.finish();
                }
            })?;
        Ok(Self { send })
    }
    pub(super) fn task<T: Send + 'scope>(
        &self,
        run: impl FnOnce() -> T + Send + 'scope,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Pending<T>> {
        let state = Arc::new(PendingState {
            result: Mutex::new(None),
            changed: Condvar::new(),
        });
        let finished = state.clone();
        self.send
            .try_send(Job::Task(Box::new(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
                    .map_err(|_| Error::new("RuntimeEffectFailed"));
                *lock(&finished.result) = Some(result);
                finished.changed.notify_all();
                if let Some(wake) = wake {
                    wake();
                }
            })))
            .map_err(|_| Error::new("RuntimeEffectBusy"))?;
        Ok(Pending { state })
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) fn post(
        &self,
        connection: Arc<Connection>,
        endpoint: &str,
        bytes: &[u8],
        headers: Vec<(String, String)>,
        chatgpt: bool,
        flag: ActiveFlag<'scope>,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Consumer> {
        let raw = Arc::new(Raw {
            wake,
            ..Raw::default()
        });
        self.send
            .try_send(Job::Post(PostJob {
                connection,
                endpoint: endpoint.into(),
                bytes: bytes.to_vec(),
                headers,
                chatgpt,
                flag,
                raw: raw.clone(),
            }))
            .map_err(|_| Error::new("RuntimeEffectBusy"))?;
        Ok(Consumer(raw))
    }
}
fn post(job: PostJob<'_>) {
    let result = job.connection.client.post_cancellable(
        &job.endpoint,
        Request {
            body: &job.bytes,
            headers: &job.headers,
            timeout_ms: lh_config::settings::IDLE_TIMEOUT_S * 1000,
            response_limit: lh_engine::stream::STREAM_LIMIT,
            ..Request::default()
        },
        &job.flag,
        &job.raw.cancelled,
    );
    let mut response = match result {
        Ok(response) => response,
        Err(error) => {
            let _ = job.raw.push(Err(error));
            return;
        }
    };
    if !job.raw.push(Ok(Fact::Head(Head {
        status: response.status,
        event_stream: response.event_stream,
        retry_after: response.retry_after,
        request_id: response.request_id.clone(),
        affinity: job
            .chatgpt
            .then(|| response.codex_turn_state.clone())
            .flatten(),
    }))) {
        return;
    }
    loop {
        let mut bytes = vec![0; CHUNK];
        match response.read(&mut bytes) {
            Ok(0) => break,
            Ok(n) => {
                bytes.truncate(n);
                if !job.raw.push(Ok(Fact::Bytes(bytes))) {
                    break;
                }
            }
            Err(error) => {
                let _ = job.raw.push(Err(error.into()));
                break;
            }
        }
    }
}
