//! Private same-user session authority. The socket separates OS users, not
//! trusted host commands running with this user's access. Admission, replies
//! and queued input are memory-only; a lost response is never resubmitted.
mod owner;
mod reaper;
mod registry;
mod transport;
#[cfg(test)]
pub(crate) use transport::socket_path;

use crate::{
    clock::Clock,
    config::Config,
    error::{Error, Result},
    executor::Variables,
    policy::Approval,
    session::Settings,
    turn::{Request, Task},
    wire::Effort,
};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// A question read out of the request that asks it: the request holds the
/// open stdin a call reads, so what it shows is worked out here, and the
/// value that carries it is portable.
pub(crate) fn question(
    id: u64,
    run: u64,
    request: &Request,
    child: Option<String>,
    why: String,
) -> Question {
    let (call, details) = match request {
        Request::Shell(call) => {
            let input = call
                .input
                .as_ref()
                .map(|input| format!(" · input {}: {} bytes", input.name, input.bytes))
                .unwrap_or_default();
            // The launcher is the session's, not news: the command, its
            // limit and what it takes are what the reader decides on.
            (
                call.command.clone(),
                format!(
                    "timeout {}s{input}{}",
                    call.timeout,
                    if call.view {
                        " · view: stdout goes to the model as a file"
                    } else {
                        ""
                    },
                ),
            )
        }
        Request::Mcp(call) => {
            let arguments = serde_json::Value::Object(call.arguments.clone().unwrap_or_default());
            let text = format!(
                "{} {}\n{}",
                call.server,
                call.tool.as_deref().unwrap_or_default(),
                serde_json::to_string_pretty(&arguments).unwrap_or_default()
            );
            let words = std::iter::once(call.program.to_string_lossy().into_owned())
                .chain(call.args.clone())
                .collect::<Vec<_>>()
                .join(" ");
            (
                text,
                format!(
                    "MCP server {}: {words} · timeout {}s",
                    call.server, call.timeout
                ),
            )
        }
        Request::Agent(call) => {
            let text = match &call.action {
                lh_core::conversation::AgentAction::Send {
                    name,
                    profile,
                    prompt,
                    input,
                } => {
                    format!(
                        "agent {name} ({}){}\n{prompt}",
                        profile.as_deref().unwrap_or_default(),
                        input
                            .as_ref()
                            .map(|input| format!(" · input {input}"))
                            .unwrap_or_default()
                    )
                }
                action => lh_core::conversation::agent_text(action),
            };
            (
                text,
                "a child: it runs its own turns with its profile's policy".into(),
            )
        }
    };
    Question {
        call,
        description: request.description().into(),
        details,
        child,
        ..Question::new(id, run, request.tool_call_id().into(), why)
    }
}

pub(crate) use lh_core::authority::Diagnostic;
use lh_core::authority::Question;
/// The authority's values: the portable core's, re-exported so this process,
/// the socket, and a view fold one vocabulary.
pub use lh_core::authority::{Failure, Finished, Receipt, Returned};

/// `error`'s local diagnostics: its pretty report, and the raw path a failed
/// turn would reopen. Only the host can name a path's bytes.
pub(crate) fn diagnostic(error: &Error) -> Diagnostic {
    let files = error
        .facts()
        .iter()
        .find_map(|fact| match fact {
            crate::error::Fact::Files(path) => Some(path.as_os_str().as_bytes()),
            _ => None,
        })
        .filter(|bytes| bytes.len() <= DIAGNOSTIC_LIMIT)
        .map(Vec::from);
    Diagnostic {
        report: lh_core::text::prefix(&error.report(false), DIAGNOSTIC_LIMIT).to_owned(),
        files,
    }
}
/// Bytes of a diagnostic's report.
pub(crate) const DIAGNOSTIC_LIMIT: usize = 16 * 1024;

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
#[cfg(test)]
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
    finished_cursor: u64,
}

/// Clones share a command connection and polling cursor; they are safe for a
/// background polling thread and foreground commands. Open another Client
/// for an independently selected view and cursor.
#[derive(Clone)]
pub struct Client {
    pub session: PathBuf,
    pub incarnation: String,
    connection: Arc<Mutex<transport::Connection>>,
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
    ) -> Result<Self> {
        let launch = Arc::new(Launch::capture(cfg)?);
        let sessions = transport::sessions(sessions)?;
        let root = sessions.parent().ok_or(Error::new("InvalidPath"))?;
        let session = transport::canonical(path)?;
        let mut connection = transport::connect(root, &clock)?;
        let incarnation = connection.incarnation.clone();
        let reply = connection.call(Action::Open {
            path: session.as_os_str().as_bytes().into(),
            sessions: sessions.as_os_str().as_bytes().into(),
            seen,
            name: name.map(str::to_owned),
        })?;
        let Reply::Opened { busy } = reply else {
            return Err(Error::new("RuntimeProtocol"));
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
        owner::valid_task(&task)?;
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
            return Err(Error::new("RuntimeProtocol"));
        };
        connection.run = Some(admission.receipt.run);
        // Completions older than this admission are another view's to report.
        connection.finished = admission.receipt.run;
        Ok(admission)
    }
    /// Break the shared connection as a lost reply does.
    #[cfg(test)]
    pub fn sever(&self) {
        self.connection
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sever();
    }
    #[cfg(test)]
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
            return Err(Error::new("RuntimeProtocol"));
        };
        connection.run = Some(receipt.run);
        connection.finished = receipt.run;
        Ok(receipt)
    }
    fn admit(&self, task: Task, seen: Option<u64>, queue: bool) -> Result<Receipt> {
        owner::valid_task(&task)?;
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
            return Err(Error::new("RuntimeProtocol"));
        };
        connection.run = Some(receipt.run);
        connection.finished = receipt.run;
        Ok(receipt)
    }
    /// The authority at one moment, for tests: the `Status` in the shape the
    /// old polling protocol carried. A completion reaches this view once, as a
    /// `Done` reaches a reader of the log.
    #[cfg(test)]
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
            return Err(Error::new("RuntimeProtocol"));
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
            _ => Err(Error::new("RuntimeProtocol")),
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
            _ => Err(Error::new("RuntimeProtocol")),
        }
    }
    pub fn answer(&self, run: u64, id: u64, approval: Approval) -> Result<bool> {
        let mut connection = self.connection.lock().unwrap_or_else(|e| e.into_inner());
        match connection.call(Action::Answer { run, id, approval })? {
            Reply::Changed(changed) => Ok(changed),
            _ => Err(Error::new("RuntimeProtocol")),
        }
    }
    /// Interrupt exactly this run and restart with all waiting input, FIFO.
    /// False leaves the run unchanged, including input already being delivered.
    pub fn send_now(&self, run: u64) -> Result<bool> {
        let mut connection = self.connection.lock().unwrap_or_else(|e| e.into_inner());
        match connection.call(Action::SendNow { run })? {
            Reply::Changed(changed) => Ok(changed),
            _ => Err(Error::new("RuntimeProtocol")),
        }
    }
    pub fn stop(&self, run: u64) -> Result<bool> {
        let mut connection = self.connection.lock().unwrap_or_else(|e| e.into_inner());
        match connection.call(Action::Stop { run })? {
            Reply::Changed(changed) => Ok(changed),
            _ => Err(Error::new("RuntimeProtocol")),
        }
    }
}

/// An in-process authority for evaluation/library/test hosts, not public run. It opens no socket
/// and has no approver, so a child ask returns ApprovalRequired. Keep this
/// host alive for the entire root turn and put host.spawn() in its Sink.
pub struct Host {
    registry: Arc<registry::Registry>,
    stop: Arc<crate::cancel::Flag>,
    maintenance: Option<std::thread::JoinHandle<()>>,
}
impl Host {
    pub fn new(sessions: Option<&Path>, clock: Clock) -> Result<Self> {
        let sessions = sessions.map(transport::canonical).transpose()?;
        let registry = registry::Registry::new(sessions, clock, false)?;
        let stop = Arc::new(crate::cancel::Flag::new(false));
        let (weak, stopping) = (Arc::downgrade(&registry), stop.clone());
        let maintenance = std::thread::Builder::new()
            .name("runtime-local".into())
            .spawn(move || {
                while let Some(registry) = weak.upgrade() {
                    registry.maintain();
                    if stopping.load(std::sync::atomic::Ordering::Acquire) && !registry.busy() {
                        break;
                    }
                    drop(registry);
                    std::thread::park_timeout(std::time::Duration::from_millis(20));
                }
            })?;
        Ok(Self {
            registry,
            stop,
            maintenance: Some(maintenance),
        })
    }
    pub fn spawn(&self) -> Arc<crate::turn::Spawn> {
        self.registry.spawn(None)
    }
}
impl Drop for Host {
    fn drop(&mut self) {
        self.registry.interrupt();
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(maintenance) = self.maintenance.take() {
            let _ = maintenance.join();
        }
        self.registry.drain();
    }
}

/// Hidden CLI entry, dispatched before the ordinary command grammar.
pub fn main(root: &Path) -> Result<()> {
    let _signals = crate::cancel::Signals::install()?;
    match transport::serve_signalled(root, Clock::from_env(), &crate::cancel::CANCELLED) {
        Err(error) if error.name() == "RuntimeInterrupted" => Err(Error::new("Cancelled")),
        result => result,
    }
}

// Paths and environment use Unix bytes, not lossy UTF-8. These are private
// transport data and are never included in diagnostics or spawn arguments.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Launch {
    config: Vec<u8>,
    snapshot: crate::config::Snapshot,
    profile: String,
    model: String,
    effort: Option<Effort>,
    effort_override: Option<Effort>,
    variables: Vec<(Vec<u8>, Vec<u8>)>,
    /// The submitting process's directory, where its commands run.
    directory: Vec<u8>,
    /// `--auto`, which belongs to the submitting process, not the file.
    auto: bool,
}
impl Launch {
    fn capture(cfg: &Config) -> Result<Self> {
        let launch = Self {
            config: cfg.path.as_os_str().as_bytes().into(),
            snapshot: cfg.snapshot(),
            profile: cfg.name.clone(),
            model: cfg.profile.model.clone(),
            effort: cfg.profile.reasoning_effort,
            effort_override: cfg.effort,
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
    fn validate(&self) -> Result<()> {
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
    fn load(&self) -> Result<Config> {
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
        cfg.profile.reasoning_effort = self.effort;
        cfg.effort = self.effort_override;
        cfg.auto = self.auto;
        Ok(cfg)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    incarnation: String,
    /// The admission's name, handed back in its receipt so a view can match
    /// the input it sent to the input that came back.
    id: u64,
    /// 16 random bytes this command is named by: a retry reuses them and the
    /// authority answers once. Never a cursor and never on disk.
    key: Vec<u8>,
    action: Action,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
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
enum Reply {
    Opened { busy: Option<u64> },
    Accepted(Receipt),
    Admitted(Admission),
    Status(Status),
    Changed(bool),
    Failed(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::{Argv, Input, ShellCall};
    use lh_core::conversation::AgentAction;
    use lh_testkit::{config, tempdir};
    use serde_json::json;
    use std::fs;

    fn config_at(path: &Path) -> Config {
        let config_path = path.join("config.yaml");
        fs::write(
            &config_path,
            config(
                json!({ "endpoint": "http://127.0.0.1:1/chat/completions", "model": "synthetic"}),
            )
            .to_string(),
        )
        .unwrap();
        let mut cfg = Config::load(&config_path, None).unwrap();
        cfg.variables = Arc::new(Variables::new(vec![("SYNTHETIC".into(), "only".into())]));
        cfg
    }
    #[test]
    fn private_finished_diagnostic_roundtrips_pretty_fields_raw_first_files_path_and_original_at() {
        use crate::error::{Fact, PathLabel};
        let raw = b"/synthetic/reopen-\xff".to_vec();
        let error = Error::new("SyntheticDiagnostic")
            .field("model")
            .path(Path::new("/synthetic/config.json"))
            .with(Fact::Detail("while", "loading synthetic profile".into()))
            .with(Fact::Files(PathBuf::from(OsString::from_vec(raw.clone()))))
            .with(Fact::Files("/synthetic/not-the-first".into()));
        let done = crate::session::Record::done(&Err(error.clone()), 13);
        let expected_done = serde_json::to_value(&done).unwrap();
        let finished = Finished {
            run: 7,
            recorded: false,
            done: Some(done),
            diagnostic: Some(diagnostic(&error)),
            outcome: None,
            error: Some(error.name().into()),
            log_end: Some(0),
            sequence: 1,
        };
        let encoded = lh_core::json::encode(&finished, 64 * 1024).unwrap();
        let actual: Finished = lh_core::json::parse(&encoded).unwrap();
        let diagnostic = actual.diagnostic.as_ref().unwrap();
        assert_eq!(diagnostic.report, error.report(false));
        assert!(diagnostic.report.contains("\n  in: field `model`"));
        assert!(
            diagnostic
                .report
                .contains("\n  while: loading synthetic profile")
        );
        assert_eq!(diagnostic.files.as_ref(), Some(&raw));
        assert_eq!(
            serde_json::to_value(actual.done.as_ref().unwrap()).unwrap(),
            expected_done
        );
        assert!(!format!("{actual:?}").contains("loading synthetic profile"));
        assert!(!format!("{actual:?}").contains("reopen"));
        assert!(!format!("{diagnostic:?}").contains("loading synthetic profile"));
    }
    #[test]
    fn private_diagnostic_bounds_pretty_utf8_report_and_never_truncates_a_reopen_path() {
        use crate::error::Fact;
        let error = Error::new("SyntheticDiagnostic")
            .with(Fact::Detail("while", "é".repeat(DIAGNOSTIC_LIMIT)))
            .with(Fact::Files(PathBuf::from(OsString::from_vec(vec![
                b'p';
                DIAGNOSTIC_LIMIT
                    + 1
            ]))))
            .with(Fact::Files("/must-not-substitute-a-later-path".into()));
        let diagnostic = diagnostic(&error);
        assert!(diagnostic.report.len() <= DIAGNOSTIC_LIMIT);
        assert!(diagnostic.files.is_none());
        let encoded = lh_core::json::encode(&diagnostic, 64 * 1024).unwrap();
        let actual: Diagnostic = lh_core::json::parse(&encoded).unwrap();
        assert_eq!(actual.report, diagnostic.report);
    }
    #[test]
    fn launch_preserves_effective_values_and_non_utf8_environment_without_global_mutation() {
        let tmp = tempdir();
        let mut cfg = config_at(tmp.path());
        cfg.profile.model = "effective-model".into();
        cfg.profile.reasoning_effort = Some(Effort::Low);
        cfg.effort = Some(Effort::Low);
        cfg.prompts = crate::config::Prompts {
            instructions: "effective instructions\nkept exactly".into(),
            compact: "effective compact\nkept exactly".into(),
            resume: "effective resume\nkept exactly".into(),
            shell: "effective shell\nkept exactly".into(),
            mcp: "effective mcp\nkept exactly".into(),
            agent: "effective agent\nkept exactly".into(),
        };
        cfg.variables = Arc::new(Variables::new(vec![(
            OsString::from_vec(vec![b'K', 0xff]),
            OsString::from_vec(vec![b'V', 0xfe]),
        )]));
        let launch = Launch::capture(&cfg).unwrap();
        let wire = lh_core::json::encode(&launch, 2 * 1024 * 1024).unwrap();
        assert!(
            lh_core::json::value(&wire)
                .unwrap()
                .get("instructions")
                .is_none(),
            "instructions belong only to the config snapshot"
        );
        let decoded: Launch = lh_core::json::parse(&wire).unwrap();
        fs::remove_file(&cfg.path).unwrap(); // restore must not reread mutable config/prompt files
        let actual = decoded.load().unwrap();
        assert_eq!(actual.profile.model, cfg.profile.model);
        assert_eq!(
            actual.profile.reasoning_effort,
            cfg.profile.reasoning_effort
        );
        assert_eq!(actual.effort, cfg.effort);
        assert_eq!(
            actual.prompts, cfg.prompts,
            "all six resolved prompts survive the launch snapshot"
        );
        assert_eq!(actual.variables.as_slice(), cfg.variables.as_slice());
        let here = std::env::current_dir().unwrap();
        assert_eq!(actual.variables.directory(), Some(here.as_path()));
    }
    #[test]
    fn launch_bounds_reject_duplicate_names_nuls_counts_bytes_and_relative_paths() {
        let tmp = tempdir();
        let cfg = config_at(tmp.path());
        let good = Launch::capture(&cfg).unwrap();
        let mut bad = good.clone();
        bad.variables.push(bad.variables[0].clone());
        assert_eq!(
            bad.validate().unwrap_err().name(),
            "RuntimeEnvironmentLimit"
        );
        for variables in [
            vec![(b"A=B".to_vec(), vec![])],
            vec![(b"A".to_vec(), vec![0])],
            vec![(
                b"A".to_vec(),
                vec![b'v'; lh_core::conversation::PROMPT_LIMIT],
            )],
            (0..4097)
                .map(|n| (format!("K{n}").into_bytes(), vec![]))
                .collect(),
        ] {
            let mut bad = good.clone();
            bad.variables = variables;
            assert_eq!(
                bad.validate().unwrap_err().name(),
                "RuntimeEnvironmentLimit"
            );
        }
        let mut bad = good.clone();
        bad.config = b"relative".to_vec();
        assert_eq!(
            bad.validate().unwrap_err().name(),
            "RuntimeEnvironmentLimit"
        );
        let mut bad = good;
        bad.directory = b"relative".to_vec();
        assert_eq!(
            bad.validate().unwrap_err().name(),
            "RuntimeEnvironmentLimit"
        );
    }
    #[test]
    fn question_is_complete_raw_presentation_but_never_serializes_open_stdin() {
        let tmp = tempdir();
        let path = tmp.path().join("input");
        fs::write(&path, "SYNTHETIC-PRIVATE-FILE-BODY").unwrap();
        let file = Arc::new(fs::File::open(&path).unwrap());
        let request = Request::Shell(ShellCall {
            tool_call_id: "call-1".into(),
            command: "printf '\u{1b}'\nsecond line".into(),
            description: "raw description".into(),
            environment: Argv {
                program: "/bin/sh".into(),
                args: vec!["-c".into()],
            },
            timeout: 3,
            view: true,
            input: Some(Input {
                name: "saved".into(),
                bytes: 27,
                file: file.clone(),
            }),
            output: None,
        });
        let question = super::question(2, 7, &request, Some("child".into()), "why\nraw".into());
        let bytes = lh_core::json::encode(&question, 4096).unwrap();
        let decoded: Question = lh_core::json::parse(&bytes).unwrap();
        assert_eq!(decoded.call, "printf '\u{1b}'\nsecond line");
        assert_eq!(decoded.description, "raw description");
        assert_eq!(decoded.why, "why\nraw");
        assert!(decoded.details.contains("input saved: 27 bytes"));
        assert!(
            !String::from_utf8(bytes)
                .unwrap()
                .contains("PRIVATE-FILE-BODY")
        );
        assert_eq!(
            Arc::strong_count(&file),
            2,
            "DTO must not clone or retain the execution file"
        );
        let prompt = "full child prompt\n".repeat(100);
        let agent = Request::Agent(crate::turn::AgentCall {
            tool_call_id: "agent-1".into(),
            action: AgentAction::Send {
                name: "child".into(),
                profile: Some("fixture".into()),
                prompt: prompt.clone(),
                input: None,
            },
            description: "child".into(),
            output: None,
        });
        assert!(
            super::question(3, 7, &agent, None, "why".into())
                .call
                .ends_with(&prompt)
        );
    }
}
