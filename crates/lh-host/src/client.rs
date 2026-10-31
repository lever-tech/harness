//! The runtime's client half: the private same-user authority's protocol,
//! the build identity that names it, discovery and autostart, and the
//! length-prefixed JSON frames over its Unix socket. Connections are
//! commands, not event push queues: slow views never participate in engine
//! callbacks. Admission, replies and queued input are memory-only; a lost
//! response is never resubmitted. The server lives with the engine.
use crate::{
    clock::Clock,
    config::Config,
    executor::Variables,
    file::{self, Directory, Open},
    socket,
};
#[cfg(any(test, feature = "testing"))]
use lh_core::authority::Finished;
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
    io::{self, Write},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::MetadataExt,
            net::UnixStream,
        },
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

/// Bytes of one frame.
pub const FRAME: usize = 8 * 1024 * 1024;
/// A command's own name for itself: 16 random bytes that a retry reuses, so
/// the authority answers the command once even across a reconnect.
pub const KEY: usize = 16;
/// How long one frame, one connect, or an authority nobody attached waits.
pub const WAIT: Duration = Duration::from_secs(3);
/// Autostarts one view tries before it reports the failure.
pub const STARTS: usize = 3;
/// The longest a frame wait sleeps between looks.
pub const POLL: Duration = Duration::from_millis(20);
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
    pub busy: Option<u64>,
    pub seen: Option<u64>,
    pub queued: Vec<Receipt>,
    pub questions: Vec<Question>,
    pub returned: Vec<Returned>,
    /// The run that ended last and what it reported, when no `Done` of the
    /// log says it. Kept until the next run starts.
    pub failure: Option<Failure>,
    /// The warnings since the view last asked, with the sequence each was
    /// published at. A warning can echo what the provider said or what was
    /// asked, so no file holds one: they live in this process's memory,
    /// bounded, and a view that joins after them still reads them here.
    pub warnings: Vec<(u64, String)>,
    /// The last run faulted the session's log: views show `LOG_FAILED`
    /// until a run reopens it.
    pub log_failed: bool,
}

/// A test-only snapshot of the authority, at one moment: the questions, the
/// completed runs and the waiting input, with the log length they stood at.
#[cfg(any(test, feature = "testing"))]
#[derive(Serialize, Deserialize)]
pub struct Update {
    pub questions: Vec<Question>,
    pub finished: Vec<Finished>,
    pub returned: Vec<Returned>,
    pub pending: Vec<Receipt>,
    pub busy: Option<u64>,
    pub log_end: Option<u64>,
    pub resync: bool,
    pub finished_cursor: u64,
    pub returned_cursor: u64,
}
/// A scripted root's own admission, captured before its engine can emit.
/// Read durable output after log_end, and stop at this receipt's Finished.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Admission {
    pub receipt: Receipt,
    pub log_end: Option<u64>,
    // A separate bounded completion replay stream; not a public run target.
    pub finished_cursor: u64,
}

/// Clones share a command connection and polling cursor; they are safe for a
/// background polling thread and foreground commands. Open another Client
/// for an independently selected view and cursor.
#[derive(Clone)]
pub struct Client {
    pub session: PathBuf,
    pub incarnation: String,
    connection: Arc<Mutex<Connection>>,
    launch: Arc<Launch>,
}
impl Client {
    /// Attach a view, starting the private authority if needed. At 64 control
    /// connections, RuntimeClientLimit refuses before opening a session;
    /// capacity refusal neither retries discovery nor starts another authority.
    pub fn open(
        cfg: &Config,
        path: &Path,
        sessions: &Path,
        seen: Option<u64>,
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
            seen,
            name: name.map(str::to_owned),
        })?;
        let Reply::Opened { busy } = reply else {
            return Err(Error::new(Error::RUNTIME_PROTOCOL));
        };
        connection.run = busy;
        Ok(Self {
            session,
            incarnation,
            connection: Arc::new(Mutex::new(connection)),
            launch,
        })
    }
    /// Refresh this view's next idle launch only. Running/queued work keeps
    /// the environment in which it was admitted.
    pub fn configure(&mut self, cfg: &Config) -> Result<()> {
        self.launch = Arc::new(Launch::capture(cfg)?);
        Ok(())
    }
    /// The shared command connection, for tests that inspect its cursors.
    #[cfg(any(test, feature = "testing"))]
    pub fn connection(&self) -> &Arc<Mutex<Connection>> {
        &self.connection
    }
    /// The environment this view's next idle launch carries, for tests.
    #[cfg(any(test, feature = "testing"))]
    pub fn launch(&self) -> &Arc<Launch> {
        &self.launch
    }
    pub fn busy(&self) -> bool {
        self.current_run().is_some()
    }
    pub fn current_run(&self) -> Option<u64> {
        self.connection
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .run
    }
    pub fn start(&self, task: Task, seen: Option<u64>) -> Result<Receipt> {
        self.admit(task, seen, false)
    }
    /// Admit one idle-only, noninteractive scripted root into the shared
    /// authority. Open with no attachment name; pass the one-shot name here.
    /// Busy refuses SessionBusy without changing names or queued work. Polls
    /// start at the returned fence and never claim another origin's recovery.
    pub fn start_scripted(
        &self,
        task: Task,
        seen: Option<u64>,
        name: Option<&str>,
    ) -> Result<Admission> {
        valid_task(&task)?;
        if name.is_some_and(|name| !lh_core::text::valid_label(name)) {
            return Err(Error::new("InvalidSettings"));
        }
        let mut connection = self.connection.lock().unwrap_or_else(|e| e.into_inner());
        connection.claim = false;
        let reply = connection.call(Action::StartScripted {
            task,
            seen,
            name: name.map(str::to_owned),
            launch: (*self.launch).clone(),
        })?;
        let Reply::Admitted(admission) = reply else {
            return Err(Error::new(Error::RUNTIME_PROTOCOL));
        };
        connection.run = Some(admission.receipt.run);
        // Completions older than this admission are another view's to report.
        connection.finished = admission.receipt.run;
        Ok(admission)
    }
    /// Break the shared connection as a lost reply does.
    #[cfg(any(test, feature = "testing"))]
    pub fn sever(&self) {
        self.connection
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sever();
    }
    #[cfg(any(test, feature = "testing"))]
    pub fn submit(&self, text: &str, seen: Option<u64>) -> Result<Receipt> {
        if !lh_core::text::valid(text, lh_core::conversation::PROMPT_LIMIT) {
            return Err(Error::new("InvalidPrompt"));
        }
        self.admit(Task::Prompt(text.into()), seen, true)
    }
    /// Submit to exactly the authority/run observed by a front end. Polling
    /// this Client does not replace that target: None requires idle, Some(run)
    /// requires that same run still busy. Refusal never retries or queues into
    /// a successor.
    /// Pass the observed log cutoff in seen for idle history validation too.
    pub fn submit_target(
        &self,
        text: &str,
        seen: Option<u64>,
        incarnation: &str,
        run: Option<u64>,
    ) -> Result<Receipt> {
        if !lh_core::text::valid(text, lh_core::conversation::PROMPT_LIMIT) {
            return Err(Error::new("InvalidPrompt"));
        }
        let mut connection = self.connection.lock().unwrap_or_else(|e| e.into_inner());
        if connection.incarnation != incarnation {
            return Err(Error::new("RuntimeIncarnation"));
        }
        let returned = connection.returned;
        let reply = connection.call(Action::SubmitTarget {
            text: text.into(),
            seen,
            expected: run,
            returned,
            launch: (*self.launch).clone(),
        })?;
        let Reply::Accepted(receipt) = reply else {
            return Err(Error::new(Error::RUNTIME_PROTOCOL));
        };
        connection.run = Some(receipt.run);
        connection.finished = receipt.run;
        Ok(receipt)
    }
    fn admit(&self, task: Task, seen: Option<u64>, queue: bool) -> Result<Receipt> {
        valid_task(&task)?;
        let mut connection = self.connection.lock().unwrap_or_else(|e| e.into_inner());
        let expected = connection.run;
        let returned = connection.returned;
        let reply = connection.call(Action::Admit {
            task,
            seen,
            queue,
            expected,
            returned,
            launch: (*self.launch).clone(),
        })?;
        let Reply::Accepted(receipt) = reply else {
            return Err(Error::new(Error::RUNTIME_PROTOCOL));
        };
        connection.run = Some(receipt.run);
        connection.finished = receipt.run;
        Ok(receipt)
    }
    /// The authority at one moment, for tests: the `Status` in the shape the
    /// old polling protocol carried. A completion reaches this view once, as a
    /// `Done` reaches a reader of the log.
    #[cfg(any(test, feature = "testing"))]
    pub fn poll(&self) -> Result<Update> {
        // A poll is a receive: an input whose origin is gone is offered here.
        let status = self.status(true)?;
        let mut connection = self.connection.lock().unwrap_or_else(|e| e.into_inner());
        let finished = status
            .failure
            .filter(|failure| failure.run >= connection.finished)
            .map(|failure| {
                connection.finished = failure.run + 1;
                Finished {
                    run: failure.run,
                    recorded: failure.recorded,
                    done: None,
                    diagnostic: failure.diagnostic,
                    outcome: failure.outcome,
                    error: failure.error,
                    log_end: status.seen,
                    sequence: 0,
                }
            })
            .into_iter()
            .collect();
        Ok(Update {
            questions: status.questions,
            finished,
            returned: status.returned,
            pending: status.queued,
            busy: status.busy,
            log_end: status.seen,
            resync: false,
            finished_cursor: connection.finished,
            returned_cursor: connection.returned,
        })
    }
    /// Ask for everything no file holds: the run, the prompts waiting, the
    /// approvals. Whole every time, so a late view catches up with one call.
    /// `claim` says a client is reading this view: only then is an input
    /// whose origin is gone offered here, rather than left recoverable.
    pub fn status(&self, claim: bool) -> Result<Status> {
        let mut connection = self.connection.lock().unwrap_or_else(|e| e.into_inner());
        let action = Action::Status {
            returned: connection.returned,
            warnings: connection.warnings,
            claim: claim && connection.claim,
        };
        let Reply::Status(mut status) = connection.call(action)? else {
            return Err(Error::new(Error::RUNTIME_PROTOCOL));
        };
        status
            .returned
            .retain(|input| input.sequence > connection.offered);
        if let Some(last) = status.returned.last() {
            connection.offered = connection.offered.max(last.sequence);
        }
        if let Some((last, _)) = status.warnings.last() {
            connection.warnings = connection.warnings.max(*last);
        }
        connection.run = status.busy;
        Ok(status)
    }
    /// Confirm actual delivery of all offered returned inputs through this
    /// sequence. Never call from an editor/background receive channel or an
    /// adapter without a receiving browser. This is idempotent, not a retry
    /// or resubmission; later admissions carry only this applied cursor.
    pub fn acknowledge(&self, through: u64) -> Result<()> {
        let mut connection = self.connection.lock().unwrap_or_else(|e| e.into_inner());
        if through > connection.offered {
            return Err(Error::new("RuntimeCursor"));
        }
        match connection.call(Action::Acknowledge { through })? {
            Reply::Changed(_) => {
                if through != 0 {
                    connection.returned = through;
                }
                Ok(())
            }
            _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
    }
    /// Accept changed settings without waiting for a running turn's log lock.
    /// Only fields changed from base are merged. An effort, when supplied,
    /// updates the newest frame after accepted work finishes, never an
    /// active request or an already accepted follow-up's launch.
    pub fn settle(
        &self,
        base: Option<&Settings>,
        now: &Settings,
        effort: Option<Effort>,
    ) -> Result<()> {
        let mut connection = self.connection.lock().unwrap_or_else(|e| e.into_inner());
        let expected = connection.run;
        match connection.call(Action::Settle {
            expected,
            base: base.cloned(),
            now: now.clone(),
            effort,
        })? {
            Reply::Changed(_) => Ok(()),
            _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
    }
    pub fn answer(&self, run: u64, id: u64, approval: Approval) -> Result<bool> {
        let mut connection = self.connection.lock().unwrap_or_else(|e| e.into_inner());
        match connection.call(Action::Answer { run, id, approval })? {
            Reply::Changed(changed) => Ok(changed),
            _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
    }
    /// Interrupt exactly this run and restart with all waiting input, FIFO.
    /// False leaves the run unchanged, including input already being delivered.
    pub fn send_now(&self, run: u64) -> Result<bool> {
        let mut connection = self.connection.lock().unwrap_or_else(|e| e.into_inner());
        match connection.call(Action::SendNow { run })? {
            Reply::Changed(changed) => Ok(changed),
            _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
    }
    pub fn stop(&self, run: u64) -> Result<bool> {
        let mut connection = self.connection.lock().unwrap_or_else(|e| e.into_inner());
        match connection.call(Action::Stop { run })? {
            Reply::Changed(changed) => Ok(changed),
            _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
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
    /// 16 random bytes this command is named by: a retry reuses them and the
    /// authority answers once. Never a cursor and never on disk.
    pub key: Vec<u8>,
    pub action: Action,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Open {
        path: Vec<u8>,
        sessions: Vec<u8>,
        seen: Option<u64>,
        name: Option<String>,
    },
    StartScripted {
        task: Task,
        seen: Option<u64>,
        name: Option<String>,
        launch: Launch,
    },
    Admit {
        task: Task,
        seen: Option<u64>,
        queue: bool,
        expected: Option<u64>,
        returned: u64,
        launch: Launch,
    },
    SubmitTarget {
        text: String,
        seen: Option<u64>,
        expected: Option<u64>,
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
    Acknowledge {
        through: u64,
    },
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
    Opened { busy: Option<u64> },
    Accepted(Receipt),
    Admitted(Admission),
    Status(Status),
    Changed(bool),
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
    match read(stream, &Clock::default())? {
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

pub struct Connection {
    pub stream: UnixStream,
    pub incarnation: String,
    pub id: u64,
    pub broken: bool,
    pub run: Option<u64>,
    // Applied delivery cursor, never advanced by a snapshot.
    pub returned: u64,
    pub offered: u64,
    /// The last warning taken from this authority's memory.
    pub warnings: u64,
    /// The last completion this connection reported, advanced by the test
    /// shim that stands in for a view reading `Done` from the log.
    #[cfg_attr(not(any(test, feature = "testing")), allow(dead_code))]
    pub finished: u64,
    pub claim: bool,
}
impl Connection {
    /// Break the connection as a lost reply does.
    #[cfg(any(test, feature = "testing"))]
    pub fn sever(&mut self) {
        self.broken = true;
    }
    pub fn call(&mut self, action: Action) -> Result<Reply> {
        let mut key = [0u8; KEY];
        file::fill(&mut key)?;
        self.call_keyed(key, action)
    }
    /// Send `action` under `key`, the command's own name for itself. A caller
    /// that lost the reply to a broken connection sends the same key again and
    /// reads the receipt it was owed; a fresh key asks the session again.
    pub fn call_keyed(&mut self, key: [u8; KEY], action: Action) -> Result<Reply> {
        if self.broken {
            return Err(Error::new(Error::RUNTIME_DISCONNECTED));
        }
        let id = self
            .id
            .checked_add(1)
            .ok_or(Error::new("RuntimeReceiptLimit"))?;
        let bytes = json::encode(
            &Command {
                incarnation: self.incarnation.clone(),
                id,
                key: key.to_vec(),
                action,
            },
            FRAME,
        )?;
        self.id = id;
        // From the first attempted write onwards, failure says nothing about
        // whether the command was admitted. Never reconnect/resubmit here.
        let mut exchange = || -> Result<Reply> {
            write(&mut self.stream, &bytes)?;
            read(&mut self.stream, &Clock::default())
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
        "RuntimeQuestionLimit" => Some("RuntimeQuestionLimit"),
        "RuntimeCursor" => Some("RuntimeCursor"),
        "RuntimeEnvironmentLimit" => Some("RuntimeEnvironmentLimit"),
        "RuntimeIncarnation" => Some("RuntimeIncarnation"),
        "RuntimeReceiptExpired" => Some("RuntimeReceiptExpired"),
        "RuntimeReceiptConflict" => Some("RuntimeReceiptConflict"),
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
                warnings: 0,
                finished: 0,
                stream,
                incarnation: greeting.incarnation,
                id: 0,
                broken: false,
                run: None,
                returned: 0,
                offered: 0,
                claim: true,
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
            stream.set_write_timeout(Some(left))?;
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
pub fn read<T: DeserializeOwned>(stream: &mut UnixStream, clock: &Clock) -> Result<T> {
    let bytes = incoming(stream, clock)?.ok_or(Error::new(Error::RUNTIME_EOF))?;
    json::parse(&bytes)
}
pub fn incoming(stream: &mut UnixStream, clock: &Clock) -> Result<Option<Vec<u8>>> {
    let end = clock.now() + WAIT;
    let mut head = [0; 4];
    match exact(stream, &mut head[..1], clock, end) {
        Err(error) if error.name() == Error::RUNTIME_EOF => return Ok(None),
        result => result?,
    }
    exact(stream, &mut head[1..], clock, end)?;
    let len = u32::from_be_bytes(head) as usize;
    if len == 0 || len > FRAME {
        return Err(Error::new("RuntimeFrameLimit"));
    }
    let mut bytes = vec![0; len];
    exact(stream, &mut bytes, clock, end)?;
    Ok(Some(bytes))
}
pub fn exact(
    stream: &mut UnixStream,
    mut bytes: &mut [u8],
    clock: &Clock,
    end: std::time::Instant,
) -> Result<()> {
    let running = crate::cancel::Flag::new(false);
    while !bytes.is_empty() {
        let left = end.saturating_duration_since(clock.now());
        if left.is_zero() {
            return Err(Error::new("Timeout"));
        }
        // SAFETY: bytes is the remaining writable output slice and the
        // descriptor is live. Per-call nonblocking I/O keeps test-clock and
        // real-clock waits on the same absolute frame deadline.
        let count = unsafe {
            libc::recv(
                stream.as_raw_fd(),
                bytes.as_mut_ptr().cast(),
                bytes.len(),
                libc::MSG_DONTWAIT,
            )
        };
        if count == 0 {
            return Err(Error::new(Error::RUNTIME_EOF));
        }
        if count > 0 {
            bytes = &mut bytes[count as usize..];
            continue;
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => {
                clock.readable(&running, stream.as_raw_fd(), left.min(POLL))?;
                thread::yield_now();
            }
            _ => return Err(error.into()),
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
