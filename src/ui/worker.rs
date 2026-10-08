//! The turn's thread, and the channel its events and questions come back on.
use super::input::{Code, Input, Keys};
use crate::{
    cancel::{self, Flag},
    clock::Clock,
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
    pub(super) fn start(
        cfg: Config,
        path: PathBuf,
        task: Task,
        queue: Arc<Queue>,
        clock: Clock,
    ) -> Result<Self> {
        let (sender, receiver) = mpsc::sync_channel(8);
        let flag = Arc::new(Flag::new(false));
        let cancel = flag.clone();
        let started = clock.now();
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
                &clock,
            );
            // Completion does not depend on the flag. Dropping the receiver
            // releases a blocked sender before the worker is joined.
            let _ = sender.send(Message::Finished(result));
        })?;
        Ok(Self {
            started,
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

/// An approval key counts only after this long without other input, so
/// typing that was meant for the prompt cannot answer.
const GUARD: Duration = Duration::from_millis(400);

/// A call waiting for its answer.
pub(super) struct Asking {
    pub(super) reply: SyncSender<Approval>,
    /// When an approval key starts to count.
    ready: Instant,
}
/// What one input does to a waiting call.
#[derive(Debug, PartialEq)]
pub(super) enum Answer {
    Choose(Approval),
    /// Refuse the call and cancel the turn.
    Cancel,
    Quit,
    /// Not an answer: wait for the next input.
    Wait,
}
impl Asking {
    pub(super) fn new(reply: SyncSender<Approval>, now: Instant) -> Self {
        Self {
            reply,
            ready: now + GUARD,
        }
    }
    /// What `input`, read at `now`, means. Any input that is not an answer,
    /// pasted text included, restarts the guard.
    pub(super) fn answer(&mut self, input: &Input, now: Instant) -> Answer {
        if let Input::Key(key) = input {
            let control = key.control;
            let ready = !control && !key.alt && now >= self.ready;
            match key.code {
                Code::Char('d') if control => return Answer::Quit,
                Code::Char('c') if control => return Answer::Cancel,
                Code::Esc => return Answer::Cancel,
                Code::Char('y') if ready => return Answer::Choose(Approval::AllowOnce),
                Code::Char('n') if ready => return Answer::Choose(Approval::Deny),
                _ => {}
            }
        }
        self.ready = now + GUARD;
        Answer::Wait
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::input::Key;

    #[test]
    fn an_approval_key_counts_only_after_a_quiet_guard() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let key = |ch| Input::Key(Key::new(Code::Char(ch)));
        let (reply, _receiver) = mpsc::sync_channel(1);
        let mut asking = Asking::new(reply, at(0));
        // Too soon: typing meant for the prompt does not answer.
        assert_eq!(asking.answer(&key('y'), at(399)), Answer::Wait);
        // Each input restarts the guard, a paste too.
        assert_eq!(asking.answer(&key('n'), at(700)), Answer::Wait);
        let paste = Input::Paste(Some("y".into()));
        assert_eq!(asking.answer(&paste, at(1100)), Answer::Wait);
        assert_eq!(asking.answer(&key('y'), at(1499)), Answer::Wait);
        assert_eq!(
            asking.answer(&key('n'), at(1899)),
            Answer::Choose(Approval::Deny)
        );
        assert_eq!(
            asking.answer(&key('y'), at(5000)),
            Answer::Choose(Approval::AllowOnce)
        );
        // Other keys wait; a modifier never answers.
        assert_eq!(asking.answer(&key('x'), at(9000)), Answer::Wait);
        let mut alt = Key::new(Code::Char('y'));
        alt.alt = true;
        assert_eq!(asking.answer(&Input::Key(alt), at(20_000)), Answer::Wait);
        // Cancel and quit need no wait.
        assert_eq!(
            asking.answer(&Input::Key(Key::new(Code::Esc)), at(20_001)),
            Answer::Cancel
        );
        let mut control = |ch| {
            let mut key = Key::new(Code::Char(ch));
            key.control = true;
            asking.answer(&Input::Key(key), at(20_002))
        };
        assert_eq!(control('c'), Answer::Cancel);
        assert_eq!(control('d'), Answer::Quit);
    }
}
