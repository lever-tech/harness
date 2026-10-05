//! The turn's thread, and the channel its events and questions come back on.
use super::input::{Code, Input, Keys};
use crate::{
    cancel::{self, Flag},
    config::Config,
    error::{Error, Result},
    executor::ShellCall,
    policy::Approval,
    queue::Queue,
    turn::{self, Event as TurnEvent, Outcome, Sink, Task},
};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::Ordering,
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub(super) enum Message {
    Event(TurnEvent),
    Approval(ShellCall, SyncSender<Approval>),
    Finished(Result<Outcome>),
}
pub(super) struct Worker {
    pub(super) started: Instant,
    pub(super) receiver: Option<Receiver<Message>>,
    cancel: Arc<Flag>,
    thread: Option<JoinHandle<()>>,
    /// The call waiting for an answer.
    pub(super) asking: Option<Asking>,
}
impl Worker {
    pub(super) fn start(cfg: Config, path: PathBuf, task: Task, queue: Arc<Queue>) -> Result<Self> {
        let (sender, receiver) = mpsc::sync_channel(8);
        let flag = Arc::new(Flag::new(false));
        let cancel = flag.clone();
        let thread = thread::Builder::new().name("turn".into()).spawn(move || {
            let result = turn::run(
                &cfg,
                &task,
                &path,
                &mut Sink {
                    emit: &mut |event| post(&sender, Message::Event(event)),
                    approve: Some(&mut |request| await_approval(&sender, request, &flag)),
                    queued: Some(&queue),
                },
                &flag,
            );
            // Completion does not depend on the flag. Dropping the receiver
            // releases a blocked sender before the worker is joined.
            let _ = sender.send(Message::Finished(result));
        })?;
        Ok(Self {
            started: Instant::now(),
            receiver: Some(receiver),
            cancel,
            thread: Some(thread),
            asking: None,
        })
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
    request: &ShellCall,
    flag: &Flag,
) -> Result<Approval> {
    cancel::check(flag)?;
    // A fresh, single-use reply channel binds this answer to this request.
    // Closing it, closing the UI, or cancellation never implies permission.
    let (reply, receiver) = mpsc::sync_channel(1);
    post(sender, Message::Approval(request.clone(), reply))?;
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

pub(super) struct Asking {
    pub(super) reply: SyncSender<Approval>,
    pub(super) ready: Instant,
}
