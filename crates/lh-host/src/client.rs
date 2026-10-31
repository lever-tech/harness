//! The runtime's client half: the private same-user authority's protocol,
//! the build identity that names it, discovery and autostart, and the
//! length-prefixed JSON frames over its Unix socket. Reads block with a
//! deadline; nothing here sleeps to look again. A view holds two
//! connections: commands, answered one by one, and a watch, answered when
//! the session changes. Admission, replies and queued input are memory-only;
//! a lost response is never resubmitted. The server lives with the engine.
use crate::{
    clock::Clock,
    config::Config,
    executor::Variables,
    file::{self, Directory, Open},
    socket,
};
use lh_core::{
    Task,
    authority::{Failure, Question, Receipt, Returned},
    conversation::PROMPT_LIMIT,
    error::{Error, Fact, Result},
    json,
    policy::Approval,
    record::Settings,
    wire::Effort,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, Read, Write},
    ops::Range,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::MetadataExt,
        net::UnixStream,
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// Bytes of one frame.
pub const FRAME: usize = 8 * 1024 * 1024;
/// How long one frame, one connect, or an authority nobody attached waits.
pub const WAIT: Duration = Duration::from_secs(3);
/// The longest a watch waits for a change before it answers unchanged.
pub const WATCH: Duration = Duration::from_secs(25);
/// Autostarts one view tries before it reports the failure.
pub const STARTS: usize = 3;
/// How often a starting view looks for the authority it launched: often, as a
/// failed look costs one refused connect. `STARTUP_LOOKS` of them bound the
/// start at 5 s.
const STARTUP_POLL: Duration = Duration::from_millis(2);
const STARTUP_LOOKS: usize = 2500;

/// Everything a view cannot read from the session's files, asked whole: the
/// authority it belongs to, the run holding the session, the log length that
/// run published, the prompts waiting to be delivered, the complete set of
/// approvals waiting for an answer, and the inputs sent back to it. There is
/// no cursor: a view that joined late reads the reply and the turn's live
/// file, and asks again.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Status {
    pub incarnation: String,
    /// Ephemeral cache refresh state, including the latest policy decision.
    pub warming: lh_core::warming::Status,
    /// The run holding the session: whether work still runs is this, never
    /// the log's lock.
    pub busy: Option<u64>,
    pub seen: Option<u64>,
    pub queued: Vec<Receipt>,
    pub questions: Vec<Question>,
    pub returned: Vec<Returned>,
    /// The run that ended last and what it reported, when no `Done` of the
    /// log says it. Kept until the next run ends.
    pub failure: Option<Failure>,
    /// How the last run this view admitted itself ended, kept until it
    /// admits another: another view's later run never hides it.
    pub ended: Option<Failure>,
    /// The warnings since the view last asked, with the sequence each was
    /// published at. A warning can echo what the provider said or what was
    /// asked, so no file holds one: they live in this process's memory,
    /// bounded, and a view that joins after them still reads them here.
    pub warnings: Vec<(u64, String)>,
    /// The last run faulted the session's log: views show `LOG_FAILED`
    /// until a run reopens it.
    pub log_failed: bool,
}
/// An admission: its receipt, and the log length its run starts after.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Admission {
    pub receipt: Receipt,
    pub log_end: Option<u64>,
}
/// The one admission a view asks for. `expected` is the run the view saw:
/// idle (`None`) starts work, the same busy run queues a prompt for its next
/// pause, and anything else is `RuntimeChanged`. A non-prompt task never
/// queues. A scripted root is idle-only (`SessionBusy`), takes the one-shot
/// `name`, and never claims another view's returned input.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Admit {
    pub task: Task,
    /// The log length the view read, so work never starts over an unread log.
    pub seen: Option<u64>,
    pub expected: Option<u64>,
    pub scripted: bool,
    pub name: Option<String>,
}
/// What a stop did: stopped the run, found it already stopping, or found it
/// ended before the stop arrived.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stop {
    Stopped,
    AlreadyStopping,
    Ended,
}

/// Clones share both connections and the delivery cursors; they are safe for
/// a background watching thread and foreground commands. A watch never holds
/// the command connection. Open another Client for an independent view.
#[derive(Clone)]
pub struct Client {
    pub session: PathBuf,
    pub incarnation: String,
    /// The authority's name for this view, which the watch connection joins.
    view: String,
    root: PathBuf,
    clock: Clock,
    start: Start,
    commands: Arc<Mutex<Connection>>,
    watch: Arc<Mutex<Option<Connection>>>,
    /// The watch connection's socket, which another thread may shut down,
    /// and whether the watch is closed for good.
    hangup: Arc<Mutex<(Option<UnixStream>, bool)>>,
    cursors: Arc<Mutex<Cursors>>,
    launch: Arc<Launch>,
}
/// What this view has seen and applied of the authority's memory.
struct Cursors {
    /// The run the last reply said holds the session.
    run: Option<u64>,
    /// Applied delivery cursor, never advanced by a snapshot.
    returned: u64,
    offered: u64,
    /// The last warning taken from this authority's memory.
    warnings: u64,
    /// This view may claim returned input whose origin is gone.
    claim: bool,
    /// The first run [`Client::poll`] may still report ended.
    #[cfg(any(test, feature = "testing"))]
    finished: u64,
}
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}
impl Client {
    /// Attach a view, starting the private authority if needed. At 64 control
    /// connections, RuntimeClientLimit refuses before opening a session;
    /// capacity refusal neither retries discovery nor starts another authority.
    pub fn open(
        cfg: &Config,
        path: &Path,
        sessions: &Path,
        name: Option<&str>,
        clock: Clock,
        start: Start,
    ) -> Result<Self> {
        let launch = Arc::new(Launch::capture(cfg)?);
        let sessions = self::sessions(sessions)?;
        let root = sessions.parent().ok_or(Error::new("InvalidPath"))?;
        let session = canonical(path)?;
        let mut connection = connect(root, &clock, start)?;
        let incarnation = connection.incarnation.clone();
        let reply = connection.call(Action::Open {
            path: session.as_os_str().as_bytes().into(),
            sessions: sessions.as_os_str().as_bytes().into(),
            name: name.map(str::to_owned),
        })?;
        let Reply::Opened { busy, view } = reply else {
            return Err(Error::new(Error::RUNTIME_PROTOCOL));
        };
        Ok(Self {
            session,
            incarnation,
            view,
            root: root.to_owned(),
            clock,
            start,
            commands: Arc::new(Mutex::new(connection)),
            watch: Arc::new(Mutex::new(None)),
            hangup: Arc::new(Mutex::new((None, false))),
            cursors: Arc::new(Mutex::new(Cursors {
                run: busy,
                returned: 0,
                offered: 0,
                warnings: 0,
                claim: true,
                #[cfg(any(test, feature = "testing"))]
                finished: 0,
            })),
            launch,
        })
    }
    /// Refresh this view's next idle launch only. Running/queued work keeps
    /// the environment in which it was admitted.
    pub fn configure(&mut self, cfg: &Config) -> Result<()> {
        self.launch = Arc::new(Launch::capture(cfg)?);
        Ok(())
    }
    /// The environment this view's next idle launch carries, for tests.
    #[cfg(any(test, feature = "testing"))]
    pub fn launch(&self) -> &Arc<Launch> {
        &self.launch
    }
    pub fn busy(&self) -> bool {
        self.current_run().is_some()
    }
    /// The run the last reply said holds the session.
    pub fn current_run(&self) -> Option<u64> {
        lock(&self.cursors).run
    }
    /// `RuntimeIncarnation` unless this is the authority a view observed.
    pub fn target(&self, incarnation: &str) -> Result<()> {
        match self.incarnation == incarnation {
            true => Ok(()),
            false => Err(Error::new("RuntimeIncarnation")),
        }
    }
    /// Admit work: see [`Admit`]. Refusal never retries or queues into a
    /// successor run.
    pub fn admit(&self, admit: Admit) -> Result<Admission> {
        valid_task(&admit.task)?;
        if admit
            .name
            .as_deref()
            .is_some_and(|name| !admit.scripted || !lh_core::text::valid_label(name))
        {
            return Err(Error::new("InvalidSettings"));
        }
        let mut connection = lock(&self.commands);
        let returned = {
            let mut cursors = lock(&self.cursors);
            // A script reads its own output; it never receives another's.
            cursors.claim &= !admit.scripted;
            cursors.returned
        };
        let reply = connection.call(Action::Admit {
            admit,
            returned,
            launch: (*self.launch).clone(),
        })?;
        let Reply::Admitted(admission) = reply else {
            return Err(Error::new(Error::RUNTIME_PROTOCOL));
        };
        let mut cursors = lock(&self.cursors);
        cursors.run = Some(admission.receipt.run);
        #[cfg(any(test, feature = "testing"))]
        {
            cursors.finished = admission.receipt.run;
        }
        drop(cursors);
        Ok(admission)
    }
    /// Ask for everything no file holds: the run, the prompts waiting, the
    /// approvals. Whole every time, so a late view catches up with one call.
    /// `claim` says a client is reading this view: only then is an input
    /// whose origin is gone offered here, rather than left recoverable.
    pub fn status(&self, claim: bool) -> Result<Status> {
        let mut connection = lock(&self.commands);
        let (returned, warnings, claim) = self.cursors(claim);
        let reply = connection.call(Action::Status {
            returned,
            warnings,
            claim,
        })?;
        drop(connection);
        let Reply::Status(mut status) = reply else {
            return Err(Error::new(Error::RUNTIME_PROTOCOL));
        };
        self.observe(&mut status);
        Ok(status)
    }
    /// The session's status once its version passes `since`, or after
    /// [`WATCH`] with the same version. It waits on its own connection, so
    /// commands go on meanwhile.
    pub fn watch(&self, since: u64, claim: bool) -> Result<(u64, Status)> {
        let mut slot = lock(&self.watch);
        if slot.is_none() {
            let mut connection = connect(&self.root, &self.clock, self.start)?;
            if connection.incarnation != self.incarnation {
                return Err(Error::new("RuntimeIncarnation"));
            }
            let Reply::Joined = connection.call(Action::Join {
                view: self.view.clone(),
            })?
            else {
                return Err(Error::new(Error::RUNTIME_PROTOCOL));
            };
            let mut hangup = lock(&self.hangup);
            if hangup.1 {
                return Err(Error::new(Error::RUNTIME_DISCONNECTED));
            }
            hangup.0 = Some(connection.stream.try_clone()?);
            drop(hangup);
            *slot = Some(connection);
        }
        let connection = slot.as_mut().expect("joined watch");
        let (returned, warnings, claim) = self.cursors(claim);
        let reply = connection.exchange(
            Action::Watch {
                since,
                returned,
                warnings,
                claim,
            },
            WATCH + WAIT,
        );
        if reply.is_err() {
            *slot = None;
        }
        let Reply::Changed {
            version,
            mut status,
        } = reply?
        else {
            return Err(Error::new(Error::RUNTIME_PROTOCOL));
        };
        drop(slot);
        self.observe(&mut status);
        Ok((version, status))
    }
    /// End this view's watch for good, without asking the runtime: one that
    /// waits returns an error at once, and none starts again.
    pub fn close_watch(&self) {
        let mut hangup = lock(&self.hangup);
        hangup.1 = true;
        if let Some(stream) = hangup.0.take() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
    /// This view with a watch connection of its own, for one more reader
    /// that waits independently and may be closed alone.
    pub fn watcher(&self) -> Self {
        Self {
            watch: Arc::new(Mutex::new(None)),
            hangup: Arc::new(Mutex::new((None, false))),
            ..self.clone()
        }
    }
    /// Whether both handles are the same attached view.
    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.commands, &other.commands)
    }
    /// Tell every view of the session that it changed in a way the runtime
    /// did not make, such as this view's own write to the log: each watch
    /// waiting is answered now, and the next one at once.
    pub fn wake(&self) -> Result<()> {
        match lock(&self.commands).call(Action::Wake)? {
            Reply::Accepted(_) => Ok(()),
            _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
    }
    fn cursors(&self, claim: bool) -> (u64, u64, bool) {
        let cursors = lock(&self.cursors);
        (cursors.returned, cursors.warnings, claim && cursors.claim)
    }
    /// Takes what is new to this view out of a status, and its run.
    fn observe(&self, status: &mut Status) {
        let mut cursors = lock(&self.cursors);
        status
            .returned
            .retain(|input| input.sequence > cursors.offered);
        if let Some(last) = status.returned.last() {
            cursors.offered = cursors.offered.max(last.sequence);
        }
        status
            .warnings
            .retain(|(sequence, _)| *sequence > cursors.warnings);
        if let Some((last, _)) = status.warnings.last() {
            cursors.warnings = cursors.warnings.max(*last);
        }
        cursors.run = status.busy;
    }
    /// Confirm actual delivery of all offered returned inputs through this
    /// sequence. Never call from an editor/background receive channel or an
    /// adapter without a receiving browser. This is idempotent, not a retry
    /// or resubmission; later admissions carry only this applied cursor.
    pub fn acknowledge(&self, through: u64) -> Result<()> {
        let mut connection = lock(&self.commands);
        if through > lock(&self.cursors).offered {
            return Err(Error::new("RuntimeCursor"));
        }
        match connection.call(Action::Acknowledge { through })? {
            Reply::Accepted(_) => {
                if through != 0 {
                    lock(&self.cursors).returned = through;
                }
                Ok(())
            }
            _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
    }
    /// Accept changed settings without waiting for a running turn's log lock.
    /// Idle, the owner writes them now and answers the log range it wrote, so
    /// a view marks exactly its own change seen; busy, they wait for the run.
    pub fn settle(
        &self,
        base: Option<&Settings>,
        now: &Settings,
        effort: Option<Effort>,
    ) -> Result<Option<Range<u64>>> {
        let mut connection = lock(&self.commands);
        let expected = lock(&self.cursors).run;
        match connection.call(Action::Settle {
            expected,
            base: base.cloned(),
            now: now.clone(),
            effort,
        })? {
            Reply::Settled(written) => Ok(written.map(|(start, end)| start..end)),
            _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
    }
    /// One exact question, never a newer run or a retried answer.
    pub fn answer(&self, run: u64, id: u64, approval: Approval) -> Result<bool> {
        match lock(&self.commands).call(Action::Answer { run, id, approval })? {
            Reply::Accepted(accepted) => Ok(accepted),
            _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
    }
    pub fn send_now(&self, run: u64) -> Result<bool> {
        match lock(&self.commands).call(Action::SendNow { run })? {
            Reply::Accepted(accepted) => Ok(accepted),
            _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
    }
    pub fn stop(&self, run: u64) -> Result<Stop> {
        match lock(&self.commands).call(Action::Stop { run })? {
            Reply::Stop(stop) => Ok(stop),
            _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
    }
}

/// The status in the shape tests read it: each ended run reported once.
#[cfg(any(test, feature = "testing"))]
pub struct Update {
    pub questions: Vec<Question>,
    pub finished: Vec<Failure>,
    pub returned: Vec<Returned>,
    pub pending: Vec<Receipt>,
    pub busy: Option<u64>,
    pub log_end: Option<u64>,
}
#[cfg(any(test, feature = "testing"))]
impl Client {
    /// One status as a receiving view reads it; a run's end once.
    pub fn poll(&self) -> Result<Update> {
        let status = self.status(true)?;
        let mut cursors = lock(&self.cursors);
        let finished = status
            .failure
            .filter(|failure| failure.run >= cursors.finished)
            .inspect(|failure| cursors.finished = failure.run + 1)
            .into_iter()
            .collect();
        Ok(Update {
            questions: status.questions,
            finished,
            returned: status.returned,
            pending: status.queued,
            busy: status.busy,
            log_end: status.seen,
        })
    }
    fn admit_as(&self, task: Task, seen: Option<u64>, expected: Option<u64>) -> Result<Receipt> {
        self.admit(Admit {
            task,
            seen,
            expected,
            scripted: false,
            name: None,
        })
        .map(|admission| admission.receipt)
    }
    /// Work against the run this view last saw.
    pub fn start(&self, task: Task, seen: Option<u64>) -> Result<Receipt> {
        self.admit_as(task, seen, self.current_run())
    }
    pub fn submit(&self, text: &str, seen: Option<u64>) -> Result<Receipt> {
        self.start(Task::Prompt(text.into()), seen)
    }
    pub fn submit_target(
        &self,
        text: &str,
        seen: Option<u64>,
        incarnation: &str,
        run: Option<u64>,
    ) -> Result<Receipt> {
        self.target(incarnation)?;
        self.admit_as(Task::Prompt(text.into()), seen, run)
    }
    pub fn start_scripted(
        &self,
        task: Task,
        seen: Option<u64>,
        name: Option<&str>,
    ) -> Result<Admission> {
        self.admit(Admit {
            task,
            seen,
            expected: None,
            scripted: true,
            name: name.map(str::to_owned),
        })
    }
    /// Break the command connection as a lost reply does.
    pub fn sever(&self) {
        lock(&self.commands).broken = true;
    }
    /// Whether this view may claim input whose origin is gone.
    pub fn claims(&self) -> bool {
        lock(&self.cursors).claim
    }
    /// The delivery cursor this view applied.
    pub fn returned(&self) -> u64 {
        lock(&self.cursors).returned
    }
}

// Paths and environment use Unix bytes, not lossy UTF-8. These are private
// transport data and are never included in diagnostics or spawn arguments.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Launch {
    pub config: Vec<u8>,
    pub snapshot: crate::config::Snapshot,
    pub profile: String,
    pub model: String,
    /// The effort chosen over the profile's; the profile's own is in the
    /// snapshot.
    pub effort: Option<Effort>,
    pub variables: Vec<(Vec<u8>, Vec<u8>)>,
    /// The submitting process's directory, where its commands run.
    pub directory: Vec<u8>,
    /// `--auto`, which belongs to the submitting process, not the file.
    pub auto: bool,
}
impl Launch {
    pub fn capture(cfg: &Config) -> Result<Self> {
        let launch = Self {
            config: cfg.path.as_os_str().as_bytes().into(),
            snapshot: cfg.snapshot(),
            profile: cfg.name.clone(),
            model: cfg.profile.model.clone(),
            effort: cfg.effort,
            auto: cfg.auto,
            variables: cfg
                .variables
                .iter()
                .map(|(key, value)| (key.as_bytes().into(), value.as_bytes().into()))
                .collect(),
            directory: std::env::current_dir()?.into_os_string().into_vec(),
        };
        launch.validate()?;
        Ok(launch)
    }
    pub fn validate(&self) -> Result<()> {
        self.snapshot.validate()?;
        let path = |bytes: &[u8]| {
            !bytes.is_empty() && bytes.len() <= 4096 && !bytes.contains(&0) && bytes[0] == b'/'
        };
        if !path(&self.config)
            || !path(&self.directory)
            || !lh_core::text::valid(&self.profile, 128)
            || !lh_core::text::valid(&self.model, 256)
            || self.variables.len() > 4096
        {
            return Err(Error::new("RuntimeEnvironmentLimit"));
        }
        let mut names = std::collections::BTreeSet::new();
        let mut bytes = 0usize;
        for (key, value) in &self.variables {
            bytes = bytes.saturating_add(key.len()).saturating_add(value.len());
            if key.is_empty()
                || key.contains(&0)
                || key.contains(&b'=')
                || value.contains(&0)
                || bytes > lh_core::conversation::PROMPT_LIMIT
                || !names.insert(key)
            {
                return Err(Error::new("RuntimeEnvironmentLimit"));
            }
        }
        Ok(())
    }
    pub fn load(&self) -> Result<Config> {
        self.validate()?;
        let path = PathBuf::from(OsString::from_vec(self.config.clone()));
        let variables = Arc::new(
            Variables::new(
                self.variables
                    .iter()
                    .map(|(key, value)| {
                        (
                            OsString::from_vec(key.clone()),
                            OsString::from_vec(value.clone()),
                        )
                    })
                    .collect(),
            )
            .at(PathBuf::from(OsString::from_vec(self.directory.clone()))),
        );
        let mut cfg = Config::restore(&path, &self.profile, self.snapshot.clone(), variables)?;
        cfg.profile.model.clone_from(&self.model);
        cfg.effort = self.effort;
        cfg.auto = self.auto;
        Ok(cfg)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    pub incarnation: String,
    /// The admission's name, handed back in its receipt so a view can match
    /// the input it sent to the input that came back.
    pub id: u64,
    pub action: Action,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Open {
        path: Vec<u8>,
        sessions: Vec<u8>,
        name: Option<String>,
    },
    /// Make this connection a second one of the view `Open` named: its watch.
    Join {
        view: String,
    },
    Admit {
        admit: Admit,
        /// The delivery cursor this view applied, acknowledged first.
        returned: u64,
        launch: Launch,
    },
    /// The whole of what no file holds: a view that joined late reads the
    /// reply and the turn's live file, and asks this once.
    Status {
        returned: u64,
        warnings: u64,
        /// This view is a live recipient: an input whose origin is gone is
        /// its to recover. A view no client is reading does not claim one.
        claim: bool,
    },
    /// `Status` once the session's version passes `since`.
    Watch {
        since: u64,
        returned: u64,
        warnings: u64,
        claim: bool,
    },
    Acknowledge {
        through: u64,
    },
    /// Answer this view's watch now, or its next one if none waits: a view
    /// that stops watching, or wants a fresh status, says so without a change.
    Wake,
    Settle {
        expected: Option<u64>,
        base: Option<Settings>,
        now: Settings,
        effort: Option<Effort>,
    },
    Answer {
        run: u64,
        id: u64,
        approval: Approval,
    },
    Stop {
        run: u64,
    },
    SendNow {
        run: u64,
    },
}
#[allow(clippy::large_enum_variant)]
#[derive(Serialize, Deserialize)]
#[serde(
    tag = "reply",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Reply {
    Opened {
        busy: Option<u64>,
        view: String,
    },
    Joined,
    Admitted(Admission),
    Status(Status),
    Changed {
        version: u64,
        status: Status,
    },
    /// The log range an idle settle wrote, if it wrote.
    Settled(Option<(u64, u64)>),
    Stop(Stop),
    Accepted(bool),
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub path: Vec<u8>,
    pub digest: [u8; 32],
}
impl Identity {
    pub fn current() -> Result<Self> {
        static CURRENT: OnceLock<Identity> = OnceLock::new();
        if let Some(identity) = CURRENT.get() {
            return Ok(identity.clone());
        }
        let path = std::env::current_exe()?;
        let executable =
            file::read_all(File::open(&path)?, 128 * 1024 * 1024).map_err(|error| {
                match error.name() == "InputLimit" {
                    true => Error::new("RuntimeExecutableLimit"),
                    false => error,
                }
            })?;
        let identity = Self {
            path: path.as_os_str().as_bytes().into(),
            digest: file::sha256(&executable),
        };
        let _ = CURRENT.set(identity.clone());
        Ok(identity)
    }
    /// One runtime name per build. A newer build therefore starts beside an
    /// older one that still holds views, instead of being refused by it.
    fn tag(&self) -> String {
        lh_core::digest::hex(&self.digest[..6])
    }
    pub fn socket_name(&self) -> String {
        format!("runtime-{}.sock", self.tag())
    }
    pub fn lock_name(&self) -> String {
        format!("runtime-{}.lock", self.tag())
    }
    /// Where a runtime that panicked says where.
    pub fn panic_name(&self) -> String {
        format!("runtime-{}.panic", self.tag())
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Greeting {
    pub executable: Identity,
    pub incarnation: String,
}
/// Capacity is reported before the client sends its greeting. This lets an
/// overflow connection receive its refusal even if the server closes at once,
/// without consuming unverified input or exposing executable provenance.
#[derive(Serialize, Deserialize)]
#[serde(
    tag = "status",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum GreetingReply {
    Continue,
    Ready(Greeting),
    Refused(String),
}
fn greeting_reply(stream: &mut UnixStream) -> Result<GreetingReply> {
    match read(stream, WAIT)? {
        GreetingReply::Refused(name) => Err(remote_error(name)),
        reply => Ok(reply),
    }
}
pub fn matches(greeting: &Greeting, executable: &Identity) -> Result<()> {
    // Paths remain provenance, not executable identity: a symlinked launch
    // of the same bytes must attach to the same authority.
    if greeting.executable.digest != executable.digest {
        return Err(Error::new(Error::RUNTIME_IDENTITY));
    }
    Ok(())
}

/// One socket to the authority, after its greeting.
pub struct Connection {
    stream: UnixStream,
    incarnation: String,
    id: u64,
    broken: bool,
}
impl Connection {
    pub fn call(&mut self, action: Action) -> Result<Reply> {
        self.exchange(action, WAIT)
    }
    /// Send one command and read its reply within `wait`.
    fn exchange(&mut self, action: Action, wait: Duration) -> Result<Reply> {
        if self.broken {
            return Err(Error::new(Error::RUNTIME_DISCONNECTED));
        }
        let id = self
            .id
            .checked_add(1)
            .ok_or(Error::new(Error::RUNTIME_PROTOCOL))?;
        let bytes = json::encode(
            &Command {
                incarnation: self.incarnation.clone(),
                id,
                action,
            },
            FRAME,
        )?;
        self.id = id;
        // From the first attempted write onwards, failure says nothing about
        // whether the command was admitted. Never reconnect/resubmit here.
        let mut exchange = || -> Result<Reply> {
            write(&mut self.stream, &bytes)?;
            read(&mut self.stream, wait)
        };
        let reply = match exchange() {
            Ok(reply) => reply,
            Err(_) => {
                self.broken = true;
                return Err(Error::new(Error::RUNTIME_AMBIGUOUS));
            }
        };
        match reply {
            Reply::Failed(name) => Err(remote_error(name)),
            reply => Ok(reply),
        }
    }
}

/// The error an authority named, static when known.
pub fn remote_error(name: String) -> Error {
    // Static engine names stay static; unknown future names are data, not
    // leaked strings masquerading as &'static str.
    let known = match name.as_str() {
        "InvalidPrompt" => Some("InvalidPrompt"),
        "QueueFull" => Some("QueueFull"),
        "SessionBusy" => Some("SessionBusy"),
        "SessionChanged" => Some("SessionChanged"),
        "RuntimeChanged" => Some("RuntimeChanged"),
        "RuntimeStopping" => Some("RuntimeStopping"),
        "RuntimeReturnedPending" => Some("RuntimeReturnedPending"),
        "RuntimeResourceLimit" => Some("RuntimeResourceLimit"),
        "RuntimeSessionLimit" => Some("RuntimeSessionLimit"),
        "RuntimeClientLimit" => Some("RuntimeClientLimit"),
        "RuntimeIdentity" => Some("RuntimeIdentity"),
        "RuntimeProtocol" => Some("RuntimeProtocol"),
        "RuntimeCursor" => Some("RuntimeCursor"),
        "RuntimeEnvironmentLimit" => Some("RuntimeEnvironmentLimit"),
        "RuntimeIncarnation" => Some("RuntimeIncarnation"),
        "RuntimeView" => Some("RuntimeView"),
        "RuntimeInterrupted" => Some("RuntimeInterrupted"),
        "InvalidSettings" => Some("InvalidSettings"),
        _ => None,
    };
    if let Some(name) = known {
        return Error::new(name);
    }
    if name.len() <= 64 && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        Error::new("RuntimeRejected").with(Fact::Reason(name))
    } else {
        Error::new(Error::RUNTIME_PROTOCOL)
    }
}

pub fn sessions(path: &Path) -> Result<PathBuf> {
    file::create_dir(path)?;
    let path = fs::canonicalize(path)?;
    Directory::open(&path)?;
    Ok(path)
}
/// Resolve all existing ancestors, including symlink aliases, without
/// creating a session or taking its log lock while a view is idle.
pub fn canonical(path: &Path) -> Result<PathBuf> {
    let absolute = file::absolute(path)?;
    let mut ancestor = absolute.as_path();
    let mut rest = Vec::new();
    loop {
        match fs::canonicalize(ancestor) {
            Ok(mut path) => {
                for part in rest.iter().rev() {
                    path.push(part);
                }
                return Ok(path);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                rest.push(
                    ancestor
                        .file_name()
                        .ok_or(Error::new("InvalidPath"))?
                        .to_owned(),
                );
                ancestor = ancestor.parent().ok_or(Error::new("InvalidPath"))?;
            }
            Err(error) => return Err(error.into()),
        }
    }
}
pub fn socket(root: &Path, identity: &Identity) -> Result<PathBuf> {
    let path = root.join(identity.socket_name());
    // sockaddr_un.sun_path has 104 bytes on macOS, including its terminator.
    // Reject explicitly, rather than letting bind truncate/alias a pathname.
    if path.as_os_str().as_bytes().len() >= 104 {
        return Err(Error::new("RuntimeSocketPathLimit"));
    }
    Ok(path)
}
/// The socket this build uses under `root`, for tests that assert leftovers.
#[cfg(any(test, feature = "testing"))]
pub fn socket_path(root: &Path) -> Result<PathBuf> {
    socket(root, &Identity::current()?)
}
/// The lock this build's authority holds, for tests that probe it.
#[cfg(any(test, feature = "testing"))]
pub fn lock_name() -> String {
    Identity::current().expect("identity").lock_name()
}
/// The authority's socket, when this user owns it at mode 0600; an owned
/// socket not yet narrowed is `RuntimeStarting`.
pub fn check_socket(path: &Path) -> Result<fs::Metadata> {
    let meta = socket::owned(path)?;
    if meta.mode() & 0o7777 != 0o600 {
        // bind creates the reserved owned name before the authority chmods
        // it. The private parent protects that short window; do not connect
        // until 0600, and retry discovery under the existing lock/attempt bound.
        return Err(Error::new("RuntimeStarting"));
    }
    Ok(meta)
}

/// Starts this build's authority under a root, reporting when it exits: the
/// program's own `__runtime` process, or an in-process server in its tests.
pub type Start = fn(&Path, Clock) -> Result<Arc<AtomicBool>>;

pub fn connect(root: &Path, clock: &Clock, start: Start) -> Result<Connection> {
    Directory::open(root)?;
    let identity = Identity::current()?;
    let path = socket(root, &identity)?;
    let mut launched: Option<Arc<AtomicBool>> = None;
    let mut attempts = 0;
    for _ in 0..STARTUP_LOOKS {
        let connected = (|| -> Result<Connection> {
            check_socket(&path)?;
            let mut stream = socket::connect(&path, WAIT)?;
            socket::peer(&stream)?;
            if !matches!(greeting_reply(&mut stream)?, GreetingReply::Continue) {
                return Err(Error::new(Error::RUNTIME_PROTOCOL));
            }
            write(
                &mut stream,
                &json::encode(
                    &Greeting {
                        executable: identity.clone(),
                        incarnation: String::new(),
                    },
                    4096,
                )?,
            )?;
            let GreetingReply::Ready(greeting) = greeting_reply(&mut stream)? else {
                return Err(Error::new(Error::RUNTIME_PROTOCOL));
            };
            matches(&greeting, &identity)?;
            if !valid_incarnation(&greeting.incarnation) {
                return Err(Error::new(Error::RUNTIME_PROTOCOL));
            }
            Ok(Connection {
                stream,
                incarnation: greeting.incarnation,
                id: 0,
                broken: false,
            })
        })();
        match connected {
            Ok(connection) => return Ok(connection),
            // Discovery/handshake precedes every command. Retry an exiting
            // authority, never an action with an uncertain acceptance result.
            Err(error) if retry_startup(&error) => {
                if startup_available(root, &identity, launched.as_deref(), attempts)? {
                    launched = Some(start(root, clock.clone())?);
                    attempts += 1;
                }
            }
            Err(error) => return Err(startup_error(error)),
        }
        thread::park_timeout(STARTUP_POLL);
    }
    Err(Error::new("RuntimeStartup"))
}
/// A startup failure, with the safe next step when another executable answers.
pub fn startup_error(error: Error) -> Error {
    if matches!(
        error.name(),
        Error::RUNTIME_PROTOCOL | Error::RUNTIME_IDENTITY
    ) {
        error.with(Fact::Detail("next", "the runtime named for this build answers as another executable; finish or cancel its work and close its views, or wait for it to exit, then retry; do not delete sockets or locks".into()))
    } else {
        error
    }
}
/// Whether a failure is discovery's, which a view retries: nothing was sent.
pub fn retry_startup(error: &Error) -> bool {
    matches!(
        error.name(),
        "FileNotFound" | "RuntimeEof" | "BrokenPipe" | "RuntimeStarting"
    ) || [libc::ECONNREFUSED, libc::ECONNRESET]
        .iter()
        .any(|code| error.facts().contains(&Fact::Os(*code)))
}
/// Whether this view may start an authority now: under the attempt bound,
/// its previous child gone, and the authority lock free.
pub fn startup_available(
    root: &Path,
    identity: &Identity,
    previous: Option<&AtomicBool>,
    attempts: usize,
) -> Result<bool> {
    if attempts >= STARTS || previous.is_some_and(|exited| !exited.load(Ordering::Acquire)) {
        return Ok(false);
    }
    // A previous local child must have exited AND no authority may still
    // hold the lock. A competing starter can still win after this probe;
    // the existing flock arbitration makes that harmless.
    let directory = Directory::open(root)?;
    let held = directory.file(&identity.lock_name(), Open::Either)?;
    let free = file::lock(&held)?;
    if free {
        file::unlock(&held);
    }
    Ok(free)
}
/// Only async-signal-safe setsid runs between fork and exec. Setting only
/// a process group would still leave the runtime in the terminal's session.
pub fn detached(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: the child closure calls only POSIX setsid and constructs a raw
    // OS error on failure; it takes no locks and accesses no shared Rust state.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}
/// The program's own detached `__runtime` process: the `Start` of a real
/// view.
pub fn spawn(root: &Path, _clock: Clock) -> Result<Arc<AtomicBool>> {
    use std::process::{Command, Stdio};
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("__runtime")
        .arg("--root")
        .arg(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    detached(&mut command);
    let mut child = command.spawn()?;
    let exited = Arc::new(AtomicBool::new(false));
    let done = exited.clone();
    // Reap our child when it exits, without tying authority lifetime to a
    // view. Startup losers also get reaped; there is no service supervisor.
    thread::Builder::new()
        .name("runtime-child".into())
        .spawn(move || {
            if child.wait().is_ok() {
                done.store(true, Ordering::Release);
            }
        })?;
    Ok(exited)
}
pub fn valid_incarnation(value: &str) -> bool {
    value.len() == 43
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn write(stream: &mut UnixStream, bytes: &[u8]) -> Result<()> {
    if bytes.len() > FRAME {
        return Err(Error::new("RuntimeFrameLimit"));
    }
    let clock = Clock::default();
    let end = clock.now() + WAIT;
    let length = (bytes.len() as u32).to_be_bytes();
    for mut part in [&length[..], bytes] {
        while !part.is_empty() {
            let left = end.saturating_duration_since(clock.now());
            if left.is_zero() {
                return Err(Error::new("Timeout"));
            }
            settable(stream.set_write_timeout(Some(left)))?;
            match stream.write(part) {
                Ok(0) => return Err(Error::new(Error::RUNTIME_EOF)),
                Ok(count) => part = &part[count..],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(())
}
/// One frame, which must begin and end within `wait`.
pub fn read<T: DeserializeOwned>(stream: &mut UnixStream, wait: Duration) -> Result<T> {
    let bytes = incoming(stream, Some(wait))?.ok_or(Error::new(Error::RUNTIME_EOF))?;
    json::parse(&bytes)
}
/// One frame, or `None` at a clean end, whole within `wait`; with `None` its
/// first byte may wait as long as the peer stays, and the rest then has one
/// absolute [`WAIT`] deadline, so a partial frame never holds a reader.
pub fn incoming(stream: &mut UnixStream, wait: Option<Duration>) -> Result<Option<Vec<u8>>> {
    let clock = Clock::default();
    let mut head = [0; 4];
    let end = wait.map(|wait| clock.now() + wait);
    match exact(stream, &mut head[..1], end) {
        Err(error) if error.name() == Error::RUNTIME_EOF => return Ok(None),
        result => result?,
    }
    let end = Some(end.unwrap_or_else(|| clock.now() + WAIT));
    exact(stream, &mut head[1..], end)?;
    let len = u32::from_be_bytes(head) as usize;
    if len == 0 || len > FRAME {
        return Err(Error::new("RuntimeFrameLimit"));
    }
    let mut bytes = vec![0; len];
    exact(stream, &mut bytes, end)?;
    Ok(Some(bytes))
}
/// macOS refuses a socket timeout once the connection is shut down; the
/// read or write that follows then reports the end itself.
fn settable(result: io::Result<()>) -> Result<()> {
    match result {
        Err(error) if error.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        result => Ok(result?),
    }
}
/// Fills `bytes` with blocking reads, each bounded by what is left of `end`.
fn exact(stream: &mut UnixStream, mut bytes: &mut [u8], end: Option<Instant>) -> Result<()> {
    let clock = Clock::default();
    while !bytes.is_empty() {
        let left = match end {
            Some(end) => {
                let left = end.saturating_duration_since(clock.now());
                if left.is_zero() {
                    return Err(Error::new("Timeout"));
                }
                Some(left)
            }
            None => None,
        };
        settable(stream.set_read_timeout(left))?;
        match stream.read(bytes) {
            Ok(0) => return Err(Error::new(Error::RUNTIME_EOF)),
            Ok(count) => bytes = &mut bytes[count..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err(Error::new("Timeout"));
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// A prompt or compaction instruction within the prompt bound, checked
/// before admission on both sides of the socket.
pub fn valid_task(task: &Task) -> Result<()> {
    match task {
        Task::Prompt(text) | Task::Compact(Some(text))
            if !lh_core::text::valid(text, PROMPT_LIMIT) =>
        {
            Err(Error::new("InvalidPrompt"))
        }
        _ => Ok(()),
    }
}
