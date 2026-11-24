//! One session, alive. The actor owns the machine and the log, takes one
//! piece of mail at a time, and performs what the machine asks, in order.
//!
//! Two rules make it safe to crash anywhere:
//!
//! - nothing leaves before it is on disk: every record is synced before a
//!   view is shown it and before a worker acts on it;
//! - the log is the state: an actor that fails to write stops, and the next
//!   one starts from what the disk holds.
use crate::log::{self, Log};
use lh_core::{
    argv::{Argv, Shell},
    error::{Error, Fact, Result},
    model::Effort,
    record::Frame,
    status::{Phase, Status},
    time::Moment,
};
use lh_host::file::{self, Directory, Open};
use lh_session::{
    fold::State,
    machine::{
        Config, Effect, Input, Job, Machine, Now, Outside, Request, settings::SettingsChange,
    },
    protocol::{Event, Glance, Runtime, Stream, WireError},
    record::{Record, Seq, VERSION},
    roster::Ended,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::os::unix::fs::MetadataExt;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{Receiver, Sender, SyncSender, channel},
    },
};

/// A profile read again for a session: what its requests carry, what the
/// machine holds it to, and its shells.
pub struct Remade {
    pub frame: Frame,
    pub config: Config,
    pub effort: Option<Effort>,
    pub shells: Vec<Shell>,
    pub agent_descriptions: BTreeMap<String, String>,
}

/// What performs a session's effects off its thread. Each method returns at
/// once; the result comes back through `back` as the input the machine's
/// contract names (`Replied`, `Ruled`, `Ran`), exactly once.
pub trait Workers {
    fn request(&mut self, id: u64, request: Request, back: Handle);
    fn abort(&mut self, id: u64);
    fn consult(&mut self, call: String, program: Argv, input: Value, back: Handle);
    fn freeze(
        &mut self,
        call: String,
        sources: Vec<Outside>,
        grant: Arc<lh_core::grant::Grant>,
        back: Handle,
    );
    fn run(&mut self, call: Job, back: Handle);
    fn kill(&mut self, call: &str);
    /// The turn rests for the agents the session started: a prompt from
    /// them under `key` comes back, or `Rested`.
    fn rest(&mut self, key: u64, back: Handle);

    /// The session is to go on as `profile`, or as the default with none
    /// named: what the profile asks of it as the configuration is now, and
    /// its shells, each running where the session's shell of that name does,
    /// else where its own launcher says. What was read for it is kept until
    /// `adopt` says whether the session took it. Workers that know no
    /// profiles have none to change to.
    fn remake(&mut self, _profile: &str, _state: &State) -> Result<Remade> {
        Err(Error::new("ProfileUnchangeable"))
    }

    /// Reloads the session's current profile if any loaded configuration file
    /// changed on disk and the session's effective configuration actually
    /// changed. Returns `Ok(None)` when nothing changed or the session is a
    /// child session.
    fn refresh(&mut self, _state: &State) -> Result<Option<Remade>> {
        Ok(None)
    }

    /// The profile's shell `name`, resolved for the session: `words` say
    /// where it runs from now on, in the directory its commands run in
    /// `current_cwd`, and `previous_cwd` is the directory it ran in before.
    /// Of the profile `remake` read last, while that waits to be adopted.
    fn launch(
        &mut self,
        _name: &str,
        _words: &[String],
        _current_cwd: Option<&Path>,
        _previous_cwd: Option<&Path>,
        _state: &State,
    ) -> Result<Shell> {
        Err(Error::new("ShellUnchangeable"))
    }

    /// The session goes on as the last `remake` said, or as it was.
    fn adopt(&mut self, _taken: bool) {}

    /// Whether the network has a route out.
    fn reachable(&mut self) -> bool {
        true
    }

    /// Ends `prompt` with the text of each file of `load`, which a person
    /// sends along: `MOUNT/PATH` of any mount of the session's profile.
    /// Nothing is added unless all of it is. Workers that know no mounts
    /// have no file to add.
    fn loaded(
        &mut self,
        _prompt: &mut String,
        _files: &mut Vec<lh_core::media::Media>,
        load: &[String],
    ) -> Result<()> {
        let name = load.first().cloned().unwrap_or_default();
        Err(Error::new("UnknownMount").with(Fact::Detail("load", name)))
    }
}

/// Where things go as they happen: a channel's sender, or whatever a
/// connection does with them. It answers false when nobody is there any
/// more, or is too far behind to go on, and is then dropped.
pub struct Sink<T>(Box<dyn FnMut(T) -> bool + Send>);

impl<T> Sink<T> {
    pub fn new(send: impl FnMut(T) -> bool + Send + 'static) -> Self {
        Self(Box::new(send))
    }

    pub fn send(&mut self, value: T) -> bool {
        (self.0)(value)
    }
}

impl<T: Send + 'static> From<Sender<T>> for Sink<T> {
    fn from(sender: Sender<T>) -> Self {
        Self::new(move |value| sender.send(value).is_ok())
    }
}

impl<T: Send + 'static> From<SyncSender<T>> for Sink<T> {
    /// A full channel is a receiver too far behind.
    fn from(sender: SyncSender<T>) -> Self {
        Self::new(move |value| sender.try_send(value).is_ok())
    }
}

/// A broadcast sink that accepts a message together with optional pre-encoded
/// wire bytes (`Arc<[u8]>`), so fan-out encodes once instead of once per peer.
type BroadcastFn<T> = Box<dyn FnMut(&T, Option<&Arc<[u8]>>) -> bool + Send>;

pub struct Broadcast<T>(BroadcastFn<T>);

impl<T> Broadcast<T> {
    pub fn new(send: impl FnMut(&T, Option<&Arc<[u8]>>) -> bool + Send + 'static) -> Self {
        Self(Box::new(send))
    }

    pub fn send(&mut self, value: T) -> bool {
        (self.0)(&value, None)
    }

    pub fn send_encoded(&mut self, value: &T, bytes: Option<&Arc<[u8]>>) -> bool {
        (self.0)(value, bytes)
    }
}

impl<T: Clone + Send + 'static> From<Sender<T>> for Broadcast<T> {
    fn from(sender: Sender<T>) -> Self {
        Self::new(move |value, _| sender.send(value.clone()).is_ok())
    }
}

impl<T: Clone + Send + 'static> From<SyncSender<T>> for Broadcast<T> {
    fn from(sender: SyncSender<T>) -> Self {
        Self::new(move |value, _| sender.try_send(value.clone()).is_ok())
    }
}

impl<T: Clone + Send + 'static> From<Sink<T>> for Broadcast<T> {
    fn from(mut sink: Sink<T>) -> Self {
        Self::new(move |value, _| sink.send(value.clone()))
    }
}

/// What came of a submitted input: the session took it, or why it did not,
/// or could not be opened to.
pub type Taken = std::result::Result<(), WireError>;

pub enum Mail {
    Input(Input),
    /// A submitted input whose sender hears what came of it, and the files a
    /// prompt among them is sent with.
    Submit {
        input: Input,
        load: Vec<String>,
        taken: Sink<Taken>,
    },
    /// A warm request: the session sends its present prefix for the least
    /// answer a provider takes. `done` hears once the exchange is in the
    /// log, or why the session never sent it.
    Warm {
        input: Input,
        done: Sink<Taken>,
    },
    /// A view wants what happens from now on. It first gets `Head` (with
    /// bounded `catchup` when `after` is within budget), and what there is
    /// of a reply or a question. A view that falls behind is dropped, and
    /// subscribes again.
    Subscribe {
        after: Option<Seq>,
        view: Broadcast<Event>,
    },
    /// Up to `limit` records ending at `before`, bounded by `PAGE_BYTES`.
    Read {
        before: Seq,
        limit: usize,
        reply: Sink<Result<(Seq, Vec<Record>)>>,
    },
    /// A point in the mail: the next report names it, and so says that it
    /// holds everything mailed before.
    Mark(u64),
    /// Leave if no turn runs. Either way the next report answers.
    Retire,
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

    /// The mail comes back when the session is gone.
    pub fn mail(&self, mail: Mail) -> std::result::Result<(), Box<Mail>> {
        self.0.send(mail).map_err(|unsent| Box::new(unsent.0))
    }
}

/// A mailbox with nobody behind it yet.
pub fn mailbox() -> (Handle, Receiver<Mail>) {
    let (sender, mailbox) = channel();
    (Handle(sender), mailbox)
}

/// How a session stands, for whoever keeps all of them. An actor sends one
/// whenever a record, the phase, the views or the mark changed.
#[derive(Clone, Debug)]
pub struct Report {
    pub glance: Glance,
    /// The automatic compaction trigger, not the hard request limit.
    pub context_tokens: Option<u64>,
    /// The owner's input count against that trigger. A log-only report has
    /// no running configuration and says neither.
    pub context_used: Option<u64>,
    /// The running turn's phase.
    pub phase: Option<Phase>,
    /// The call that turn is at.
    pub call: Option<String>,
    /// How the last turn ended, while no turn runs.
    pub ended: Option<Ended>,
    /// The last thing the model said in that turn.
    pub answer: Option<Arc<str>>,
    pub views: usize,
    /// The last `Mark` taken.
    pub mark: u64,
    /// The actor is gone: asked to, or on `fault`.
    pub gone: bool,
    /// The session's log is on disk. A session nothing was sent to has
    /// only a draft, and is in no list.
    pub saved: bool,
    pub fault: Option<String>,
}

/// The disposable cache beside a session's log holding its cold `Report`.
pub const BRIEF: &str = ".brief";

const BRIEF_LIMIT: usize = crate::log::RECORD_LIMIT + 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
struct BriefKey {
    version: u32,
    log_ino: u64,
    log_len: u64,
    log_mtime: (i64, i64),
    seen_ino: Option<u64>,
    seen_mtime: Option<(i64, i64)>,
}

#[derive(Deserialize, Serialize)]
struct BriefCache {
    #[serde(flatten)]
    key: BriefKey,
    glance: Glance,
    ended: Option<Ended>,
    answer: Option<String>,
}

fn brief_key(dir: &Directory) -> Option<BriefKey> {
    let log_file = dir.file(log::NAME, Open::Read).ok()?;
    let log_meta = log_file.metadata().ok()?;

    let seen = file::missing(dir.file(crate::registry::SEEN, Open::Read)).ok()?;
    let (seen_ino, seen_mtime) = match seen {
        Some(file) => {
            let meta = file.metadata().ok()?;
            (Some(meta.ino()), Some((meta.mtime(), meta.mtime_nsec())))
        }
        None => (None, None),
    };

    Some(BriefKey {
        version: VERSION,
        log_ino: log_meta.ino(),
        log_len: log_meta.len(),
        log_mtime: (log_meta.mtime(), log_meta.mtime_nsec()),
        seen_ino,
        seen_mtime,
    })
}

fn read_brief(dir: &Directory, expected: BriefKey) -> Option<Report> {
    let file = dir.file(BRIEF, Open::Read).ok()?;
    let bytes = file::read_all(file, BRIEF_LIMIT).ok()?;
    let cached: BriefCache = serde_json::from_slice(&bytes).ok()?;
    if cached.key != expected {
        return None;
    }

    Some(Report {
        glance: cached.glance,
        context_tokens: None,
        context_used: None,
        phase: None,
        call: None,
        ended: cached.ended,
        answer: cached.answer.map(Arc::from),
        views: 0,
        mark: 0,
        gone: true,
        saved: true,
        fault: None,
    })
}

fn write_brief(dir: &Directory, key: BriefKey, report: &Report) {
    let cache = BriefCache {
        key,
        glance: report.glance.clone(),
        ended: report.ended.clone(),
        answer: report.answer.as_deref().map(str::to_owned),
    };
    let Ok(bytes) = serde_json::to_vec(&cache) else {
        return;
    };
    if bytes.len() < BRIEF_LIMIT {
        let _ = file::replace_with(dir, BRIEF, &[&bytes, b"\n"]);
    }
}

impl Report {
    /// The report of a session nobody owns, read from its `.brief` cache when
    /// fresh or replayed from its log otherwise. Never takes the log lock.
    pub fn read(dir: &Directory) -> Result<Self> {
        let key = brief_key(dir);
        if let Some(expected) = key
            && let Some(cached) = read_brief(dir, expected)
        {
            return Ok(cached);
        }

        let mut state = State::default();
        log::scan(dir, |_, record| {
            state.apply(&record)?;
            Ok(())
        })?;

        let report = Self {
            glance: state.glance().clone(),
            context_tokens: None,
            context_used: None,
            phase: None,
            call: None,
            ended: state.ended().cloned(),
            answer: state.last_answer().cloned(),
            views: 0,
            mark: 0,
            gone: true,
            saved: true,
            fault: None,
        };

        if let Some(before) = key
            && brief_key(dir) == Some(before)
        {
            write_brief(dir, before, &report);
        }

        Ok(report)
    }
}

/// Where an actor sends its reports.
pub type Watcher = Box<dyn Fn(Report) + Send>;

/// Where a running turn is: its phase, and the call it is at.
type At = (Phase, Option<String>);

fn at(status: Status) -> At {
    (status.phase, status.call)
}

/// What of a status or runtime affordances a view cannot count by itself.
#[derive(PartialEq, Eq)]
struct Shown {
    status: Option<(u64, lh_core::status::Phase, u32, Option<String>)>,
    retry: Option<u32>,
    deadline: Option<Moment>,
    runtime: Runtime,
}

impl Shown {
    fn of(status: &Option<Status>, deadline: Option<Moment>, runtime: Runtime) -> Self {
        Self {
            status: status
                .as_ref()
                .map(|s| (s.run, s.phase, s.attempt, s.call.clone())),
            retry: status
                .as_ref()
                .and_then(|s| s.retry.as_ref())
                .map(|r| r.attempt),
            deadline,
            runtime,
        }
    }
}

pub struct Actor<W> {
    machine: Machine,
    log: Log,
    /// The input being taken may write the session's first record: then
    /// the draft becomes its log.
    opening: bool,
    workers: W,
    session: Option<String>,
    inbox: Handle,
    subscribers: Vec<Broadcast<Event>>,
    stream: Stream,
    /// Records written but not synced yet, so not shown yet.
    written: Vec<Event>,
    shown: Shown,
    /// Whoever asked for the warm request that is out, until it ends.
    warming: Option<Sink<Taken>>,
    watcher: Option<Watcher>,
    /// What the last report was about: records, phase, views, mark.
    told: (Seq, Option<At>, usize, u64),
    mark: u64,
    fault: Option<String>,
    /// The directory each shell ran in before, by name: where a target of
    /// `-` goes back to.
    previous_cwd: BTreeMap<String, PathBuf>,
}

/// Reloaded profile fields applied when resuming a saved session.
pub struct ResumedProfile {
    pub frame: Frame,
    pub shells: Vec<Shell>,
    pub agent_descriptions: BTreeMap<String, String>,
    pub default_effort: Option<Effort>,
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
        Self::start(|| Log::create(dir), opening, config, workers)
    }

    /// A new session in `dir`, a draft until its first record: nothing it
    /// holds is a session before then.
    pub fn draft(
        dir: &Directory,
        opening: &[Record],
        config: Config,
        workers: W,
    ) -> Result<(Self, Receiver<Mail>)> {
        Self::start(|| Log::draft(dir), opening, config, workers)
    }

    fn start(
        log: impl FnOnce() -> Result<Log>,
        opening: &[Record],
        config: Config,
        workers: W,
    ) -> Result<(Self, Receiver<Mail>)> {
        let state = State::replay(opening)?;
        let mut log = log()?;

        for record in opening {
            log.append(record)?;
        }
        log.sync()?;

        let (machine, first) = Machine::new(config, state)?;
        let (mut actor, mailbox) = Self::around(machine, log, workers);
        actor.perform(first)?;
        actor.shown = Shown::of(&None, actor.machine.deadline(), actor.machine.runtime());

        Ok((actor, mailbox))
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
        Self::resume(log, state, config, None, workers, now)
    }

    /// Continues an already locked and replayed log without opening or
    /// replaying it a second time.
    pub fn resume(
        log: Log,
        state: State,
        config: Config,
        profile: Option<ResumedProfile>,
        workers: W,
        now: Now,
    ) -> Result<(Self, Receiver<Mail>)> {
        let (mut machine, first) = Machine::new(config, state)?;

        // What the profile asks for now, when the owner read it again.
        if let Some(profile) = profile {
            machine.reframe(profile.frame, profile.default_effort)?;
            machine.reshell(profile.shells)?;
            machine.redescribe(profile.agent_descriptions)?;
        }

        let (mut actor, mailbox) = Self::around(machine, log, workers);

        actor.perform(first)?;

        let effects = actor.machine.recover(now);
        actor.perform(effects)?;
        actor.shown = Shown::of(
            &actor.machine.status(now.at),
            actor.machine.deadline(),
            actor.machine.runtime(),
        );

        Ok((actor, mailbox))
    }

    fn around(machine: Machine, log: Log, workers: W) -> (Self, Receiver<Mail>) {
        let (inbox, mailbox) = mailbox();
        let shown = Shown::of(&None, machine.deadline(), machine.runtime());

        let actor = Self {
            machine,
            log,
            opening: false,
            workers,
            session: None,
            inbox,
            subscribers: Vec::new(),
            stream: Stream::default(),
            written: Vec::new(),
            shown,
            warming: None,
            watcher: None,
            told: (0, None, 0, 0),
            mark: 0,
            fault: None,
            previous_cwd: BTreeMap::new(),
        };
        (actor, mailbox)
    }

    /// Names this session so broadcast events pre-encode `Down::Event` once.
    pub fn session(&mut self, id: impl Into<String>) {
        self.session = Some(id.into());
    }

    /// Reports go to `watcher` from now on, the first at once.
    pub fn watch(&mut self, watcher: Watcher, now: Now) {
        self.watcher = Some(watcher);

        let at = self.machine.status(now.at).map(at);
        self.tell(at, false, true);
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
    pub fn run(self, mailbox: Receiver<Mail>, clock: impl Fn() -> Now) {
        crate::run_until_deadline(
            self,
            mailbox,
            |actor| actor.deadline().map(|due| due.since(clock().at)),
            || Mail::Input(Input::Tick),
            |actor, mail| actor.deliver(mail, clock()),
        );
    }

    /// Takes one piece of mail. False when the actor is done.
    pub fn deliver(&mut self, mail: Mail, now: Now) -> bool {
        let mut leaves = false;
        let mut asked = false;

        match mail {
            Mail::Input(input) => {
                // What nobody keyed has nobody to hear of it.
                let _ = self.take(input, &[], now);
            }

            Mail::Submit {
                input,
                load,
                mut taken,
            } => {
                let came = self.take(input, &load, now);

                taken.send(came);
            }

            Mail::Warm { input, done } => self.warm(input, done, now),

            Mail::Subscribe { after, mut view } => {
                let catchup = match after {
                    Some(after) => self
                        .log
                        .read_after(
                            after,
                            crate::transport::PAGE_RECORDS,
                            crate::transport::PAGE_BYTES,
                        )
                        .ok()
                        .flatten()
                        .unwrap_or_default()
                        .into_iter()
                        .map(Arc::new)
                        .collect(),
                    None => Vec::new(),
                };
                let mut head = Event::Head {
                    next: self.log.len(),
                    glance: Box::new(self.machine.state().glance().clone()),
                    status: self.machine.status(now.at),
                    runtime: self.machine.runtime(),
                    catchup,
                };
                if let Event::Head { catchup, .. } = &head
                    && !catchup.is_empty()
                    && Self::encode_event(self.session.as_deref().unwrap_or(""), &head).is_none()
                    && let Event::Head { catchup, .. } = &mut head
                {
                    catchup.clear();
                }

                let mut events = vec![head];

                events.extend(self.stream.events().into_iter().map(Event::Live));

                if let Some(asked) = self.machine.asked() {
                    events.push(Event::Live(asked));
                }

                if events.into_iter().all(|event| view.send(event)) {
                    self.subscribers.push(view);
                }
            }

            Mail::Read {
                before,
                limit,
                mut reply,
            } => {
                reply.send(
                    self.log
                        .read_before(before, limit, crate::transport::PAGE_BYTES),
                );
            }

            Mail::Mark(mark) => self.mark = mark,

            Mail::Retire => {
                asked = true;

                // A view that is gone is found by writing to it.
                let status = self.machine.status(now.at);
                let idle = status.is_none();
                self.publish(Event::Status {
                    status,
                    runtime: self.machine.runtime(),
                });

                leaves = idle && self.subscribers.is_empty();
            }

            Mail::Close => leaves = true,
        }

        let at = self.show_status(now);
        let gone = leaves || self.fault.is_some();
        self.tell(at, gone, asked);

        !gone
    }

    /// Takes one input, with the files it is sent with, and says what
    /// came of it.
    fn take(&mut self, mut input: Input, load: &[String], now: Now) -> Taken {
        self.refresh(&input, now)?;

        self.opening = self.log.is_draft();

        let effects = match self.along(&mut input, load) {
            Err(refused) => vec![refused],

            Ok(()) => match input {
                Input::Settings { change }
                    if change.profile.is_some() && change.frame.is_none()
                        || change.shell.is_some() && change.shells.is_none() =>
                {
                    self.switch(change, now)
                }

                input => self.machine.handle(input, now),
            },
        };

        let came = self.perform(effects);
        self.opening = false;

        let result = self.finish(came);
        if self.warming.is_some()
            && !self.machine.is_warming()
            && let Some(mut done) = self.warming.take()
        {
            done.send(result.clone());
        }
        result
    }

    /// Before an idle session starts a new turn, reloads its profile if any
    /// configuration file changed on disk and the effective configuration
    /// changed. Invalid edited configuration refuses the turn cleanly without
    /// faulting the actor.
    fn refresh(&mut self, input: &Input, now: Now) -> Taken {
        if !self.machine.will_start(input) {
            return Ok(());
        }

        let remade = match self.workers.refresh(self.machine.state()) {
            Ok(Some(remade)) => remade,
            Ok(None) => return Ok(()),
            Err(error) => {
                self.workers.adopt(false);

                let came = self.perform(vec![Effect::Refused(error)]);
                return self.finish(came);
            }
        };

        let state = self.machine.state();
        let current_effort = state.settings().and_then(|settings| settings.effort);
        let effort = (current_effort != remade.effort).then_some(remade.effort);
        let shells = (state.shells() != remade.shells).then_some(remade.shells);
        let current_descriptions = state
            .settings()
            .map(|settings| &settings.agent_descriptions);
        let agent_descriptions = (current_descriptions != Some(&remade.agent_descriptions))
            .then_some(remade.agent_descriptions);
        let change = SettingsChange {
            profile: Some(remade.config.grant.own().profile.clone()),
            effort,
            frame: Some(remade.frame),
            config: Some(remade.config),
            shells,
            agent_descriptions,
            ..SettingsChange::default()
        };

        let before = self.cwds();
        let effects = self.machine.handle(
            Input::Settings {
                change: Box::new(change),
            },
            now,
        );

        let rejected = |effect: &Effect| matches!(effect, Effect::Refused(_) | Effect::Fault(_));
        let taken = !effects.iter().any(rejected);
        self.workers.adopt(taken);

        if taken {
            self.remember(before);
        }

        let came = self.perform(effects);
        self.finish(came)
    }

    fn finish(&mut self, came: Result<Option<WireError>>) -> Taken {
        match came {
            Ok(None) => Ok(()),
            Ok(Some(refusal)) => Err(refusal),

            Err(error) => {
                let fault = WireError::from(&error);
                self.publish(Event::Fault(fault.clone()));
                self.fault = Some(fault.summary.clone());

                // Nobody will finish a warm of a session that faulted.
                if let Some(mut done) = self.warming.take() {
                    done.send(Err(fault.clone()));
                }

                Err(fault)
            }
        }
    }

    /// Takes a warm request and keeps its sender's answer until the session
    /// is back from the provider. One warm at a time: while one is out the
    /// session is busy, as the machine says of any input that comes then.
    fn warm(&mut self, input: Input, mut done: Sink<Taken>, now: Now) {
        if self.warming.is_some() {
            done.send(Err(WireError::from(&Error::new("SessionBusy"))));
            return;
        }

        self.warming = Some(done);
        let result = self.take(input, &[], now);
        if self.warming.is_some()
            && !self.machine.is_warming()
            && let Some(mut done) = self.warming.take()
        {
            done.send(result);
        }
    }

    /// A prompt sent with files ends with their text before the machine
    /// has it: the log holds what the model reads. A file that cannot be
    /// read refuses the prompt.
    fn along(&mut self, input: &mut Input, load: &[String]) -> std::result::Result<(), Effect> {
        let Input::Prompt {
            text, own, files, ..
        } = input
        else {
            return Ok(());
        };
        if load.is_empty() {
            return Ok(());
        }

        let written = text.len();
        self.workers
            .loaded(text, files, load)
            .map_err(Effect::Refused)?;
        if text.len() > written {
            *own = Some(written);
        }

        Ok(())
    }

    /// A change that names a profile, or a shell and the words it runs with,
    /// and not what that means: the workers read that, the machine takes it,
    /// and then the workers go on with what they read. A session at work
    /// reads nothing: the machine refuses it.
    fn switch(&mut self, mut change: Box<SettingsChange>, now: Now) -> Vec<Effect> {
        // Where each shell ran until now: one the session takes elsewhere
        // keeps its old directory for the target `-`.
        let before = self.cwds();

        if self.machine.is_idle()
            && let Err(error) = self.resolve(&mut change)
        {
            self.workers.adopt(false);

            return vec![Effect::Refused(error)];
        }

        let input = Input::Settings { change };
        let effects = self.machine.handle(input, now);

        let refused = |effect: &Effect| matches!(effect, Effect::Refused(_));
        let taken = !effects.iter().any(refused);
        self.workers.adopt(taken);

        if taken {
            self.remember(before);
        }

        effects
    }

    /// Where each of the session's shells runs now.
    fn cwds(&self) -> Vec<(String, Option<PathBuf>)> {
        let cwd = |shell: &Shell| (shell.name.clone(), shell.cwd.clone());

        (self.machine.state().shells().iter()).map(cwd).collect()
    }

    /// A shell that moved leaves the directory it ran in before, which is
    /// where a target of `-` goes back to.
    fn remember(&mut self, before: Vec<(String, Option<PathBuf>)>) {
        for (name, was) in before {
            let Some(was) = was else {
                continue;
            };
            if self.cwd(&name).as_ref() != Some(&was) {
                self.previous_cwd.insert(name, was);
            }
        }
    }

    /// The directory the shell `name` runs in now, when it has one.
    fn cwd(&self, name: &str) -> Option<PathBuf> {
        let shell = self.machine.state().shell(name)?;

        shell.cwd.clone()
    }

    /// Fills in what `change` means: the frame, rules and shells of the
    /// profile it names, and the shell it names, resolved where it runs.
    fn resolve(&mut self, change: &mut SettingsChange) -> Result<()> {
        let state = self.machine.state();

        if let Some(profile) = &change.profile {
            let remade = self.workers.remake(profile, state)?;

            change.profile = Some(remade.config.grant.own().profile.clone());
            // An effort asked for with the profile is the one, not the
            // profile's.
            change.effort.get_or_insert(remade.effort);
            change.frame = Some(remade.frame);
            change.config = Some(remade.config);
            change.shells = Some(remade.shells);
            change.agent_descriptions = Some(remade.agent_descriptions);
        }

        if let Some((name, words)) = &change.shell {
            let target = if name.is_empty() {
                let first = change
                    .shells
                    .as_deref()
                    .unwrap_or_else(|| state.shells())
                    .first()
                    .map(|shell| shell.name.clone());
                first.ok_or(Error::new("UnknownShell"))?
            } else {
                name.clone()
            };
            let current = state.shell(&target).and_then(|shell| shell.cwd.as_deref());
            let previous = (self.previous_cwd.get(&target)).map(PathBuf::as_path);
            let resolved = self
                .workers
                .launch(&target, words, current, previous, state)?;
            let shells = change.shells.get_or_insert_with(|| state.shells().to_vec());
            let named = |shell: &&mut Shell| shell.name == target;
            let shell = shells.iter_mut().find(named);

            *shell.ok_or(Error::new("UnknownShell"))? = resolved;
        }

        Ok(())
    }

    /// Does what the machine asks. A refusal is not done but given back,
    /// for whoever sent what was refused: nobody else hears of it.
    fn perform(&mut self, effects: Vec<Effect>) -> Result<Option<WireError>> {
        let mut refusal = None;

        for effect in effects {
            // Whatever acts on the records so far waits until they are on disk.
            if !matches!(effect, Effect::Append(_)) {
                self.flush()?;
            }

            match effect {
                Effect::Append(record) => {
                    if self.opening && self.log.is_draft() {
                        self.log.promote();
                    }

                    let seq = self.log.append(&record)?;
                    self.stream.record(&record);

                    let record = Arc::from(record);
                    self.written.push(Event::Record { seq, record });
                }

                Effect::Sync => {}

                Effect::Request { id, request } => {
                    self.workers.request(id, *request, self.inbox.clone());
                }
                Effect::Probe => {
                    let online = self.workers.reachable();
                    self.inbox.send(Input::Probed { online });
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

                Effect::Freeze { call, sources } => self.workers.freeze(
                    call,
                    sources,
                    self.machine
                        .state()
                        .grant()
                        .expect("a machine has a grant")
                        .clone(),
                    self.inbox.clone(),
                ),
                Effect::Run(request) => self.workers.run(*request, self.inbox.clone()),
                Effect::Kill { call } => self.workers.kill(&call),
                Effect::Rest { key } => self.workers.rest(key, self.inbox.clone()),

                Effect::Live(live) => {
                    self.stream.live(&live);
                    self.publish(Event::Live(live));
                }

                Effect::Refused(error) => refusal = Some(WireError::from(&error)),

                Effect::Fault(error) => return Err(error),
            }
        }

        self.flush()?;
        Ok(refusal)
    }

    /// Syncs what was written, then shows it.
    fn flush(&mut self) -> Result<()> {
        self.log.sync()?;

        for event in std::mem::take(&mut self.written) {
            self.publish(event);
        }
        Ok(())
    }

    /// Tells the views a status they have not been told, and returns where
    /// it says the turn is.
    fn show_status(&mut self, now: Now) -> Option<At> {
        let status = self.machine.status(now.at);
        let runtime = self.machine.runtime();
        let shown = Shown::of(&status, self.machine.deadline(), runtime.clone());

        if shown != self.shown {
            self.shown = shown;
            self.publish(Event::Status {
                status: status.clone(),
                runtime,
            });
        }
        status.map(at)
    }

    /// Reports, if there is news or `always`.
    fn tell(&mut self, at: Option<At>, gone: bool, always: bool) {
        let Some(watcher) = &self.watcher else {
            return;
        };

        let about = (self.log.len(), at, self.subscribers.len(), self.mark);
        if about == self.told && !gone && !always {
            return;
        }
        self.told = about.clone();

        let (phase, call) = about.1.unzip();
        let state = self.machine.state();

        watcher(Report {
            glance: state.glance().clone(),
            context_tokens: self.machine.compaction_threshold(),
            context_used: self.machine.compaction_context(),
            phase,
            call: call.flatten(),
            ended: state.ended().cloned(),
            answer: state.last_answer().cloned(),
            views: self.subscribers.len(),
            mark: self.mark,
            gone,
            saved: !self.log.is_draft(),
            fault: self.fault.clone(),
        });
    }

    fn encode_event(session: &str, event: &Event) -> Option<Arc<[u8]>> {
        #[derive(Serialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum Wire<'a> {
            Event { session: &'a str, event: &'a Event },
        }

        crate::transport::encode(
            &Wire::Event { session, event },
            crate::transport::LINE_LIMIT,
        )
        .ok()
        .map(Arc::from)
    }

    fn publish(&mut self, event: Event) {
        if self.subscribers.is_empty() {
            return;
        }

        let bytes = self
            .session
            .as_deref()
            .and_then(|session| Self::encode_event(session, &event));

        self.subscribers
            .retain_mut(|view| view.send_encoded(&event, bytes.as_ref()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_session::protocol::Down;

    #[test]
    fn publish_pre_encodes_once_and_shares_arc_bytes_with_exact_wire_format() {
        let dir = lh_testkit::tempdir();
        let session_dir = Directory::create(&dir.path().join("s1")).unwrap();
        let opening: Vec<Record> = serde_json::from_value(serde_json::json!([
            {
                "type": "session",
                "version": VERSION,
                "shells": [{"name": "shell", "launcher": ["sh", "-c"]}],
                "directory": "/",
                "created_ms": 1
            },
            {
                "type": "frame",
                "endpoint": "https://example.test/v1",
                "wire": "chat_completions",
                "model": "m",
                "max_tokens": null,
                "instructions": "be brief",
                "tools": [{"name": "shell", "parameters": {"properties": {}}}],
                "extra_body": null,
                "cache_ttl": null
            }
        ]))
        .unwrap();
        struct Noop;
        impl Workers for Noop {
            fn request(&mut self, _: u64, _: Request, _: Handle) {}
            fn abort(&mut self, _: u64) {}
            fn consult(&mut self, _: String, _: Argv, _: Value, _: Handle) {}
            fn freeze(
                &mut self,
                _: String,
                _: Vec<Outside>,
                _: Arc<lh_core::grant::Grant>,
                _: Handle,
            ) {
            }
            fn run(&mut self, _: Job, _: Handle) {}
            fn kill(&mut self, _: &str) {}
            fn rest(&mut self, _: u64, _: Handle) {}
        }

        let (mut actor, _mailbox) =
            Actor::create(&session_dir, &opening, Config::default(), Noop).unwrap();
        actor.session("sess-1");

        let (tx1, rx1) = channel::<Option<Arc<[u8]>>>();
        let (tx2, rx2) = channel::<Option<Arc<[u8]>>>();
        actor.subscribers.push(Broadcast::new(move |_, bytes| {
            tx1.send(bytes.cloned()).is_ok()
        }));
        actor.subscribers.push(Broadcast::new(move |_, bytes| {
            tx2.send(bytes.cloned()).is_ok()
        }));

        let event = Event::Status {
            status: None,
            runtime: Runtime::default(),
        };
        actor.publish(event.clone());

        let first = rx1.recv().unwrap().expect("pre-encoded bytes");
        let second = rx2.recv().unwrap().expect("pre-encoded bytes");
        assert!(Arc::ptr_eq(&first, &second));

        let expected = crate::transport::encode(
            &Down::Event {
                session: "sess-1".into(),
                event,
            },
            crate::transport::LINE_LIMIT,
        )
        .unwrap();
        assert_eq!(&*first, &expected[..]);
    }
}
