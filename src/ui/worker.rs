//! A terminal view of the private shared-session authority. Dropping this
//! adapter detaches the view; only an explicit stop cancels accepted work.
#[cfg(test)]
use super::input::Code;
use super::{
    input::{Input, Keys},
    state::State,
};
use crate::{
    runtime,
    turn::{Event, Task},
};
use lh_core::authority::Question;
use lh_core::error::{Error, Result};
use lh_core::policy::Approval;
use lh_host::client::{Admit, Client, Stop};
use lh_host::{
    cancel::Flag,
    clock::{Clock, Wake},
    config::Config,
    file, session,
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub(super) enum Message {
    Event(Seen),
    Approval(Question),
    Resolved(u64, u64),
    Resync,
    Returned(Vec<runtime::Returned>),
    Pending(Vec<runtime::Receipt>, u64),
    Observed(Option<u64>, u64),
    Finished(runtime::Failure),
    Spending(session::spending::Snapshot),
    Warming(lh_core::warming::Status),
    /// Whether the session's log is faulted, when that changes.
    LogFailed(bool),
    Failed(Error),
    /// The runtime stopped answering: the view reconnects.
    Lost(Error),
}
pub(super) struct Worker {
    pub(super) started: Instant,
    pub(super) receiver: Option<Receiver<Message>>,
    client: Arc<Mutex<Client>>,
    running: Arc<AtomicU64>,
    observed: Option<u64>,
    admitted: Arc<AtomicU64>,
    queued: BTreeMap<u64, (runtime::Receipt, String)>,
    cancelled: Flag,
    seen: Arc<AtomicU64>,
    stop_reader: Arc<Flag>,
    thread: Option<JoinHandle<()>>,
    held: Option<Message>,
    clock: Clock,
    /// The last ticket a finished round of the reader began after: each
    /// round posts all it found before it counts. A test asks for a ticket
    /// and waits for a round that began after it, not for time to pass.
    #[cfg(test)]
    rounds: Arc<AtomicU64>,
    /// The tickets tests asked for; a new one makes the reader ask the
    /// runtime again at once.
    #[cfg(test)]
    asked: Arc<AtomicU64>,
    /// The watch answers the reader took: an idle view takes none.
    #[cfg(test)]
    watched: Arc<AtomicU64>,
}
impl Worker {
    /// A view of the session at `path`. Its reader waits on the runtime's
    /// watch and pokes `wake` once it has posted what changed.
    pub(super) fn connect(
        cfg: &Config,
        path: &Path,
        sessions: &Path,
        seen: Option<u64>,
        name: Option<&str>,
        clock: Clock,
        wake: Arc<Wake>,
    ) -> Result<Self> {
        let client = Client::open(
            cfg,
            path,
            sessions,
            name,
            clock.clone(),
            crate::runtime::START,
        )?;
        let initial_run = client.current_run().unwrap_or(0);
        let incarnation = client.incarnation.clone();
        let watcher = client.clone();
        let client = Arc::new(Mutex::new(client));
        let running = Arc::new(AtomicU64::new(initial_run));
        let admitted = Arc::new(AtomicU64::new(0));
        let admission = Arc::clone(&admitted);
        let seen = Arc::new(AtomicU64::new(seen.unwrap_or(0)));
        let stop_reader = Arc::new(Flag::new(false));
        let (channel, receiver) = mpsc::sync_channel(8);
        let stop = Arc::clone(&stop_reader);
        let accounting = path.to_owned();
        let seen_path = path.to_owned();
        let start = seen.load(Ordering::Relaxed);
        #[cfg(test)]
        let (rounds, asked, watched) = (
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
        );
        #[cfg(test)]
        let (finished, wanted, answers) = (
            Arc::clone(&rounds),
            Arc::clone(&asked),
            Arc::clone(&watched),
        );
        let thread = thread::Builder::new()
            .name("session-view".into())
            .spawn(move || {
                let outbox = Outbox { channel, wake };
                let mut spending = session::spending::Spending::new(&accounting);
                // What the view was last told: only a change is news.
                let mut spent = None;
                // The session's two files, read here instead of through the
                // ring: its log for what is durable, its live file for what a
                // turn reports while it runs.
                // The foreground has already replayed what it shows; this
                // reader needs the interval after it, so at zero it reads the
                // header and goes on rather than asking for the whole log.
                let mut files = Files::new(&seen_path, start);
                let mut since = 0;
                while !stop.load(Ordering::Relaxed) {
                    #[cfg(test)]
                    let ticket = wanted.load(Ordering::SeqCst);
                    // Admission and observed busy state change together. A
                    // status names the admissions it predates, so the
                    // foreground never applies it over a newer submit.
                    let before = admission.load(Ordering::Relaxed);
                    let watch = watcher.watch(since, true);
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let (version, status) = match watch {
                        Ok(watched) => watched,
                        Err(error) => {
                            let _ = post(&outbox, Message::Lost(error));
                            break;
                        }
                    };
                    #[cfg(test)]
                    answers.fetch_add(1, Ordering::SeqCst);
                    // An admission made meanwhile may be newer than this
                    // status: the next watch answers at once.
                    since = match admission.load(Ordering::Relaxed) == before {
                        true => version,
                        false => 0,
                    };
                    #[cfg(test)]
                    if wanted.load(Ordering::SeqCst) != ticket {
                        since = 0;
                    }
                    // The children's spending changes with the session: each
                    // of their changes reaches this view's watch too.
                    let read = files
                        .read(&outbox, &incarnation, status, before)
                        .and_then(|()| {
                            let snapshot = spending.update(&stop);
                            if spent.as_ref() == Some(&snapshot) {
                                return Ok(());
                            }
                            spent = Some(snapshot.clone());
                            post(&outbox, Message::Spending(snapshot))
                        });
                    if let Err(error) = read {
                        let _ = post(&outbox, Message::Failed(error));
                        break;
                    }
                    #[cfg(test)]
                    finished.store(ticket, Ordering::SeqCst);
                    outbox.wake.poke();
                }
                outbox.wake.poke();
            })?;
        Ok(Self {
            started: clock.now(),
            receiver: Some(receiver),
            client,
            running,
            observed: (initial_run != 0).then_some(initial_run),
            admitted,
            queued: BTreeMap::new(),
            cancelled: Flag::new(false),
            seen,
            stop_reader,
            thread: Some(thread),
            held: None,
            clock,
            #[cfg(test)]
            rounds,
            #[cfg(test)]
            asked,
            #[cfg(test)]
            watched,
        })
    }
    pub(super) fn running(&self) -> bool {
        self.running.load(Ordering::Relaxed) != 0
    }
    /// The run this view knows is live, as the authority last said and as a
    /// turn's own end report corrects it.
    pub(super) fn live(&self) -> Option<u64> {
        Some(self.running.load(Ordering::Relaxed)).filter(|run| *run != 0)
    }
    pub(super) fn run(&self) -> Option<u64> {
        self.observed
    }
    /// Applied by the foreground, never by the polling thread. `through` is
    /// the admission the poll predates, so a poll older than our own accepted
    /// action cannot erase that action's target or hide that it runs.
    pub(super) fn observe(&mut self, run: Option<u64>, through: u64) {
        if through >= self.admitted.load(Ordering::Relaxed) {
            if self.observed != run {
                self.cancelled.store(false, Ordering::Relaxed);
            }
            self.observed = run;
            self.running.store(run.unwrap_or(0), Ordering::Relaxed);
        }
    }
    /// This run is over, whatever a poll that predates our own admission
    /// said. The next poll names what runs now, if anything.
    pub(super) fn finished(&mut self, run: u64) {
        if self.observed == Some(run) {
            self.observed = None;
        }
        if self.running.load(Ordering::Relaxed) == run {
            self.running.store(0, Ordering::Relaxed);
        }
    }
    /// The count [`rounds`](Self::rounds) reaches once a round that began
    /// after this call has posted all it found. The watch it waits on is
    /// answered at once.
    #[cfg(test)]
    pub(super) fn fresh(&self) -> u64 {
        let ticket = self.asked.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.client.lock().unwrap_or_else(|e| e.into_inner()).wake();
        ticket
    }
    /// Tell every view of the session about a change this one made itself.
    /// A runtime that cannot be asked is noticed by the reader.
    pub(super) fn wake(&self) {
        let _ = self.client.lock().unwrap_or_else(|e| e.into_inner()).wake();
    }
    /// The last ticket a finished round began after.
    #[cfg(test)]
    pub(super) fn rounds(&self) -> u64 {
        self.rounds.load(Ordering::SeqCst)
    }
    /// The watch answers the reader took.
    #[cfg(test)]
    pub(super) fn watched(&self) -> u64 {
        self.watched.load(Ordering::SeqCst)
    }
    pub(super) fn seen(&self) -> u64 {
        self.seen.load(Ordering::Relaxed)
    }
    pub(super) fn rendered(&self, end: Option<u64>) {
        if let Some(end) = end {
            self.seen.fetch_max(end, Ordering::Relaxed);
        }
    }
    pub(super) fn submit(&mut self, cfg: &Config, text: &str, seen: Option<u64>) -> Result<bool> {
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        client.configure(cfg)?;
        let receipt = client
            .admit(Admit {
                task: Task::Prompt(text.into()),
                seen,
                expected: self.observed,
                scripted: false,
                name: None,
            })?
            .receipt;
        self.admitted.store(receipt.id, Ordering::Relaxed);
        if receipt.queued {
            self.queued
                .insert(receipt.id, (receipt.clone(), text.into()));
        }
        self.observed = Some(receipt.run);
        self.running.store(receipt.run, Ordering::Relaxed);
        self.cancelled.store(false, Ordering::Relaxed);
        self.started = self.clock.now();
        Ok(receipt.queued)
    }
    /// A poll can finish before a foreground admission but be rendered after
    /// it. Only reconcile admissions covered by that poll's captured fence.
    pub(super) fn pending(&mut self, receipts: &[runtime::Receipt], through: u64) -> Vec<String> {
        pending(&mut self.queued, receipts, through)
    }
    /// The foreground has retained every full recovered prompt in its editor
    /// and bounded history. Background polling or channel send is not delivery.
    pub(super) fn acknowledge(&self, through: u64) -> Result<()> {
        self.client
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .acknowledge(through)
    }
    pub(super) fn settle(
        &self,
        base: Option<&lh_core::record::Settings>,
        now: &lh_core::record::Settings,
        effort: Option<lh_core::wire::Effort>,
    ) -> Result<()> {
        self.client
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .settle(base, now, effort)
            .map(|_| ())
    }
    pub(super) fn start(&mut self, cfg: &Config, task: Task, seen: Option<u64>) -> Result<()> {
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        client.configure(cfg)?;
        if client.current_run() != self.observed {
            return Err(Error::new("RuntimeChanged"));
        }
        let receipt = client
            .admit(Admit {
                task,
                seen,
                expected: self.observed,
                scripted: false,
                name: None,
            })?
            .receipt;
        self.admitted.store(receipt.id, Ordering::Relaxed);
        self.observed = Some(receipt.run);
        self.running.store(receipt.run, Ordering::Relaxed);
        self.cancelled.store(false, Ordering::Relaxed);
        self.started = self.clock.now();
        Ok(())
    }
    pub(super) fn next(&mut self) -> std::result::Result<Message, TryRecvError> {
        match self.held.take() {
            Some(message) => Ok(message),
            None => self.receiver.as_ref().unwrap().try_recv(),
        }
    }
    /// The editor can delay its own display but not the runtime or another
    /// view. A question is held until the terminal returns.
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
            Ok(Message::Event(frame)) => {
                if frame.after(self.seen()) {
                    let record = matches!(frame.event, Event::Record(_));
                    state.update(frame.event);
                    if record {
                        self.rendered(frame.log_end);
                    }
                }
            }
            Ok(Message::Resolved(run, id)) => state.resolved(run, id, self.clock.now()),
            Ok(Message::Warming(warming)) => state.warming = warming,
            Ok(Message::LogFailed(failed)) => state.log_failed = failed,
            Ok(message) => {
                self.held = Some(message);
                return false;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return false,
        }
        true
    }
    /// One exact question, never a newer run or an automatically retried answer.
    pub(super) fn answer(&self, run: u64, id: u64, choice: Approval) -> Result<()> {
        let accepted = self
            .client
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .answer(run, id, choice)?;
        if !accepted {
            return Err(Error::new("ApprovalClosed"));
        }
        Ok(())
    }
    /// Force delivery only to the run rendered by the foreground. Unlike a
    /// plain stop, this permits the authority's explicitly requested follow-up.
    pub(super) fn send_now(&self) -> Result<bool> {
        let Some(run) = self.observed else {
            return Ok(false);
        };
        let accepted = self
            .client
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send_now(run)?;
        if accepted {
            // Ignore buffered approvals from the interrupted run. Observing
            // the successor clears this before its approvals are published.
            self.cancelled.store(true, Ordering::Relaxed);
        }
        Ok(accepted)
    }
    /// Ask the authority to cancel the run this view saw. None when this view
    /// saw no run: another lh process then owns the turn it follows, and only
    /// that process's runtime can cancel it. A transport error is the
    /// caller's to show: it says nothing about whether the turn ended.
    pub(super) fn stop(&self) -> Result<Option<Stop>> {
        let Some(run) = self.run() else {
            return Ok(None);
        };
        let client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let stop = client.stop(run)?;
        if stop == Stop::Stopped {
            self.cancelled.store(true, Ordering::Relaxed);
        }
        Ok(Some(stop))
    }
    pub(super) fn stopped(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
    pub(super) fn discard_input(&self, keys: &mut Keys) -> Result<bool> {
        discard(|| keys.read(Duration::ZERO))
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.stop_reader.store(true, Ordering::Relaxed);
        self.held.take();
        // End the watch the reader waits on, even when the runtime cannot
        // be asked.
        (self.client.lock().unwrap_or_else(|e| e.into_inner())).close_watch();
        // Release a blocked local display send before joining the reader.
        self.receiver.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
/// Input buffered before an approval was displayed is not an action on that
/// question or its run. Drain boundedly; report excess, never cancel from it.
fn discard(mut next: impl FnMut() -> Result<Option<Input>>) -> Result<bool> {
    for _ in 0..64 {
        if next()?.is_none() {
            return Ok(false);
        }
    }
    Ok(next()?.is_some())
}
/// The reader's end of the channel, and the view's wake pipe.
struct Outbox {
    channel: SyncSender<Message>,
    wake: Arc<Wake>,
}
/// A send that finds the channel full wakes the view first, so a view that
/// sleeps until it is woken drains it.
fn post(outbox: &Outbox, message: Message) -> Result<()> {
    let message = match outbox.channel.try_send(message) {
        Ok(()) => return Ok(()),
        Err(TrySendError::Full(message)) => message,
        Err(TrySendError::Disconnected(_)) => return Err(Error::new("OutputFailed")),
    };
    outbox.wake.poke();
    (outbox.channel.send(message)).map_err(|_| Error::new("OutputFailed"))
}
/// The live file of the run this view saw running. Its lines reach the view
/// before the log's records they follow, and its last line closes it: a turn
/// writes `turn_end` before it publishes its result, so a view that finds the
/// run over still reads the text it streamed.
struct Live {
    run: u64,
    reader: session::live::Reader,
}
/// One thing the view shows: a record the log holds, or an event a turn wrote
/// to its live file, each at the log length it stood at.
pub(super) struct Seen {
    pub log_end: Option<u64>,
    pub event: Event,
}
impl Seen {
    /// Records at the cutoff are already shown; transient events at equality
    /// belong to the live reply after that record. Check when applying, not
    /// while reading: the view may have reread its log in the meantime.
    pub(super) fn after(&self, cutoff: u64) -> bool {
        self.log_end.is_none_or(|end| match self.event {
            Event::Record(_) => end > cutoff,
            _ => end >= cutoff,
        })
    }
}
/// The session's two files, read by the background thread: the log for what
/// is durable, the live file for what a turn reports while it runs. What
/// neither holds — the approvals, the prompts waiting, the warnings, the run
/// itself — comes from the authority's `Status`, whole, every time.
struct Files {
    path: PathBuf,
    tail: session::follow::Tail,
    live: Option<Live>,
    /// The last run whose live file this reader read to its end: it is not
    /// opened again, so its lines are not sent twice.
    drained: Option<u64>,
    questions: BTreeMap<(u64, u64), Question>,
    pending: Option<(Vec<runtime::Receipt>, u64)>,
    /// The last run whose end this view reported.
    ended: Option<u64>,
    /// The busy state and admission this view was last told of.
    observed: Option<(Option<u64>, u64)>,
    warming: Option<lh_core::warming::Status>,
    log_failed: Option<bool>,
    /// The log length a failed read was last reported at: a log that stays
    /// unreadable is announced once, not on every tick.
    trouble: Option<u64>,
    /// The first `Status` names no news: an old end is not this view's.
    joined: bool,
}
impl Files {
    fn new(path: &Path, start: u64) -> Self {
        Self {
            path: path.to_owned(),
            tail: session::follow::Tail::scripted(path, start),
            live: None,
            drained: None,
            questions: BTreeMap::new(),
            pending: None,
            ended: None,
            observed: None,
            warming: None,
            log_failed: None,
            trouble: None,
            joined: false,
        }
    }
    /// Emit both files, then what no file holds.
    fn read(
        &mut self,
        sender: &Outbox,
        incarnation: &str,
        status: lh_host::client::Status,
        through: u64,
    ) -> Result<()> {
        let run = status.busy;
        if let Some(current) = self.live.as_mut() {
            // A run that is no longer the one working ended without being
            // read to its last line here: drain it, then leave it for the new
            // run's file.
            let closed = stream(
                sender,
                &mut self.tail,
                &self.path,
                current,
                incarnation,
                &mut self.trouble,
            )?;
            if closed {
                self.drained = Some(current.run);
            }
            if closed || Some(current.run) != run {
                self.live = None;
            }
        }
        if self.live.is_none() {
            // A turn can start and end between two polls: the authority names
            // the file whose lines the log does not hold, so open it once to
            // read them before the result is published.
            let wanted = (run.or_else(|| self.unreported(&status)))
                .filter(|wanted| Some(*wanted) != self.drained);
            if let Some(run) = wanted
                // The session may not exist yet: an admitted turn creates it.
                && let Some(dir) = file::missing(file::Directory::open(&self.path))?
                && let Some(reader) =
                    session::live::Reader::open(&dir, &lh_core::live::file_name(incarnation, run))?
            {
                self.live = Some(Live { run, reader });
            }
        }
        if let Some(current) = self.live.as_mut()
            && stream(
                sender,
                &mut self.tail,
                &self.path,
                current,
                incarnation,
                &mut self.trouble,
            )?
        {
            self.drained = Some(current.run);
            self.live = None;
        }
        // While a turn's live file is followed, the log is read as far as the
        // authority had it when it answered: a line written since stands
        // before the records appended after it, and is read first next time.
        // Otherwise the log's own length is what it holds: `status.seen`
        // lags behind a log this view wrote while idle.
        let end = self.live.as_ref().and(status.seen);
        records(sender, &mut self.tail, &self.path, end, &mut self.trouble)?;
        self.publish(sender, status, through)
    }
    /// A run the authority finished that this view has not reported: it can
    /// start and end between two polls, and its lines are still in its file.
    fn unreported(&self, status: &lh_host::client::Status) -> Option<u64> {
        let failure = status.failure.as_ref()?;
        (Some(failure.run) != self.ended).then_some(failure.run)
    }
    fn publish(
        &mut self,
        sender: &Outbox,
        status: lh_host::client::Status,
        through: u64,
    ) -> Result<()> {
        // Post it when it changes, not every tick: a view that is told the
        // same busy state again has nothing to apply.
        let current = (status.busy, through);
        if self.observed != Some(current) {
            post(sender, Message::Observed(current.0, current.1))?;
            self.observed = Some(current);
        }
        let (resolved, added) = Question::replace(&mut self.questions, status.questions);
        for question in resolved {
            post(sender, Message::Resolved(question.run, question.id))?;
        }
        for id in added {
            post(sender, Message::Approval(self.questions[&id].clone()))?;
        }
        if !status.returned.is_empty() {
            post(sender, Message::Returned(status.returned))?;
        }
        for (_, content) in status.warnings {
            post(
                sender,
                Message::Event(Seen {
                    log_end: None,
                    event: Event::Warning { content },
                }),
            )?;
        }
        let current = (status.queued, through);
        if self.pending.as_ref() != Some(&current) {
            post(sender, Message::Pending(current.0.clone(), through))?;
            self.pending = Some(current);
        }
        if self.warming.as_ref() != Some(&status.warming) {
            post(sender, Message::Warming(status.warming.clone()))?;
            self.warming = Some(status.warming);
        }
        if self.log_failed != Some(status.log_failed) {
            post(sender, Message::LogFailed(status.log_failed))?;
            self.log_failed = Some(status.log_failed);
        }
        if !std::mem::replace(&mut self.joined, true) {
            self.ended = status.failure.as_ref().map(|failure| failure.run);
            return Ok(());
        }
        let Some(failure) = &status.failure else {
            return Ok(());
        };
        if Some(failure.run) == self.ended || status.busy == Some(failure.run) {
            return Ok(());
        }
        post(sender, Message::Finished(failure.clone()))?;
        self.ended = Some(failure.run);
        Ok(())
    }
}

/// Emit one live file whole: each line at the log length it was written at,
/// so the records it followed come first. True once the file says the turn
/// ended or was cut under this reader: nothing more will be read from it.
fn stream(
    sender: &Outbox,
    tail: &mut session::follow::Tail,
    path: &Path,
    live: &mut Live,
    incarnation: &str,
    trouble: &mut Option<u64>,
) -> Result<bool> {
    loop {
        let Some(lines) = live.reader.read()? else {
            // The turn dropped the text it had streamed: the file shrank
            // under this reader, so what it held is gone.
            live.reader.resync()?;
            return Ok(true);
        };
        if lines.is_empty() {
            return Ok(false);
        }
        for (_, line) in lines {
            if line.run != live.run {
                continue;
            }
            records(sender, tail, path, Some(line.at), trouble)?;
            if let Some(event) = crate::turn::event(&line.kind, incarnation, live.run) {
                post(
                    sender,
                    Message::Event(Seen {
                        log_end: Some(line.at),
                        event,
                    }),
                )?;
            }
            if line.kind.ends() {
                return Ok(true);
            }
        }
    }
}

/// Post the log's whole records since the last read.
fn records(
    sender: &Outbox,
    tail: &mut session::follow::Tail,
    path: &Path,
    end: Option<u64>,
    trouble: &mut Option<u64>,
) -> Result<()> {
    let read = match end {
        // A live line stands at a known length: read exactly up to it, so the
        // records it followed are shown before it and the rest after.
        Some(end) if end > tail.bytes() => tail.read_through(end),
        Some(_) => return Ok(()),
        None => tail.read(),
    };
    let read = match read {
        Ok(read) => read,
        // A line this reader cannot pass, or a file it cannot open: the view
        // rereads the log whole, and so does this reader. One report for this
        // length, so a log that stays damaged is not announced every tick.
        Err(_) => {
            let end = std::fs::metadata(path.join("conversation.jsonl"))
                .ok()
                .map(|meta| meta.len());
            if *trouble != Some(end.unwrap_or(0)) {
                *trouble = Some(end.unwrap_or(0));
                post(sender, Message::Resync)?;
            }
            return Ok(());
        }
    };
    *trouble = None;
    match read {
        Some(appended) => {
            for (end, record) in appended.records {
                post(
                    sender,
                    Message::Event(Seen {
                        log_end: Some(end),
                        event: Event::Record(record),
                    }),
                )?;
            }
        }
        None => {
            // The log no longer goes on from what was read: the view rereads
            // it whole, and so does this reader.
            let end = std::fs::metadata(path.join("conversation.jsonl"))
                .ok()
                .map(|meta| meta.len());
            *tail = session::follow::Tail::new(path, end.unwrap_or(0));
            post(sender, Message::Resync)?;
        }
    }
    Ok(())
}

/// Keep full local queue text only while the authority still holds its exact
/// receipt, or while the snapshot predates that admission. Repeated identical
/// prompts are separate receipts, never removed by matching their text.
fn pending(
    queued: &mut BTreeMap<u64, (runtime::Receipt, String)>,
    receipts: &[runtime::Receipt],
    through: u64,
) -> Vec<String> {
    queued.retain(|id, (receipt, _)| {
        *id > through
            || receipts
                .iter()
                .any(|held| held.client == receipt.client && held.id == receipt.id)
    });
    queued.values().map(|(_, text)| text.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn outbox() -> (Outbox, Receiver<Message>) {
        let (channel, receiver) = mpsc::sync_channel(8);
        let wake = Wake::new().unwrap();
        (Outbox { channel, wake }, receiver)
    }
    fn receipt(client: &str, id: u64) -> runtime::Receipt {
        runtime::Receipt {
            client: client.into(),
            id,
            run: 1,
            queued: true,
        }
    }
    fn status(busy: Option<u64>, questions: Vec<Question>) -> lh_host::client::Status {
        lh_host::client::Status {
            incarnation: "incarnation".into(),
            warming: lh_core::warming::Status::default(),
            busy,
            seen: Some(10),
            queued: Vec::new(),
            questions,
            returned: Vec::new(),
            failure: None,
            ended: None,
            warnings: Vec::new(),
            log_failed: false,
        }
    }
    #[test]
    fn idle_warming_status_changes_are_delivered_once_without_log_activity() {
        let mut files = Files::new(Path::new("."), 10);
        let (sender, receiver) = outbox();
        files.publish(&sender, status(None, Vec::new()), 0).unwrap();
        let _ = receiver.try_iter().collect::<Vec<_>>();
        let mut update = status(None, Vec::new());
        update.warming = lh_core::warming::Status {
            state: lh_core::warming::State::Refreshing,
            reason: None,
            next_at_ms: None,
            decision: None,
        };
        files.publish(&sender, update.clone(), 0).unwrap();
        let messages: Vec<_> = receiver.try_iter().collect();
        assert_eq!(messages.len(), 1);
        assert!(matches!(&messages[0], Message::Warming(warming) if warming == &update.warming));
        files.publish(&sender, update, 0).unwrap();
        assert_eq!(receiver.try_iter().count(), 0);
    }

    #[test]
    fn a_new_runs_observation_precedes_its_approval() {
        let mut files = Files::new(Path::new("."), 10);
        let asked = Question {
            id: 1,
            run: 2,
            tool_call_id: "new".into(),
            call: "true".into(),
            details: String::new(),
            child: None,
            why: "ask".into(),
        };
        let (sender, receiver) = outbox();
        files
            .publish(&sender, status(Some(2), vec![asked.clone()]), 0)
            .unwrap();
        let mut messages = receiver.try_iter();
        assert!(matches!(
            messages.next(),
            Some(Message::Observed(Some(2), 0))
        ));
        let Some(Message::Approval(question)) = messages.next() else {
            panic!("missing question");
        };
        let now = Instant::now();
        let clock = Clock::test(None);
        let mut state = State::new(
            super::super::state::Meta::default(),
            super::super::state::Host::default(),
            clock,
        );
        state.ask_display(question, now);
        assert!(matches!(
            state.answer(
                &Input::Key(lh_core::keys::Key::new(Code::Char('y'))),
                now + Duration::from_secs(1)
            ),
            super::super::state::Action::Answer { run: 2, id: 1, .. }
        ));
        files
            .publish(&sender, status(Some(2), vec![asked]), 0)
            .unwrap();
        assert!(
            !receiver
                .try_iter()
                .any(|message| matches!(message, Message::Approval(_))),
            "a later snapshot must not resurrect the dismissed question"
        );
    }
    #[test]
    fn a_prompt_whose_answer_was_lost_may_have_been_sent() {
        use super::super::{Ui, state::Action, terminal};
        use lh_testkit::{self, config, tempdir};
        let tmp = tempdir();
        let path = tmp.path().join("config.json");
        lh_testkit::write(
            &path,
            config(serde_json::json!({
                "endpoint": "http://127.0.0.1:1", "model": "fixture",
                "allow_http": true,
            })),
        );
        let cfg = Config::load(&path, None).unwrap();
        let sessions = tmp.path().join("sessions");
        lh_host::file::create_dir(&sessions).unwrap();
        let clock = Clock::test(None);
        let mut ui = Ui::new(cfg.clone(), &path, &sessions, clock.clone()).unwrap();
        let worker = Worker::connect(
            &cfg,
            &sessions.join("shared"),
            &sessions,
            Some(0),
            None,
            clock,
            Wake::new().unwrap(),
        )
        .unwrap();
        worker.client.lock().unwrap().sever();
        ui.worker = Some(worker);
        let send = Action::Send("only once".into());
        assert!(!ui.act(send, &mut terminal::tests::undrawn()).unwrap());
        // The text stays, but the view does not claim the runtime never
        // took it.
        assert_eq!(ui.state.prompt.text, "only once");
        let shown: Vec<String> = ui.state.take().iter().map(|line| line.text()).collect();
        assert!(
            shown
                .iter()
                .any(|line| line.contains("may have been sent; check the transcript")),
            "{shown:?}"
        );
        assert!(!shown.iter().any(|line| line.contains("the prompt is back")));
    }
    #[test]
    fn a_delayed_answer_rearms_the_next_question_after_the_authority_call() {
        use super::super::{Ui, state::Action, terminal};
        use lh_testkit::{self, config, tempdir};
        let tmp = tempdir();
        let path = tmp.path().join("config.json");
        lh_testkit::write(
            &path,
            config(serde_json::json!({
                "endpoint": "http://127.0.0.1:1", "model": "fixture",
                "allow_http": true,
            })),
        );
        let cfg = Config::load(&path, None).unwrap();
        let sessions = tmp.path().join("sessions");
        lh_host::file::create_dir(&sessions).unwrap();
        let clock = Clock::test(None);
        let mut ui = Ui::new(cfg.clone(), &path, &sessions, clock.clone()).unwrap();
        ui.worker = Some(
            Worker::connect(
                &cfg,
                &sessions.join("shared"),
                &sessions,
                Some(0),
                None,
                clock.clone(),
                Wake::new().unwrap(),
            )
            .unwrap(),
        );
        for id in 1..=2 {
            ui.state.ask_display(
                Question {
                    id,
                    run: 1,
                    tool_call_id: format!("call-{id}"),
                    call: "true".into(),
                    details: String::new(),
                    child: None,
                    why: "ask".into(),
                },
                clock.now(),
            );
        }
        clock.advance(Duration::from_millis(400));
        let yes = Input::Key(lh_core::keys::Key::new(Code::Char('y')));
        let action = ui.state.answer(&yes, clock.now());
        assert!(matches!(action, Action::Answer { run: 1, id: 1, .. }));
        let client = Arc::clone(&ui.worker.as_ref().unwrap().client);
        let mut ui = thread::scope(|scope| {
            let held = client.lock().unwrap();
            let (entered, waiting) = mpsc::channel();
            let answered = scope.spawn(move || {
                entered.send(()).unwrap();
                assert!(!ui.act(action, &mut terminal::tests::undrawn()).unwrap());
                ui
            });
            waiting.recv().unwrap();
            // The foreground cannot finish its answer while this lock is held.
            // More than a full guard elapses before the next presentation.
            clock.advance(Duration::from_millis(600));
            drop(held);
            answered.join().unwrap()
        });
        assert_eq!(ui.state.message, "ApprovalClosed");
        assert_eq!(
            ui.state.answer(&yes, clock.now()),
            Action::None,
            "input buffered during the blocked answer cannot approve its successor"
        );
        clock.advance(Duration::from_millis(400));
        assert!(matches!(
            ui.state.answer(&yes, clock.now()),
            Action::Answer {
                run: 1,
                id: 2,
                choice: Approval::AllowOnce
            }
        ));
    }

    #[test]
    fn an_approval_input_flood_never_implies_cancellation() {
        let mut input = (0..65).map(|_| Input::Key(lh_core::keys::Key::new(Code::Char('y'))));
        assert!(discard(|| Ok(input.next())).unwrap());
        let mut input = [Input::Key(lh_core::keys::Key::new(Code::Esc))].into_iter();
        assert!(
            !discard(|| Ok(input.next())).unwrap(),
            "even a buffered Esc belongs to the old display"
        );
    }

    #[test]
    fn a_poll_before_foreground_application_cannot_cancel_or_submit_to_a_successor() {
        use lh_testkit::{self, HANG, Peer, call, chat, config, response, tempdir};
        let tmp = tempdir();
        let peer = Peer::start(vec![
            response(&chat(Some(serde_json::json!([call(0, "first", "true")])))),
            response(&chat(None)),
            response(&chat(Some(serde_json::json!([call(
                0,
                "successor",
                "true"
            )])))),
        ]);
        let path = tmp.path().join("config.json");
        lh_testkit::write(
            &path,
            config(serde_json::json!({
                "endpoint": peer.url, "model": "fixture", "policy": {},
            })),
        );
        let cfg = Config::load(&path, None).unwrap();
        let sessions = tmp.path().join("sessions");
        lh_host::file::create_dir(&sessions).unwrap();
        let session = sessions.join("shared");
        let clock = Clock::test(None);
        let mut worker = Worker::connect(
            &cfg,
            &session,
            &sessions,
            Some(0),
            None,
            clock.clone(),
            Wake::new().unwrap(),
        )
        .unwrap();
        worker.submit(&cfg, "first visible work", Some(0)).unwrap();
        let first = worker.run().unwrap();
        let other = Client::open(
            &cfg,
            &session,
            &sessions,
            None,
            clock,
            crate::runtime::START,
        )
        .unwrap();
        let end = Instant::now() + HANG;
        let first_question = loop {
            while worker.next().is_ok() {} // receive without foreground application
            let update = other.poll().unwrap();
            if let Some(question) = update.questions.into_iter().next() {
                break question;
            }
            assert!(Instant::now() < end);
            thread::yield_now();
        };
        assert_eq!(first_question.run, first);
        assert!(
            other
                .answer(first, first_question.id, Approval::Deny)
                .unwrap()
        );
        loop {
            while worker.next().is_ok() {}
            if other.poll().unwrap().busy.is_none() {
                break;
            }
            assert!(Instant::now() < end);
            thread::yield_now();
        }
        let successor = other
            .start(Task::Prompt("undisplayed successor".into()), None)
            .unwrap();
        let mut named = None;
        loop {
            // Read, never apply: this test is about what transport progress
            // alone may change.
            while let Ok(message) = worker.next() {
                if let Message::Observed(run, _) = message {
                    named = run;
                }
            }
            if named == Some(successor.run)
                && other
                    .poll()
                    .unwrap()
                    .questions
                    .iter()
                    .any(|q| q.run == successor.run)
            {
                break;
            }
            assert!(Instant::now() < end);
            thread::yield_now();
        }
        assert_eq!(
            worker
                .answer(first, first_question.id, Approval::AllowOnce)
                .unwrap_err()
                .name(),
            "ApprovalClosed"
        );
        assert_eq!(
            worker.run(),
            Some(first),
            "transport progress is not display authority"
        );
        assert_eq!(
            worker.stop().unwrap(),
            Some(Stop::Ended),
            "the stale run ended before this stop"
        );
        assert!(
            !worker.stopped(),
            "a refused stale cancel is not cancellation of the new run"
        );
        let still_running = other.poll().unwrap();
        assert_eq!(still_running.busy, Some(successor.run));
        assert!(
            still_running
                .questions
                .iter()
                .any(|q| q.run == successor.run)
        );
        assert_eq!(
            worker
                .submit(&cfg, "delayed input", None)
                .unwrap_err()
                .name(),
            "RuntimeChanged"
        );
        assert!(
            other.poll().unwrap().pending.is_empty(),
            "delayed input was not queued into the successor"
        );
        worker.cancelled.store(true, Ordering::Relaxed); // a preceding run's accepted cancel
        worker.observe(Some(successor.run), worker.admitted.load(Ordering::Relaxed));
        assert!(
            !worker.stopped(),
            "a new observed run can show its own approvals"
        );
        assert_eq!(worker.run(), Some(successor.run));
        assert_eq!(worker.stop().unwrap(), Some(Stop::Stopped));
        loop {
            while worker.next().is_ok() {}
            if other.poll().unwrap().busy.is_none() {
                break;
            }
            assert!(Instant::now() < end);
            thread::yield_now();
        }
        drop(worker);
        drop(other);
        assert_eq!(peer.finish().len(), 3);
    }

    #[test]
    fn an_idle_view_takes_no_watch_answer_without_a_change() {
        use lh_testkit::{self, config, tempdir, until};
        let tmp = tempdir();
        let path = tmp.path().join("config.json");
        lh_testkit::write(
            &path,
            config(serde_json::json!({
                "endpoint": "http://127.0.0.1:1", "model": "fixture",
                "allow_http": true,
            })),
        );
        let cfg = Config::load(&path, None).unwrap();
        let sessions = tmp.path().join("sessions");
        lh_host::file::create_dir(&sessions).unwrap();
        let session = sessions.join("shared");
        let clock = Clock::test(None);
        let wake = Wake::new().unwrap();
        let mut worker = Worker::connect(
            &cfg,
            &session,
            &sessions,
            Some(0),
            None,
            clock.clone(),
            wake,
        )
        .unwrap();
        let other = Client::open(
            &cfg,
            &session,
            &sessions,
            None,
            clock,
            crate::runtime::START,
        )
        .unwrap();
        let ticket = worker.fresh();
        assert!(until(|| {
            while worker.next().is_ok() {}
            worker.rounds() >= ticket
        }));
        let watched = worker.watched();
        for _ in 0..1000 {
            assert!(other.status(true).unwrap().busy.is_none());
        }
        assert!(worker.next().is_err(), "nothing was posted");
        assert_eq!(
            worker.watched(),
            watched,
            "nothing changed, so nothing woke the view's reader"
        );
        drop(worker);
        drop(other);
    }
    #[test]
    fn a_warning_reaches_the_view_once_and_a_note_is_the_live_files_work() {
        let mut files = Files::new(Path::new("."), 10);
        let (sender, receiver) = outbox();
        let mut warned = status(None, Vec::new());
        warned.warnings = vec![(1, "old HTTP warning".into())];
        files.publish(&sender, warned, 0).unwrap();
        files.publish(&sender, status(None, Vec::new()), 0).unwrap();
        let events: Vec<_> = receiver
            .try_iter()
            .filter_map(|message| match message {
                Message::Event(line) => Some(line.event),
                _ => None,
            })
            .collect();
        // The authority hands a warning over once, from its memory: no file
        // holds it and no replay carries it.
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::Warning { content } if content == "old HTTP warning"))
                .count(),
            1
        );
        assert!(
            events
                .iter()
                .all(|event| matches!(event, Event::Warning { .. }))
        );
    }
    #[test]
    fn pending_snapshots_distinguish_identical_inputs_and_preserve_newer_admissions() {
        let first = receipt("view", 3);
        let second = receipt("view", 7);
        let mut queued = BTreeMap::from([
            (3, (first.clone(), "same\nfull text".into())),
            (7, (second.clone(), "same\nfull text".into())),
        ]);
        assert_eq!(
            pending(&mut queued, &[], 2).len(),
            2,
            "old poll cannot erase either admission"
        );
        assert_eq!(
            pending(&mut queued, &[], 3),
            ["same\nfull text"],
            "only observed consumed receipt is removed"
        );
        let successor = runtime::Receipt { run: 2, ..second };
        assert_eq!(
            pending(&mut queued, &[successor], 9),
            ["same\nfull text"],
            "follow-up keeps admission identity"
        );
        assert!(
            pending(&mut queued, &[receipt("another", 7)], 9).is_empty(),
            "another view's id is not this input"
        );
    }
    #[test]
    fn resync_clears_consumed_receipts_without_replayed_input_events() {
        let mut queued = BTreeMap::from([(1, (receipt("view", 1), "consumed".into()))]);
        assert!(pending(&mut queued, &[], 1).is_empty());
        assert!(queued.is_empty());
    }
}
