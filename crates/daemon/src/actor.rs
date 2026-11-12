//! One session, alive. The actor owns the machine and the log, takes one
//! piece of mail at a time, and performs what the machine asks, in order.
//!
//! Two rules make it safe to crash anywhere:
//!
//! - nothing leaves before it is on disk: every record is synced before a
//!   view is shown it and before a worker acts on it;
//! - the log is the state: an actor that fails to write stops, and the next
//!   one starts from what the disk holds.
use crate::log::Log;
use lh_core::{argv::Argv, error::Result, status::Status, time::Moment};
use lh_host::file::Directory;
use lh_session::{
    fold::State,
    machine::{Config, Effect, Input, Live, Machine, Now, Request, ToolRequest},
    protocol::{Event, Glance, Stream},
    record::{Record, Seq},
};
use serde_json::Value;
use std::{
    sync::{
        Arc,
        mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, channel},
    },
    time::Duration,
};

/// What performs a session's effects off its thread. Each method returns at
/// once; the result comes back through `back` as the input the machine's
/// contract names (`Replied`, `Ruled`, `Ran`), exactly once.
pub trait Workers {
    fn request(&mut self, id: u64, request: Request, back: Handle);
    fn abort(&mut self, id: u64);
    fn consult(&mut self, call: String, program: Argv, input: Value, back: Handle);
    fn run(&mut self, request: ToolRequest, back: Handle);
    fn kill(&mut self, call: &str);
}

pub enum Mail {
    Input(Input),
    /// A view wants what happens from now on. It first gets `Head`, and
    /// what there is of a reply or a question. A view that falls behind is
    /// dropped, and subscribes again.
    Subscribe(SyncSender<Event>),
    /// Up to `limit` records from `from` on: how a view pages the history.
    Read {
        from: Seq,
        limit: usize,
        reply: Sender<Result<Vec<Record>>>,
    },
    Close,
}

/// A sender into one session's mailbox.
#[derive(Clone)]
pub struct Handle(Sender<Mail>);

impl Handle {
    /// False when the session is gone.
    pub fn send(&self, input: Input) -> bool {
        self.0.send(Mail::Input(input)).is_ok()
    }

    pub fn mail(&self, mail: Mail) -> bool {
        self.0.send(mail).is_ok()
    }
}

/// What of a status a view cannot count by itself.
#[derive(PartialEq, Eq)]
struct Shown {
    status: Option<(u64, lh_core::status::Phase, u32, Option<String>)>,
    retry: Option<u32>,
}

impl Shown {
    fn of(status: &Option<Status>) -> Self {
        Self {
            status: status
                .as_ref()
                .map(|s| (s.run, s.phase, s.attempt, s.call.clone())),
            retry: status
                .as_ref()
                .and_then(|s| s.retry.as_ref())
                .map(|r| r.attempt),
        }
    }
}

pub struct Actor<W> {
    machine: Machine,
    log: Log,
    workers: W,
    inbox: Handle,
    subscribers: Vec<SyncSender<Event>>,
    glance: Glance,
    stream: Stream,
    /// Records written but not synced yet, so not shown yet.
    written: Vec<Event>,
    shown: Shown,
    stopped: bool,
}

impl<W: Workers> Actor<W> {
    /// A new session in `dir`: `opening` is its `session` record and
    /// whatever else it begins with.
    pub fn create(
        dir: &Directory,
        opening: &[Record],
        config: Config,
        workers: W,
    ) -> Result<(Self, Receiver<Mail>)> {
        let state = State::replay(opening)?;
        let mut log = Log::create(dir)?;

        for record in opening {
            log.append(record)?;
        }
        log.sync()?;

        let glance = Glance::of(opening);
        Ok(Self::around(
            Machine::new(config, state),
            log,
            glance,
            workers,
        ))
    }

    /// A session read back from disk, brought to a point it can go on from.
    pub fn open(
        dir: &Directory,
        config: Config,
        workers: W,
        now: Now,
    ) -> Result<(Self, Receiver<Mail>)> {
        let (log, records) = Log::open(dir)?;
        let state = State::replay(&records)?;

        let glance = Glance::of(&records);
        let machine = Machine::new(config, state);
        let (mut actor, mailbox) = Self::around(machine, log, glance, workers);

        let effects = actor.machine.recover(now);
        actor.perform(effects)?;

        Ok((actor, mailbox))
    }

    fn around(machine: Machine, log: Log, glance: Glance, workers: W) -> (Self, Receiver<Mail>) {
        let (sender, mailbox) = channel();

        let actor = Self {
            machine,
            log,
            workers,
            inbox: Handle(sender),
            subscribers: Vec::new(),
            glance,
            stream: Stream::default(),
            written: Vec::new(),
            shown: Shown::of(&None),
            stopped: false,
        };
        (actor, mailbox)
    }

    pub fn handle(&self) -> Handle {
        self.inbox.clone()
    }

    pub fn machine(&self) -> &Machine {
        &self.machine
    }

    pub fn workers(&mut self) -> &mut W {
        &mut self.workers
    }

    /// When the actor wants `Input::Tick` unless other mail comes first.
    pub fn deadline(&self) -> Option<Moment> {
        self.machine.deadline()
    }

    /// The thread's body: mail until `Close`, a tick when one is due.
    pub fn run(mut self, mailbox: Receiver<Mail>, clock: impl Fn() -> Now) {
        loop {
            let due = self.deadline().map(|due| due.since(clock().at));

            let mail = match due {
                None => mailbox.recv().ok(),
                Some(ms) => match mailbox.recv_timeout(Duration::from_millis(ms)) {
                    Ok(mail) => Some(mail),
                    Err(RecvTimeoutError::Timeout) => Some(Mail::Input(Input::Tick)),
                    Err(RecvTimeoutError::Disconnected) => None,
                },
            };

            let Some(mail) = mail else {
                break;
            };
            if !self.deliver(mail, clock()) {
                break;
            }
        }
    }

    /// Takes one piece of mail. False when the actor is done.
    pub fn deliver(&mut self, mail: Mail, now: Now) -> bool {
        match mail {
            Mail::Input(input) => {
                let effects = self.machine.handle(input, now);

                if let Err(error) = self.perform(effects) {
                    self.publish(Event::Fault(error.report(false)));
                    self.stopped = true;
                }
                self.show_status(now);
            }

            Mail::Subscribe(view) => {
                let mut events = vec![Event::Head {
                    next: self.log.len(),
                    glance: Box::new(self.glance.clone()),
                    status: self.machine.status(now.at),
                }];

                events.extend(self.stream.events().into_iter().map(Event::Live));

                if let Some((request, why)) = self.machine.question() {
                    events.push(Event::Live(Live::Asked {
                        call: request.call().to_owned(),
                        why: why.to_owned(),
                    }));
                }

                if events.into_iter().all(|event| view.try_send(event).is_ok()) {
                    self.subscribers.push(view);
                }
            }

            Mail::Read { from, limit, reply } => {
                let _ = reply.send(self.log.read(from, limit));
            }

            Mail::Close => return false,
        }

        !self.stopped
    }

    fn perform(&mut self, effects: Vec<Effect>) -> Result<()> {
        for effect in effects {
            // Whatever acts on the records so far waits until they are on disk.
            if !matches!(effect, Effect::Append(_)) {
                self.flush()?;
            }

            match effect {
                Effect::Append(record) => {
                    let seq = self.log.append(&record)?;
                    self.glance.apply(&record);
                    self.stream.record(&record);

                    let record = Arc::from(record);
                    self.written.push(Event::Record { seq, record });
                }

                Effect::Sync => {}

                Effect::Request { id, request } => {
                    self.workers.request(id, *request, self.inbox.clone());
                }
                Effect::Abort { id } => self.workers.abort(id),

                Effect::Consult {
                    call,
                    program,
                    input,
                } => {
                    let back = self.inbox.clone();
                    self.workers.consult(call, program, input, back);
                }

                Effect::Run(request) => self.workers.run(*request, self.inbox.clone()),
                Effect::Kill { call } => self.workers.kill(&call),

                Effect::Live(live) => {
                    self.stream.live(&live);
                    self.publish(Event::Live(live));
                }

                Effect::Refused { client, key, error } => self.publish(Event::Refused {
                    client,
                    key,
                    error: error.report(false),
                }),

                Effect::Fault(error) => return Err(error),
            }
        }

        self.flush()
    }

    /// Syncs what was written, then shows it.
    fn flush(&mut self) -> Result<()> {
        self.log.sync()?;

        for event in std::mem::take(&mut self.written) {
            self.publish(event);
        }
        Ok(())
    }

    fn show_status(&mut self, now: Now) {
        let status = self.machine.status(now.at);
        let shown = Shown::of(&status);

        if shown != self.shown {
            self.shown = shown;
            self.publish(Event::Status(status));
        }
    }

    fn publish(&mut self, event: Event) {
        self.subscribers
            .retain(|view| view.try_send(event.clone()).is_ok());
    }
}
