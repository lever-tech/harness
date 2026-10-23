//! A terminal view of the private shared-session authority. Dropping this
//! adapter detaches the view; only an explicit stop cancels accepted work.
#[cfg(test)]
use super::input::Code;
use super::{
    input::{Input, Keys},
    state::State,
};
use crate::{
    cancel::Flag,
    clock::Clock,
    config::Config,
    error::{Error, Result},
    policy::Approval,
    runtime::{self, Client, Question},
    session::{self, Outcome},
    turn::{Event, Task},
};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub(super) enum Message {
    Event(Option<u64>, Event),
    Approval(Question, SyncSender<Approval>),
    Resolved(String, Option<String>),
    Resync(Option<u64>),
    Returned(Vec<runtime::Returned>),
    Pending(Vec<runtime::Receipt>, u64),
    Observed(Option<u64>, u64),
    Finished(u64, Result<Outcome>, Option<u64>),
    Spending(session::Snapshot),
    Failed(Error),
}
struct Waiting {
    question: Question,
    reply: Receiver<Approval>,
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
}
impl Worker {
    pub(super) fn connect(
        cfg: &Config,
        path: &Path,
        sessions: &Path,
        seen: Option<u64>,
        name: Option<&str>,
        clock: Clock,
    ) -> Result<Self> {
        let client = Client::open(cfg, path, sessions, seen, name, clock.clone())?;
        let initial_run = client.current_run().unwrap_or(0);
        let client = Arc::new(Mutex::new(client));
        let running = Arc::new(AtomicU64::new(initial_run));
        let admitted = Arc::new(AtomicU64::new(0));
        let admission = Arc::clone(&admitted);
        let seen = Arc::new(AtomicU64::new(seen.unwrap_or(0)));
        let stop_reader = Arc::new(Flag::new(false));
        let (sender, receiver) = mpsc::sync_channel(8);
        let (remote, busy, stop) = (
            Arc::clone(&client),
            Arc::clone(&running),
            Arc::clone(&stop_reader),
        );
        let accounting = path.to_owned();
        let polling = Clock::default();
        let thread = thread::Builder::new()
            .name("session-view".into())
            .spawn(move || {
                let mut waiting = BTreeMap::<(u64, u64), Waiting>::new();
                let mut spending = session::Spending::new(&accounting);
                let mut accounted = None;
                let mut pending = None;
                while !stop.load(Ordering::Relaxed) {
                    let update = {
                        // Admission and observed busy state change together. No
                        // old poll can erase the receipt of a newer admission.
                        let client = remote.lock().unwrap_or_else(|e| e.into_inner());
                        for ((run, id), pending) in &waiting {
                            if let Ok(choice) = pending.reply.try_recv() {
                                let _ = client.answer(*run, *id, choice);
                            }
                            // Dropped view replies are not execution permission
                            // and do not cancel the authority's pending request.
                        }
                        client.poll().map(|update| {
                            busy.store(update.busy.unwrap_or(0), Ordering::Relaxed);
                            (update, admission.load(Ordering::Relaxed))
                        })
                    };
                    let (update, through) = match update {
                        Ok(update) => update,
                        Err(error) if error.name() == "RuntimeQuestionLimit" => {
                            // A mixed parent/child snapshot can race question
                            // replacement. Retry only this read, retaining the
                            // current questions and connection, never actions.
                            if polling.sleep(&stop, Duration::from_millis(16)).is_err() {
                                break;
                            }
                            continue;
                        }
                        Err(error) => {
                            let _ = sender.send(Message::Failed(error));
                            break;
                        }
                    };
                    if publish(&sender, &mut waiting, &mut pending, update, through).is_err() {
                        break;
                    }
                    let now = polling.now();
                    if accounted
                        .is_none_or(|last| now.duration_since(last) >= Duration::from_millis(200))
                    {
                        if post(&sender, Message::Spending(spending.update(&stop))).is_err() {
                            break;
                        }
                        accounted = Some(now);
                    }
                    if polling.sleep(&stop, Duration::from_millis(16)).is_err() {
                        break;
                    }
                }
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
        })
    }
    pub(super) fn running(&self) -> bool {
        self.running.load(Ordering::Relaxed) != 0
    }
    pub(super) fn run(&self) -> Option<u64> {
        self.observed
    }
    /// Applied by the foreground, never by the polling thread. A poll that
    /// predates our own accepted action cannot erase that action's target.
    pub(super) fn observe(&mut self, run: Option<u64>, through: u64) {
        if through >= self.admitted.load(Ordering::Relaxed) {
            if self.observed != run {
                self.cancelled.store(false, Ordering::Relaxed);
            }
            self.observed = run;
        }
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
        let receipt = client.submit_target(text, seen, &client.incarnation, self.observed)?;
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
        base: Option<&session::Settings>,
        now: &session::Settings,
        effort: Option<crate::wire::Effort>,
    ) -> Result<()> {
        self.client
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .settle(base, now, effort)
    }
    pub(super) fn start(&mut self, cfg: &Config, task: Task, seen: Option<u64>) -> Result<()> {
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        client.configure(cfg)?;
        if client.current_run() != self.observed {
            return Err(Error::new("RuntimeChanged"));
        }
        let receipt = client.start(task, seen)?;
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
            Ok(Message::Event(end, event)) => {
                let record = matches!(event, Event::Record(_));
                if end.is_none_or(|end| {
                    if record {
                        end > self.seen()
                    } else {
                        end >= self.seen()
                    }
                }) {
                    state.update(event);
                    if record {
                        self.rendered(end);
                    }
                }
            }
            Ok(Message::Resolved(id, child)) => {
                state.resolved(&id, child.as_deref(), self.clock.now())
            }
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
        let client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(run) = self.run()
            && client.stop(run).unwrap_or(false)
        {
            self.cancelled.store(true, Ordering::Relaxed);
        }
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

fn post(sender: &SyncSender<Message>, message: Message) -> Result<()> {
    sender.send(message).map_err(|_| Error::new("OutputFailed"))
}
fn publish(
    sender: &SyncSender<Message>,
    waiting: &mut BTreeMap<(u64, u64), Waiting>,
    pending: &mut Option<(Vec<runtime::Receipt>, u64)>,
    update: runtime::Update,
    through: u64,
) -> Result<()> {
    if update.resync {
        post(sender, Message::Resync(update.log_end))?;
    }
    for frame in update.events {
        // An attached view already reads an idle session's durable history.
        // Old startup warnings in replay must not replace a later command's
        // validation error; current/live warnings still reach the status line.
        if update.resync && update.busy.is_none() && matches!(frame.event, Event::Warning { .. }) {
            continue;
        }
        post(sender, Message::Event(frame.log_end, frame.event))?;
    }
    post(sender, Message::Observed(update.busy, through))?;
    let current: std::collections::BTreeSet<_> =
        update.questions.iter().map(|q| (q.run, q.id)).collect();
    let resolved: Vec<_> = waiting
        .keys()
        .filter(|id| !current.contains(id))
        .copied()
        .collect();
    for id in resolved {
        if let Some(old) = waiting.remove(&id) {
            post(
                sender,
                Message::Resolved(old.question.tool_call_id, old.question.child),
            )?;
        }
    }
    for question in update.questions {
        if waiting.contains_key(&(question.run, question.id)) {
            continue;
        }
        let (reply, receiver) = mpsc::sync_channel(1);
        waiting.insert(
            (question.run, question.id),
            Waiting {
                question: question.clone(),
                reply: receiver,
            },
        );
        post(sender, Message::Approval(question, reply))?;
    }
    if !update.returned.is_empty() {
        post(sender, Message::Returned(update.returned))?;
    }
    for finished in update.finished {
        let result = match finished.error.as_deref() {
            None => Ok(finished.outcome.unwrap_or(Outcome::Completed)),
            Some("Cancelled") => Err(Error::new("Cancelled")),
            Some("SessionChanged") => Err(Error::new("SessionChanged")),
            Some("SessionBusy") => Err(Error::new("SessionBusy")),
            Some(_) => Err(Error::new("RemoteTurnFailed")),
        };
        if !finished.recorded {
            // Opening/validating can fail before there is a writable log.
            // Show the terminal disposition without inventing a durable row.
            post(
                sender,
                Message::Event(
                    None,
                    Event::Record(finished.done.unwrap_or_else(|| session::Record::Done {
                        outcome: finished.outcome,
                        error: finished.error.clone(),
                        detail: None,
                        at: None,
                        ms: 0,
                        at_ms: None,
                    })),
                ),
            )?;
        }
        post(
            sender,
            Message::Finished(finished.run, result, finished.log_end),
        )?;
    }
    let current = (update.pending, through);
    if pending.as_ref() != Some(&current) {
        post(sender, Message::Pending(current.0.clone(), through))?;
        *pending = Some(current);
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
    fn receipt(client: &str, id: u64) -> runtime::Receipt {
        runtime::Receipt {
            client: client.into(),
            id,
            run: 1,
            queued: true,
        }
    }
    #[test]
    fn a_new_runs_observation_precedes_its_approval() {
        let update = serde_json::from_value(serde_json::json!({
            "events": [], "questions": [{"id": 1, "run": 2, "tool_call_id": "new",
                "call": "true", "description": "", "details": "", "child": null, "why": "ask"}],
            "finished": [], "returned": [], "pending": [], "busy": 2,
            "log_end": 10, "resync": false, "cursor": 1, "finished_cursor": 0, "returned_cursor": 0,
        }))
        .unwrap();
        let (sender, receiver) = mpsc::sync_channel(8);
        publish(&sender, &mut BTreeMap::new(), &mut None, update, 0).unwrap();
        let messages: Vec<_> = receiver.try_iter().collect();
        assert!(matches!(messages[0], Message::Observed(Some(2), 0)));
        assert!(matches!(messages[1], Message::Approval(_, _)));
    }

    #[test]
    fn an_approval_input_flood_never_implies_cancellation() {
        let mut input = (0..65).map(|_| Input::Key(crate::keys::Key::new(Code::Char('y'))));
        assert!(discard(|| Ok(input.next())).unwrap());
        let mut input = [Input::Key(crate::keys::Key::new(Code::Esc))].into_iter();
        assert!(
            !discard(|| Ok(input.next())).unwrap(),
            "even a buffered Esc belongs to the old display"
        );
    }

    #[test]
    fn a_poll_before_foreground_application_cannot_cancel_or_submit_to_a_successor() {
        use crate::test_support::{self, HANG, Peer, call, chat, config, response, tempdir};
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
        test_support::write(
            &path,
            config(serde_json::json!({
                "endpoint": peer.url, "model": "fixture", "cwd": tmp.path(), "policy": {},
            })),
        );
        let cfg = Config::load(&path, None).unwrap();
        let sessions = tmp.path().join("sessions");
        crate::file::create_dir(&sessions).unwrap();
        let session = sessions.join("shared");
        let clock = Clock::test(None);
        let mut worker =
            Worker::connect(&cfg, &session, &sessions, Some(0), None, clock.clone()).unwrap();
        worker.submit(&cfg, "first visible work", Some(0)).unwrap();
        let first = worker.run().unwrap();
        let other = Client::open(&cfg, &session, &sessions, None, None, clock).unwrap();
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
        loop {
            while worker.next().is_ok() {}
            if worker.running.load(Ordering::Relaxed) == successor.run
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
            worker.run(),
            Some(first),
            "transport progress is not display authority"
        );
        worker.stop();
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
        worker.stop();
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
    fn idle_resync_discards_obsolete_warnings_but_live_delivery_keeps_them() {
        for resync in [true, false] {
            let update = serde_json::from_value(serde_json::json!({
                "events": [{"log_end": null, "event": {"type": "warning", "content": "old HTTP warning"}}],
                "questions": [], "finished": [], "returned": [], "pending": [],
                "busy": null, "log_end": 10, "resync": resync,
                "cursor": 1, "finished_cursor": 0, "returned_cursor": 0,
            })).unwrap();
            let (sender, receiver) = mpsc::sync_channel(8);
            publish(&sender, &mut BTreeMap::new(), &mut None, update, 0).unwrap();
            let warnings = receiver
                .try_iter()
                .filter(|message| matches!(message, Message::Event(_, Event::Warning { .. })))
                .count();
            assert_eq!(warnings, usize::from(!resync));
        }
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
