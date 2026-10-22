//! The turn's thread, and the channel its events and questions come back on.
use super::{
    input::{Code, Input, Keys},
    state::State,
};
use crate::{
    cancel::{self, Flag},
    clock::Clock,
    config::Config,
    error::{Error, Result},
    mcp::Servers,
    policy::Approval,
    queue::Queue,
    session::{self, Outcome},
    turn::{self, Ask, Event as TurnEvent, Request, Sink, Task},
    usage::UsageTotal,
};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::Ordering,
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub(super) enum Message {
    Event(TurnEvent),
    /// A call to ask about, the child that makes it if not the session
    /// itself, the rule that asks, and where the answer goes.
    Approval(Request, Option<String>, String, SyncSender<Approval>),
    /// How the turn ended, the log length it left, and what the session's
    /// children spent, read here so the screen does not wait on their logs.
    Finished(Result<Outcome>, Option<u64>, UsageTotal),
}
pub(super) struct Worker {
    pub(super) started: Instant,
    pub(super) receiver: Option<Receiver<Message>>,
    cancel: Arc<Flag>,
    thread: Option<JoinHandle<()>>,
    /// A message taken while the terminal was lent, which needs it.
    held: Option<Message>,
}
impl Worker {
    /// Run `task` in the session at `path`, whose log the user saw `seen`
    /// bytes of, if known.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start(
        cfg: Config,
        path: PathBuf,
        sessions: PathBuf,
        mut seen: Option<u64>,
        name: Option<String>,
        task: Task,
        queue: Arc<Queue>,
        (servers, clock): (Arc<Servers>, Clock),
    ) -> Result<Self> {
        let (sender, receiver) = mpsc::sync_channel(8);
        let flag = Arc::new(Flag::new(false));
        let cancel = flag.clone();
        let started = clock.now();
        // Children ask on the same channel, in the order they come.
        let asks = sender.clone();
        let ask: Arc<Ask> = Arc::new(
            move |label: &str, request: &Request, why: &str, flag: &Flag| {
                await_approval(&asks, request, Some(label), why, flag)
            },
        );
        let thread = thread::Builder::new().name("turn".into()).spawn(move || {
            let result = turn::run(
                &cfg,
                &task,
                &path,
                name.as_deref(),
                &mut Sink {
                    origin: None,
                    emit: &mut |event| post(&sender, Message::Event(event)),
                    approve: Some(&mut |request, why| {
                        await_approval(&sender, request, None, why, &flag)
                    }),
                    ask: Some(ask),
                    queued: Some(&queue),
                    servers: &servers,
                    sessions: Some(&sessions),
                    seen: seen.as_mut(),
                },
                &flag,
                &clock,
            );
            let children = session::spent(&path, &cancel::CANCELLED);
            // Completion does not depend on the flag. Dropping the receiver
            // releases a blocked sender before the worker is joined.
            let _ = sender.send(Message::Finished(result, seen, children));
        })?;
        Ok(Self {
            started,
            receiver: Some(receiver),
            cancel,
            thread: Some(thread),
            held: None,
        })
    }
    /// The next message, if one has come.
    pub(super) fn next(&mut self) -> std::result::Result<Message, TryRecvError> {
        match self.held.take() {
            Some(message) => Ok(message),
            None => self.receiver.as_ref().unwrap().try_recv(),
        }
    }
    /// While another program has the terminal, the turn goes on: apply its
    /// events, waiting a frame for one. False once a message needs the
    /// terminal, which is held for `next`, or the turn is gone.
    pub(super) fn idle(&mut self, state: &mut State) -> bool {
        if self.held.is_some() {
            return false;
        }
        match self
            .receiver
            .as_ref()
            .unwrap()
            .recv_timeout(Duration::from_millis(16))
        {
            Ok(Message::Event(event)) => state.update(event),
            Ok(message) => {
                self.held = Some(message);
                return false;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return false,
        }
        true
    }
    pub(super) fn stop(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
    pub(super) fn stopped(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
    /// Input queued before a question is not an answer to it: drop it, but
    /// honor a cancel key. Bounded; never drains forever. True on a flood.
    pub(super) fn discard_input(&self, keys: &mut Keys) -> Result<bool> {
        for _ in 0..64 {
            match keys.read(Duration::ZERO)? {
                None => return Ok(false),
                Some(Input::Key(key))
                    if key.code == Code::Esc || (key.code == Code::Char('c') && key.control) =>
                {
                    self.stop();
                }
                Some(_) => {}
            }
        }
        let flood = keys.read(Duration::ZERO)?.is_some();
        if flood {
            self.stop();
        }
        Ok(flood)
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
        self.receiver.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
/// Blocks while the UI is behind; fails once it is gone.
fn post(sender: &SyncSender<Message>, message: Message) -> Result<()> {
    sender.send(message).map_err(|_| Error::new("OutputFailed"))
}
fn await_approval(
    sender: &SyncSender<Message>,
    request: &Request,
    label: Option<&str>,
    why: &str,
    flag: &Flag,
) -> Result<Approval> {
    cancel::check(flag)?;
    // A fresh, single-use reply channel binds this answer to this request.
    // Closing it, closing the UI, or cancellation never implies permission.
    let (reply, receiver) = mpsc::sync_channel(1);
    post(
        sender,
        Message::Approval(request.clone(), label.map(str::to_owned), why.into(), reply),
    )?;
    loop {
        cancel::check(flag)?;
        match receiver.recv_timeout(Duration::from_millis(33)) {
            Ok(choice) => {
                cancel::check(flag)?;
                return Ok(choice);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err(Error::new("Cancelled")),
        }
    }
}
