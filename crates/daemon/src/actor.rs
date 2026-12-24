//! One session, alive. The actor owns the machine and the log, takes one
//! piece of mail at a time, and performs what the machine asks, in order.
//!
//! Two rules make it safe to crash anywhere:
//!
//! - nothing leaves before it is on disk: every record is synced before a
//!   view is shown it and before a worker acts on it;
//! - the log is the state: an actor that fails to write stops, and the next
//!   one starts from what the disk holds.
use crate::{
    draft::Draft,
    log::{self, Log},
};
use lh_client::{
    protocol::{Asked, Attached, Event, Glance, Runtime, Stream, Uploaded, WireError},
    record::{Record, Seq, VERSION},
    roster::{Brief, Ended},
};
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

/// What became of a save of the draft: the owner took it, or it was written
/// from another draft than the one held, which is answered instead.
pub enum Save {
    /// The owner took the save, under the next revision. What it replaced, if
    /// it replaced anything: a draft the new text says nothing of, which is
    /// the person's still and goes to recall rather than be dropped.
    Kept { replaced: Option<String> },
    /// The save was written from another draft than the one held, which is
    /// answered instead.
    Behind(Draft),
}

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
    fn set_meter(&mut self, _snapshot: crate::workers::meter::MeterSnapshot) {}
    fn run(&mut self, call: Job, back: Handle);
    fn kill(&mut self, call: &str);

    /// Whether this worker serves a child of an agent call, which may not
    /// change the tree's agent settings.
    fn is_child_session(&self) -> bool {
        false
    }

    /// Resolves a model name for the session's sub-agents, refusing one the
    /// owner's configuration does not offer.
    fn resolve_agent_model(&self, name: &str) -> Result<String> {
        Ok(name.to_owned())
    }

    /// The session is to go on as `profile`, or as the default with none
    /// named, on the model `model` names, by its name in this file: none is
    /// the profile's own. What the profile asks of it as the configuration
    /// is now, and its shells, each running where the session's shell of that
    /// name does, else where its own launcher says. What was read for it is
    /// kept until `adopt` says whether the session took it. Workers that know
    /// no profiles have none to change to.
    fn remake(&mut self, _profile: &str, _model: Option<&str>, _state: &State) -> Result<Remade> {
        Err(Error::new("ProfileUnchangeable"))
    }

    /// Reloads the session's current profile if any loaded configuration file
    /// changed on disk and the session's effective configuration actually
    /// changed, read for the model `model` names as `remake` reads it. Returns
    /// `Ok(None)` when nothing changed or the session is a child session.
    fn refresh(&mut self, _model: Option<&str>, _state: &State) -> Result<Option<Remade>> {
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

    /// Keeps the last `remake` staged until `adopt` installs it, or drops it
    /// without touching an already pending remake.
    fn accept_remake(&mut self, _accepted: bool) {}

    /// Installs the staged remake so requests and calls from now on use it.
    fn adopt(&mut self) {}

    /// Whether the network has a route out.
    fn reachable(&mut self) -> bool {
        true
    }

    /// Ends `prompt` with the text of each file of `load`, which a person
    /// sends along: `MOUNT/PATH` of any mount of the session's profile, and
    /// with the text of each upload of `attached`, which the session keeps
    /// in its `objects/`, whose media is attached to `files`. Nothing is
    /// added unless all of it is. Workers that know no mounts and keep no
    /// objects have no file to add.
    fn loaded(
        &mut self,
        _prompt: &mut String,
        _files: &mut Vec<lh_core::media::Media>,
        load: &[String],
        attached: &[Attached],
    ) -> Result<()> {
        let name = load.first().cloned().unwrap_or_default();
        Err(match attached.first() {
            Some(file) => Error::new("InvalidPrompt").with(Fact::Reason(format!(
                "{:?} is not an uploaded file",
                file.name
            ))),
            None => Error::new("UnknownMount").with(Fact::Detail("load", name)),
        })
    }

    /// Stores the uploaded `bytes` of the file `name` in the session's
    /// `objects/`, as media its profile takes or as text a prompt may
    /// follow, and answers what it was stored as. Workers that keep no
    /// objects take none.
    fn upload(&mut self, _name: &str, _bytes: &[u8]) -> Result<Uploaded> {
        Err(Error::new("UploadUnsupported"))
    }
}

/// Where things go as they happen: a channel's sender, or whatever a
/// connection does with them. It answers false when nobody is there any
/// more, or is too far behind to go on, and is then dropped.
pub struct Sink<T> {
    send: Box<dyn FnMut(T) -> bool + Send>,
    alive: Option<Box<dyn Fn() -> bool + Send>>,
}

impl<T> Sink<T> {
    pub fn new(send: impl FnMut(T) -> bool + Send + 'static) -> Self {
        Self {
            send: Box::new(send),
            alive: None,
        }
    }

    /// A sink that can be checked for closure without sending an event.
    pub fn guarded(
        alive: impl Fn() -> bool + Send + 'static,
        send: impl FnMut(T) -> bool + Send + 'static,
    ) -> Self {
        Self {
            send: Box::new(send),
            alive: Some(Box::new(alive)),
        }
    }

    pub fn is_alive(&self) -> bool {
        self.alive.as_ref().is_none_or(|alive| alive())
    }

    pub fn send(&mut self, value: T) -> bool {
        (self.send)(value)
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

/// What came of a submitted input: the session took it, or why it did not,
/// or could not be opened to.
pub type Taken = std::result::Result<(), WireError>;

pub type ContextSnapshot = (
    Seq,
    Vec<(lh_client::record::Source, lh_core::conversation::Message)>,
);

pub enum Mail {
    Input(Input),
    /// A submitted input whose sender hears what came of it, and the files a
    /// prompt among them is sent with.
    Submit {
        input: Input,
        load: Vec<String>,
        /// The uploads a prompt among them names, by the digest of their
        /// bytes in the session's `objects/`.
        attached: Vec<Attached>,
        /// Raw `(name, bytes)` media forwarded from a parent session to be
        /// validated and stored in this session's `objects/` before taking the
        /// prompt.
        uploads: Vec<(String, Vec<u8>)>,
        /// Assigned by `Registry::forward_one` so `Report` carries this mark
        /// before `taken` replies to the caller.
        mark: u64,
        taken: Sink<Taken>,
    },
    /// A file sent before a prompt: `bytes`, uploaded as `name`, are stored
    /// in the session's `objects/` and `reply` hears what they became.
    Upload {
        name: String,
        bytes: Vec<u8>,
        reply: Sink<std::result::Result<Uploaded, WireError>>,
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
        view: Sink<Event>,
    },
    /// A view left this session; prune closed sinks so `Report.views` updates promptly.
    Leave,
    /// Up to `limit` records ending at `before`, bounded by `PAGE_BYTES`.
    Read {
        before: Seq,
        limit: usize,
        reply: Sink<Result<(Seq, Vec<Record>)>>,
    },
    /// Return the session's active context slots and current log head `base_seq`.
    Context {
        reply: Sink<Result<ContextSnapshot>>,
    },
    /// The person's draft of this session changed: it is kept beside the log
    /// under the next revision, then every view is told it. A save written
    /// from another draft than the one held is not taken: `reply` hears which
    /// draft was held instead, so that two connections typing at once join
    /// their texts rather than replace one another.
    Draft {
        /// What is typed, and where the caret is in it, in bytes.
        text: String,
        caret: usize,
        /// The revision of the draft this save was written from.
        from: u64,
        /// The connection whose save it is, which the views are told as `by`.
        by: String,
        reply: Sink<Result<Save>>,
    },
    /// A point in the mail: the next report names it, and so says that it
    /// holds everything mailed before.
    Mark(u64),
    /// What a provider said of its plan's rate windows, from an exchange its
    /// session made: kept where `endpoint` is still the one the session runs
    /// at, and told to every view as the runtime changes.
    Limits {
        endpoint: String,
        reading: Box<lh_core::limits::Limits>,
    },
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
    /// A person is at its client: what its tree's `attended` says, and so
    /// whether its turn ending is news. See `roster::Brief::attended`.
    pub attended: bool,
    /// The automatic compaction trigger, not the hard request limit.
    pub context_tokens: Option<u64>,
    /// The owner's input count against that trigger. A log-only report has
    /// no running configuration and says neither.
    pub context_used: Option<u64>,
    /// The running turn's phase.
    pub phase: Option<Phase>,
    /// The call that turn is at.
    pub call: Option<String>,
    /// The call waiting on approval, whole, when the turn is in `Phase::Approval`.
    pub asked: Option<Asked>,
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

/// What a `.brief` holds: one more each time what it holds changes, so
/// that a cache written before is read as stale and replayed rather than
/// taken without what it lacks.
const BRIEF_SHAPE: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
struct BriefKey {
    shape: u32,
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
    attended: bool,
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
        shape: BRIEF_SHAPE,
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
        attended: cached.attended,
        context_tokens: None,
        context_used: None,
        phase: None,
        call: None,
        asked: None,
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
    // A log with no record has no brief to keep, and a cached one would say
    // it was a session that had.
    if !report.saved {
        return;
    }
    let cache = BriefCache {
        key,
        glance: report.glance.clone(),
        attended: report.attended,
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
    /// What the list says of the session `id`: the one way a report becomes a
    /// `Brief`, whether the session runs or is read off its log.
    pub fn brief(&self, id: &str, seen: Option<Seq>) -> Brief {
        let glance = &self.glance;

        Brief {
            id: id.to_owned(),
            saved: self.saved,
            attended: self.attended,
            // The registry sets it: it is the one place that knows the markers.
            archived: false,
            name: glance.name.clone(),
            opening: glance.opening.clone(),
            profile: glance.profile.clone(),
            model: glance.model.clone(),
            turns: glance.turns,
            usage: glance.usage.clone(),
            context_tokens: self.context_tokens,
            context_used: self.context_used,
            active_ms: glance.active_ms,
            phase: self.phase,
            call: self.call.clone(),
            ended: self.ended.clone(),
            seen,
            fault: self.fault.clone(),
        }
    }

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
        let mut records = 0;
        log::scan(dir, |_, record| {
            records += 1;
            state.apply(&record)?;
            Ok(())
        })?;

        let report = Self {
            glance: state.glance().clone(),
            // What the log's grant says a person is at its client: recorded
            // when the session began, and by any attended prompt since.
            attended: state.grant().is_some_and(|grant| grant.tree.attended),
            context_tokens: None,
            context_used: None,
            phase: None,
            call: None,
            asked: None,
            ended: state.ended().cloned(),
            answer: state.last_answer().cloned(),
            views: 0,
            mark: 0,
            gone: true,
            // A log with no record is a session nothing was sent to, which the
            // list does not print: the same as a draft an actor holds.
            saved: records > 0,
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

/// What a provider said of its plan's rate windows, which provider said it,
/// and when: a session that goes on as another profile shows none of it, and
/// a window without a reset grows stale from the mark it came with.
#[derive(Clone)]
struct Latest {
    endpoint: String,
    heard: Moment,
    reading: lh_core::limits::Limits,
}

/// What of a status or runtime affordances a view cannot count by itself.
#[derive(PartialEq)]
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
    subscribers: Vec<Sink<Event>>,
    stream: Stream,
    /// Records written but not synced yet, so not shown yet.
    written: Vec<Event>,
    shown: Shown,
    /// Whoever asked for the warm request that is out, until it ends.
    warming: Option<Sink<Taken>>,
    watcher: Option<Watcher>,
    /// What the last report was about: records, phase, waiting approval, views, mark.
    told: (Seq, Option<At>, Option<String>, usize, u64),
    mark: u64,
    fault: Option<String>,
    /// The home directory of this host, which a view shows as `~`: a view
    /// reads no environment, so a glance carries it.
    home: Option<PathBuf>,
    /// The directory each shell currently runs in, by name.
    current_cwd: BTreeMap<String, PathBuf>,
    /// What the provider last said of its plan's rate windows, and which
    /// provider said it.
    latest: Option<Latest>,
    /// The directory each shell ran in before, by name: where a target of
    /// `-` goes back to.
    previous_cwd: BTreeMap<String, PathBuf>,
    /// What the person has typed in this session and not sent, as the file
    /// beside the log holds it, and the connection whose save it was.
    draft: Draft,
    draft_by: String,
}

/// Reloaded profile fields applied when resuming a saved session.
pub struct ResumedProfile {
    pub frame: Frame,
    pub shells: Vec<Shell>,
    pub agent_descriptions: BTreeMap<String, String>,
    pub default_effort: Option<Effort>,
    /// A model the reopen names that the session does not run on: switched
    /// to as a settings change, so the chosen model is kept.
    pub model: Option<String>,
}

impl<W: Workers> Actor<W> {
    /// A new session in `dir`: `opening` is its `session` record and
    /// whatever else it begins with.
    pub fn create(
        dir: &Directory,
        opening: &[Record],
        config: Config,
        workers: W,
        now: Now,
    ) -> Result<(Self, Receiver<Mail>)> {
        Self::start(|| Log::create(dir), opening, config, workers, now)
    }

    /// A new session in `dir`, a draft until its first record: nothing it
    /// holds is a session before then.
    pub fn draft(
        dir: &Directory,
        opening: &[Record],
        config: Config,
        workers: W,
        now: Now,
    ) -> Result<(Self, Receiver<Mail>)> {
        Self::start(|| Log::draft(dir), opening, config, workers, now)
    }

    fn start(
        log: impl FnOnce() -> Result<Log>,
        opening: &[Record],
        config: Config,
        workers: W,
        now: Now,
    ) -> Result<(Self, Receiver<Mail>)> {
        let state = State::replay(opening)?;
        let mut log = log()?;

        for record in opening {
            log.append(record)?;
        }
        log.sync()?;

        let (machine, first) = Machine::new(config, state)?;
        let (mut actor, mailbox) = Self::around(machine, log, workers);
        actor.perform(first, now)?;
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
        let (mut machine, mut first) = Machine::new(config, state)?;

        // What the profile asks for now, when the owner read it again.
        let mut switch = None;
        if let Some(profile) = profile {
            let (frame, effort) = (profile.frame, profile.default_effort);
            let (shells, said) = (profile.shells, profile.agent_descriptions);
            let reread;
            (machine, reread) = machine.reprofiled(frame, effort, shells, said)?;
            first.extend(reread);
            switch = profile.model;
        }

        let (mut actor, mailbox) = Self::around(machine, log, workers);

        actor.perform(first, now)?;

        // The model named for this reopen: the in-session switch takes it, so
        // its record is the one a switch writes. A refusal ends the reopen.
        if let Some(model) = switch {
            // The effort the session keeps: `reframe` has already moved it to
            // the profile's default if the new model does not offer it.
            let effort = actor
                .machine
                .state()
                .settings()
                .and_then(|settings| settings.effort);
            let change = SettingsChange {
                model: Some(model),
                effort: Some(effort),
                ..SettingsChange::default()
            };
            let effects = actor.switch(Box::new(change), now);
            let refused = effects.iter().find_map(|effect| match effect {
                Effect::Refused(error) | Effect::Fault(error) => Some(error.clone()),
                _ => None,
            });
            if let Some(error) = refused {
                return Err(error);
            }
            actor.perform(effects, now)?;
        }

        let effects = actor.machine.recover(now);
        actor.perform(effects, now)?;
        actor.shown = Shown::of(
            &actor.machine.status(now.at),
            actor.machine.deadline(),
            actor.machine.runtime(),
        );

        Ok((actor, mailbox))
    }

    fn around(machine: Machine, log: Log, workers: W) -> (Self, Receiver<Mail>) {
        let (inbox, mailbox) = mailbox();
        // What was typed and kept before this session was opened again.
        let draft = log
            .dir()
            .ok()
            .and_then(|dir| crate::draft::read(&dir))
            .unwrap_or_default();
        let shown = Shown::of(&None, machine.deadline(), machine.runtime());
        let current_cwd = machine
            .state()
            .shells()
            .iter()
            .filter_map(|shell| shell.cwd.clone().map(|cwd| (shell.name.clone(), cwd)))
            .collect();
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|home| home.is_absolute());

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
            told: (0, None, None, 0, 0),
            mark: 0,
            fault: None,
            home,
            current_cwd,
            latest: None,
            previous_cwd: BTreeMap::new(),
            draft,
            draft_by: String::new(),
        };
        (actor, mailbox)
    }

    /// The draft as every view is told it: what is typed, where the caret
    /// is, whose save it was, and nothing of a record.
    fn draft_event(&self) -> Event {
        Event::Draft {
            text: self.draft.text.clone(),
            caret: self.draft.caret,
            revision: self.draft.revision,
            by: self.draft_by.clone(),
        }
    }

    /// The session at a glance, with the home directory this host shows as `~`.
    fn glance(&self) -> Glance {
        let mut glance = self.machine.state().glance().clone();
        glance.home.clone_from(&self.home);
        // A plan is not billed per token: its usage has no dollars, and the
        // border says so by showing none.
        glance.usage.billing = self.machine.billing();

        glance
    }

    /// Names this session: a `Head`'s catchup must fit one line that carries the name.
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

    /// When the actor wants `Input::Tick` unless other mail comes first: what
    /// the machine waits for, or the mark a reading without a reset grows
    /// stale at.
    pub fn deadline(&self) -> Option<Moment> {
        let aging = self.latest.as_ref().filter(|latest| {
            latest
                .reading
                .windows
                .iter()
                .any(|window| window.reset_ms.is_none())
        });

        [
            self.machine.deadline(),
            aging.map(|latest| latest.heard.after(lh_core::limits::AGE_MS)),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// The thread's body: mail until `Close`, a tick when one is due.
    pub fn run(self, mailbox: Receiver<Mail>, clock: impl Fn() -> Now) {
        self.run_paced(mailbox, None, clock);
    }

    pub(crate) fn run_paced(
        self,
        mailbox: Receiver<Mail>,
        poll_cap: Option<std::time::Duration>,
        clock: impl Fn() -> Now,
    ) {
        crate::run_until_deadline(
            self,
            mailbox,
            |actor| actor.deadline().map(|due| due.since(clock().at)),
            poll_cap,
            || Mail::Input(Input::Tick),
            |actor, mail| actor.deliver(mail, clock()),
        );
    }

    /// Takes one piece of mail. False when the actor is done.
    pub fn deliver(&mut self, mail: Mail, now: Now) -> bool {
        let mut leaves = false;
        let mut asked = false;

        self.age(now);
        match mail {
            Mail::Input(input) => {
                // What nobody keyed has nobody to hear of it.
                let _ = self.take(input, &[], &[], now);
            }

            Mail::Submit {
                input,
                load,
                mut attached,
                uploads,
                mark,
                mut taken,
            } => {
                let mut upload_err = None;
                for (name, bytes) in uploads {
                    match self.workers.upload(&name, &bytes) {
                        Ok(uploaded) => attached.push(Attached {
                            id: uploaded.id,
                            name: uploaded.name,
                        }),
                        Err(error) => {
                            upload_err = Some(WireError::from(&error));
                            break;
                        }
                    }
                }
                let came = match upload_err {
                    Some(error) => Err(error),
                    None => self.take(input, &load, &attached, now),
                };
                if mark > self.mark {
                    self.mark = mark;
                }
                let at = self.show_status(now);
                let gone = self.fault.is_some();
                self.tell(at, gone, false);
                taken.send(came);
                return !gone;
            }

            Mail::Upload {
                name,
                bytes,
                mut reply,
            } => {
                let kept = self
                    .workers
                    .upload(&name, &bytes)
                    .map_err(|error| WireError::from(&error));

                reply.send(kept);
            }

            Mail::Warm { input, done } => self.warm(input, done, now),

            Mail::Draft {
                text,
                caret,
                from,
                by,
                mut reply,
            } => {
                if from != self.draft.revision {
                    let held = self.draft.clone();
                    reply.send(Ok(Save::Behind(held)));
                    return true;
                }

                // A save that says nothing of the draft the owner holds does
                // not drop it: what another connection typed is answered with
                // the save, to be kept with the prompts written before.
                let replaced = (!self.draft.text.trim().is_empty()
                    && !text.contains(&self.draft.text))
                .then(|| self.draft.text.clone());

                let caret = crate::draft::caret(&text, caret);
                let draft = Draft {
                    text,
                    caret,
                    revision: self.draft.revision.saturating_add(1),
                };
                let kept = self
                    .log
                    .dir()
                    .and_then(|dir| crate::draft::write(&dir, &draft));
                let moved = kept.is_ok();
                if moved {
                    self.draft_by = by;
                    self.draft = draft;
                }

                // What the save replaced is kept with the prompts written
                // before by the answer itself, and it is written before any
                // client is told the draft moved: a client that asks recall
                // on hearing of it finds the text there.
                reply.send(kept.map(|()| Save::Kept { replaced }));

                if moved {
                    let event = self.draft_event();
                    self.publish(event);
                }
            }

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
                    glance: Box::new(self.glance()),
                    status: self.machine.status(now.at),
                    runtime: self.runtime(),
                    catchup,
                };
                if let Event::Head { catchup, .. } = &head
                    && !catchup.is_empty()
                    && !Self::fits(self.session.as_deref().unwrap_or(""), &head)
                    && let Event::Head { catchup, .. } = &mut head
                {
                    catchup.clear();
                }

                let mut events = vec![head];

                // What the person has typed and not sent: told with what the
                // session is, so that a client opens where they left it.
                if !self.draft.is_empty() {
                    events.push(self.draft_event());
                }

                events.extend(self.stream.events().into_iter().map(Event::Live));

                if let Some(asked) = self.machine.asked() {
                    events.push(Event::Live(asked));
                }

                self.subscribers.retain(Sink::is_alive);

                if events.into_iter().all(|event| view.send(event)) {
                    self.subscribers.push(view);
                }
            }

            Mail::Leave => {
                self.subscribers.retain(Sink::is_alive);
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

            Mail::Context { mut reply } => {
                let base_seq = self.machine.state().next();
                let slots = self
                    .machine
                    .state()
                    .context()
                    .iter()
                    .map(|slot| (slot.source, (*slot.message).clone()))
                    .collect();
                reply.send(Ok((base_seq, slots)));
            }

            Mail::Mark(mark) => self.mark = mark,

            Mail::Limits { endpoint, reading } => {
                self.latest = Some(Latest {
                    endpoint,
                    heard: now.at,
                    reading: *reading,
                })
            }

            Mail::Retire => {
                asked = true;
                self.subscribers.retain(Sink::is_alive);

                // A view that is gone is found by writing to it.
                let status = self.machine.status(now.at);
                let idle = status.is_none();
                self.publish(Event::Status {
                    status,
                    runtime: self.runtime(),
                });

                leaves = idle && self.subscribers.is_empty();
            }

            Mail::Close => leaves = true,
        }

        let at = self.show_status(now);
        if leaves || self.fault.is_some() {
            let report = self.report(at, true, asked);
            self.leave(report);

            return false;
        }
        self.tell(at, false, asked);

        true
    }

    /// Takes one input, with the files it is sent with, and says what
    /// came of it.
    fn take(
        &mut self,
        mut input: Input,
        load: &[String],
        attached: &[Attached],
        now: Now,
    ) -> Taken {
        if let Err(refused) = self.refresh(&input, now) {
            // Nobody is there to put right what kept it from going on by
            // itself: it waits no longer, and stands as it failed.
            if matches!(input, Input::Due) {
                let effects = self.machine.handle(Input::Resume { on: false }, now);
                let came = self.perform(effects, now);

                self.finish(came)?;
            }

            return Err(refused);
        }

        // A refusal that names no wait may be of a limit the provider names
        // the reset of elsewhere.
        if let Input::Replied { exchange, .. } = &mut input {
            exchange.resets_ms = self.limits().and_then(|limits| limits.resets(now.wall));
        }

        self.opening = self.log.is_draft();

        let effects = match self.along(&mut input, load, attached) {
            Err(refused) => vec![refused],

            Ok(()) => match input {
                // What the host reads before the machine takes it: a
                // profile or a model, and a shell by its name.
                Input::Settings { change }
                    if (change.profile.is_some() || change.model.is_some())
                        && change.frame.is_none()
                        || change.shell.is_some() && change.shells.is_none() =>
                {
                    self.switch(change, now)
                }

                input => self.machine.handle(input, now),
            },
        };

        let came = self.perform(effects, now);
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

        let model = self.machine.model();
        let remade = match self.workers.refresh(model, self.machine.state()) {
            Ok(Some(remade)) => remade,
            Ok(None) => return Ok(()),
            Err(error) => {
                self.workers.accept_remake(false);

                let came = self.perform(vec![Effect::Refused(error)], now);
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
            profile: Some(remade.config.grant.own.profile.clone()),
            effort,
            frame: Some(remade.frame),
            config: Some(remade.config),
            shells,
            agent_descriptions,
            ..SettingsChange::default()
        };

        let effects = self.machine.handle(
            Input::Settings {
                change: Box::new(change),
            },
            now,
        );

        let rejected = |effect: &Effect| matches!(effect, Effect::Refused(_) | Effect::Fault(_));
        let taken = !effects.iter().any(rejected);
        self.workers.accept_remake(taken);

        let came = self.perform(effects, now);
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
        let result = self.take(input, &[], &[], now);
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
    fn along(
        &mut self,
        input: &mut Input,
        load: &[String],
        attached: &[Attached],
    ) -> std::result::Result<(), Effect> {
        let Input::Prompt {
            text, own, files, ..
        } = input
        else {
            return Ok(());
        };
        if load.is_empty() && attached.is_empty() {
            return Ok(());
        }

        let written = text.len();
        self.workers
            .loaded(text, files, load, attached)
            .map_err(Effect::Refused)?;
        if text.len() > written {
            *own = Some(written);
        }

        Ok(())
    }

    /// A change that names a profile, or a shell and the words it runs with,
    /// and not what that means: the workers read that, the machine takes it
    /// (immediately or deferred to the next step), and `Effect::Adopt` swaps
    /// the workers over once the machine commits the settings.
    fn switch(&mut self, mut change: Box<SettingsChange>, now: Now) -> Vec<Effect> {
        if let Err(error) = self.resolve(&mut change) {
            self.workers.accept_remake(false);

            return vec![Effect::Refused(error)];
        }

        let input = Input::Settings { change };
        let effects = self.machine.handle(input, now);

        let rejected = |effect: &Effect| matches!(effect, Effect::Refused(_) | Effect::Fault(_));
        let taken = !effects.iter().any(rejected);
        self.workers.accept_remake(taken);

        effects
    }

    /// Updates the tracked current and previous directories when a settings
    /// record changes where a shell runs, so `-` goes back to its old directory.
    fn track_cwds(&mut self, shells: &[Shell]) {
        for shell in shells {
            match &shell.cwd {
                Some(now) => {
                    if let Some(was) = self.current_cwd.get(&shell.name)
                        && was != now
                    {
                        self.previous_cwd.insert(shell.name.clone(), was.clone());
                    }
                    self.current_cwd.insert(shell.name.clone(), now.clone());
                }
                None => {
                    if let Some(was) = self.current_cwd.remove(&shell.name) {
                        self.previous_cwd.insert(shell.name.clone(), was);
                    }
                }
            }
        }
    }

    /// Fills in what `change` means: the frame, rules and shells of the
    /// profile it names, and the shell it names, resolved where it runs.
    fn resolve(&mut self, change: &mut SettingsChange) -> Result<()> {
        let state = self.machine.state();

        if change.agent_model.is_some()
            || change.agent_effort.is_some()
            || change.agent_max.is_some()
        {
            if self.workers.is_child_session() {
                let why = "only a session a person began changes its sub-agents";
                return Err(Error::new("NotARootSession").with(Fact::Reason(why.into())));
            }
            if let Some(model) = &mut change.agent_model {
                let name = model.trim();
                if name.is_empty() {
                    model.clear();
                } else {
                    *model = self.workers.resolve_agent_model(name)?;
                }
            }
            if let Some(Some(max)) = change.agent_max
                && !(1..=lh_core::record::AGENT_MAX_LIMIT).contains(&max)
            {
                return Err(Error::new("InvalidSettings"));
            }
        }

        if change.profile.is_some() || change.model.is_some() {
            // A change that names no model keeps the one the session has,
            // in force or waiting to be: a profile switch does not reset a
            // chosen model. Only an empty name returns the session to its
            // profile's own.
            let model = match change.model.as_deref() {
                Some(named) => Some(named).filter(|named| !named.is_empty()),
                None => self.machine.model(),
            };
            // No profile named is the one the session is of now.
            let profile = change
                .profile
                .clone()
                .or_else(|| state.settings().map(|settings| settings.profile.clone()))
                .unwrap_or_default();
            let remade = self.workers.remake(&profile, model, state)?;

            change.profile = Some(remade.config.grant.own.profile.clone());
            // An effort asked for with the profile is the one, not the
            // profile's.
            change.effort.get_or_insert(remade.effort);
            change.frame = Some(remade.frame);
            change.config = Some(remade.config);
            change.shells = Some(remade.shells);
            change.agent_descriptions = Some(remade.agent_descriptions);
        }

        if let Some((name, words)) = &change.shell {
            let base = change
                .shells
                .as_deref()
                .unwrap_or_else(|| self.machine.effective_shells());
            let target = if name.is_empty() {
                let first = base.first().map(|shell| shell.name.clone());
                first.ok_or(Error::new("UnknownShell"))?
            } else {
                name.clone()
            };
            let current = base
                .iter()
                .find(|shell| shell.name == target)
                .and_then(|shell| shell.cwd.as_deref());
            let previous = (self.previous_cwd.get(&target)).map(PathBuf::as_path);
            let resolved = self
                .workers
                .launch(&target, words, current, previous, state)?;
            let shells = change
                .shells
                .get_or_insert_with(|| self.machine.effective_shells().to_vec());
            let named = |shell: &&mut Shell| shell.name == target;
            let shell = shells.iter_mut().find(named);

            *shell.ok_or(Error::new("UnknownShell"))? = resolved;
        }

        Ok(())
    }

    /// Does what the machine asks. A refusal is not done but given back,
    /// for whoever sent what was refused: nobody else hears of it.
    fn perform(&mut self, effects: Vec<Effect>, now: Now) -> Result<Option<WireError>> {
        let mut refusal = None;

        for effect in effects {
            // Whatever acts on the records so far waits until they are on
            // disk, and until the owner knows where the session stands.
            if !matches!(effect, Effect::Append(_)) {
                self.flush(now)?;
            }

            match effect {
                Effect::Append(record) => {
                    if self.opening && self.log.is_draft() {
                        self.log.promote();
                    }

                    if let Record::Settings(settings) = record.as_ref()
                        && let Some(shells) = &settings.shells
                    {
                        self.track_cwds(shells);
                    }

                    let seq = self.log.append(&record)?;
                    self.stream.record(&record);

                    let record = Arc::from(record);
                    self.written.push(Event::Record { seq, record });
                }

                Effect::Sync => {}
                Effect::Adopt => {
                    // Another profile, or another file: what the last provider
                    // said of its plan is not this one's, and a file that
                    // drops `limits` must stop saying what it said. The next
                    // request reads it afresh.
                    self.latest = None;
                    self.workers.adopt();
                }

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
                Effect::Run(request) => {
                    let state = self.machine.state();
                    let glance = state.glance();
                    self.workers
                        .set_meter(crate::workers::meter::MeterSnapshot {
                            session_id: self.session.clone().unwrap_or_default(),
                            profile: glance.profile.clone(),
                            model: glance.model.clone(),
                            turn: glance.turns,
                            context_tokens: self.machine.compaction_context().unwrap_or(0),
                            context_window: self.machine.compaction_threshold().unwrap_or(0),
                            input_tokens: glance.usage.prompt,
                            cached_tokens: glance.usage.cached,
                            output_tokens: glance.usage.completion,
                            cost_usd: glance.usage.cost_number(),
                            cost: glance.usage.money().unwrap_or_default(),
                            limits: self
                                .limits()
                                .and_then(|limits| limits.line(now.wall))
                                .unwrap_or_default(),
                        });
                    self.workers.run(*request, self.inbox.clone());
                }
                Effect::Kill { call } => self.workers.kill(&call),

                Effect::Live(live) => {
                    self.stream.live(&live);
                    self.publish(Event::Live(live));
                }

                Effect::Refused(error) => refusal = Some(WireError::from(&error)),

                Effect::Fault(error) => return Err(error),
            }
        }

        self.flush(now)?;
        Ok(refusal)
    }

    /// Syncs what was written, tells the owner where the session stands, then
    /// shows it. The report goes before any record does: a view that has seen
    /// a record finds the registry already knowing the phase, so an archive
    /// asked on a `Done` record is never refused for a session that runs.
    fn flush(&mut self, now: Now) -> Result<()> {
        self.log.sync()?;

        let at = self.machine.status(now.at).map(at);
        self.tell(at, self.fault.is_some(), false);

        for event in std::mem::take(&mut self.written) {
            self.publish(event);
        }
        Ok(())
    }

    /// What the provider last said of its plan's windows, where it is still
    /// the provider this session's frame names.
    fn limits(&self) -> Option<lh_core::limits::Limits> {
        let endpoint = self.machine.state().frame().map(|frame| &frame.endpoint);
        let latest = self
            .latest
            .as_ref()
            .filter(|latest| endpoint == Some(&latest.endpoint))?;

        Some(latest.reading.clone())
    }

    /// Drops what the provider no longer stands behind: a window that names
    /// no reset is only as good as the reading it came in, and one that names
    /// one is the reset's to end. What is left of a reading with nothing in it
    /// is no reading.
    fn age(&mut self, now: Now) {
        let Some(latest) = &mut self.latest else {
            return;
        };
        if now.at.since(latest.heard) < lh_core::limits::AGE_MS {
            return;
        }
        latest.reading.windows.retain(|w| w.reset_ms.is_some());
        if latest.reading.windows.is_empty() {
            self.latest = None;
        }
    }

    /// What a view is told of the runtime, with what the provider says of its
    /// plan's windows where the session still runs at that provider.
    fn runtime(&self) -> Runtime {
        let mut runtime = self.machine.runtime();

        runtime.limits = self.limits();

        runtime
    }

    /// Tells the views a status they have not been told, and returns where
    /// it says the turn is.
    fn show_status(&mut self, now: Now) -> Option<At> {
        let status = self.machine.status(now.at);
        let runtime = self.runtime();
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
        let report = self.report(at, gone, always);
        self.say(report);
    }

    /// Gives the watcher `report`, if there is one.
    /// Lets the log go and says the session has gone, in that order and with
    /// nothing between them.
    ///
    /// The registry starts the session again for the mail that came while it
    /// left, and a log its last owner holds is not free to take: the log goes
    /// first. And the word goes in before this owner is gone in every way:
    /// a panic between the two would leave the registry holding a session
    /// that is gone, with nothing behind it, so nothing is done between them.
    fn leave(&mut self, report: Option<Report>) {
        self.log.close();
        self.say(report);
    }

    fn say(&self, report: Option<Report>) {
        if let (Some(watcher), Some(report)) = (&self.watcher, report) {
            watcher(report);
        }
    }

    /// What the watcher is to hear, if there is news or `always`.
    fn report(&mut self, at: Option<At>, gone: bool, always: bool) -> Option<Report> {
        self.watcher.as_ref()?;

        let asked = (!gone && self.fault.is_none())
            .then(|| self.machine.waiting_approval())
            .flatten();
        let asked_id = asked.as_ref().map(|asked| asked.call.id.clone());
        let about = (
            self.log.len(),
            at,
            asked_id,
            self.subscribers.len(),
            self.mark,
        );
        if about == self.told && !gone && !always {
            return None;
        }
        self.told = about.clone();

        let (phase, call) = about.1.unzip();
        let state = self.machine.state();

        Some(Report {
            glance: self.glance(),
            attended: state.grant().is_some_and(|grant| grant.tree.attended),
            context_tokens: self.machine.compaction_threshold(),
            context_used: self.machine.compaction_context(),
            phase,
            call: call.flatten(),
            asked,
            ended: state.ended().cloned(),
            answer: state.last_answer().cloned(),
            views: self.subscribers.len(),
            mark: self.mark,
            gone,
            saved: !self.log.is_draft(),
            fault: self.fault.clone(),
        })
    }

    /// Whether `event` for `session` fits one transport line.
    fn fits(session: &str, event: &Event) -> bool {
        #[derive(Serialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum Wire<'a> {
            Event { session: &'a str, event: &'a Event },
        }

        crate::transport::encode(
            &Wire::Event { session, event },
            crate::transport::LINE_LIMIT,
        )
        .is_ok()
    }

    fn publish(&mut self, event: Event) {
        self.subscribers.retain_mut(|view| view.send(event.clone()));
    }
}
