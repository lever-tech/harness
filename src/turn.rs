//! One turn: request → check the whole batch → policy → tools → record, until
//! the model stops calling tools. Prompts the user sends while it runs wait in
//! a queue and go in at the next pause: after a reply and its batch, before
//! the next request. A broken stream retries or continues from the text so
//! far; every attempt and decision is reported as an `Event`. A turn ends
//! only once the children it started are idle.
mod agents;
mod host;
mod model;
mod tools;

pub use host::{Connection, NativeHost};

use crate::queue::Queue;
use lh_core::{
    argv::Argv,
    error::{Error, Fact, Result},
    live::{Chunk, Disposition, Kind, Level, Phase},
    trace::Origin,
};
use lh_host::config::frame;
use lh_host::{
    auth,
    cancel::{self, Flag},
    clock::Clock,
    config::Config,
    error::PathLabel,
    executor::ShellCall,
    file,
    mcp::Servers,
    session::{Session, live::Live},
};

use lh_core::{
    conversation::{AgentAction, Message, Role, Status, ToolResult},
    usage::Cost,
};
use lh_core::{
    history::History, policy::Approval, record::Frame, record::Header, record::Outcome,
    record::Record, record::Settings, wire::Effort,
};
pub use model::dropped;
pub(crate) use model::headers;
use serde_json::{Map, Value};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

/// What a turn reports and what a run does: the portable core's, re-exported
/// so the worker, `--json`, and both front ends read one vocabulary.
pub use lh_core::event::{Event, Task};

/// A call the user may be asked about.
#[derive(Clone)]
pub enum Request {
    Shell(ShellCall),
    Mcp(McpCall),
    Agent(AgentCall),
}
impl Request {
    pub fn tool_call_id(&self) -> &str {
        match self {
            Self::Shell(call) => &call.tool_call_id,
            Self::Mcp(call) => &call.tool_call_id,
            Self::Agent(call) => &call.tool_call_id,
        }
    }
}
/// An `agent` call, checked: a message's `profile` is its child's, and its
/// prompt holds its input.
#[derive(Clone, Debug)]
pub struct AgentCall {
    pub tool_call_id: String,
    pub action: AgentAction,
    pub output: Option<String>,
}
impl AgentCall {
    /// The profile of the child a message goes to: what its rules match.
    pub fn profile(&self) -> Option<&str> {
        match &self.action {
            AgentAction::Send { profile, .. } => profile.as_deref(),
            AgentAction::Wait { .. } | AgentAction::Stop { .. } => None,
        }
    }
}
/// An `mcp` call, checked: list the server's tools without `tool`, describe
/// one without `arguments`, else call it.
#[derive(Clone, Debug)]
pub struct McpCall {
    pub tool_call_id: String,
    pub server: String,
    /// The server's program and arguments, as configured.
    pub program: PathBuf,
    pub args: Vec<String>,
    /// Variables the server gets even where commands do not, by name.
    pub env: Vec<String>,
    pub tool: Option<String>,
    pub arguments: Option<Map<String, Value>>,
    pub timeout: u32,
    pub output: Option<String>,
}

/// Asks about one `ask` call, given the policy rule that asks.
pub type Approve<'a> = dyn FnMut(&Request, &str) -> Result<Approval> + 'a;
/// Admit one child into the host's session authority. There is no local
/// child-thread fallback: every host, including scripts, supplies this seam.
pub type Spawn = dyn Fn(ChildStart) -> Result<Work> + Send + Sync;
pub struct ChildStart {
    pub cfg: Config,
    /// Inherited from the parent's approver, never from an attached view.
    pub interactive: bool,
    pub path: PathBuf,
    pub task: Task,
    pub origin: Option<Origin>,
    pub label: String,
    /// The parent turn's lifetime, not a view's lifetime.
    pub link: Arc<Flag>,
    pub on_end: Arc<dyn Fn() + Send + Sync>,
}
/// One admitted child session interval, through its next idle boundary,
/// including input accepted while busy and any normal follow-up runs.
/// What a stop tells.
type Notify = Arc<dyn Fn() + Send + Sync>;
#[derive(Clone)]
pub struct Work {
    pub flag: Arc<Flag>,
    outcome: Arc<Mutex<Option<Result<Outcome>>>>,
    delivered: Arc<AtomicU64>,
    /// Told on stop, so the owner acts on it without polling the flag.
    notify: Arc<Mutex<Option<Notify>>>,
}
impl Work {
    pub(crate) fn new() -> Self {
        Self {
            flag: Arc::new(Flag::new(false)),
            outcome: Arc::new(Mutex::new(None)),
            delivered: Arc::new(AtomicU64::new(0)),
            notify: Arc::new(Mutex::new(None)),
        }
    }
    /// What a stop tells, besides setting the flag.
    pub(crate) fn on_stop(&self, notify: Arc<dyn Fn() + Send + Sync>) {
        *self.notify.lock().unwrap_or_else(|e| e.into_inner()) = Some(notify);
    }
    pub fn outcome(&self) -> Option<Result<Outcome>> {
        self.outcome
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    pub fn running(&self) -> bool {
        self.outcome().is_none()
    }
    pub fn stop(&self) {
        self.flag.store(true, Ordering::Release);
        let notify = self
            .notify
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(notify) = notify {
            notify();
        }
    }
    pub(crate) fn finish(&self, result: Result<Outcome>) {
        let mut outcome = self.outcome.lock().unwrap_or_else(|e| e.into_inner());
        if outcome.is_none() {
            *outcome = Some(result);
        }
    }
    pub(crate) fn delivered(&self, end: u64) {
        self.delivered.store(end, Ordering::Release);
    }
    /// Exact boundary after the parent's prompt, excluding it from typed-user
    /// counts and avoiding any pre-start torn-tail repair boundary.
    pub fn parent_end(&self) -> Option<u64> {
        match self.delivered.load(Ordering::Acquire) {
            0 => None,
            end => Some(end),
        }
    }
}
/// What a view shows while a session's log is faulted, and what the warning
/// that faulted it begins with.
pub const LOG_FAILED: &str = lh_core::authority::LOG_FAILED;

pub struct Sink<'a> {
    /// Set when this turn faulted the session's log: a write or sync failed,
    /// so no follow-up may start before the session is reopened.
    pub faulted: bool,
    /// Parent dispatch, present only when this child's own tracing is on.
    pub origin: Option<Origin>,
    pub spawn: Arc<Spawn>,
    pub emit: &'a mut dyn FnMut(Event) -> Result<()>,
    /// The turn's live file, which a reader that joined mid-turn follows.
    /// Every reported event that the log does not hold is written here.
    pub live: Option<Live>,
    /// This process's authority and the run it is executing: together they
    /// name the live file, and both are absent where nothing follows a turn.
    pub incarnation: Option<&'a str>,
    /// Told each time the live file takes a line, so the views of the run
    /// read it: streamed text lands after its window, not with an event.
    pub wake: Option<Arc<dyn Fn() + Send + Sync>>,
    pub run: u64,
    /// Without an approver, `ask` ends the turn with `approval_required`.
    pub approve: Option<&'a mut Approve<'a>>,
    /// The MCP servers this lh process started; they outlive the turn.
    pub servers: &'a Servers,
    /// The sessions root, if known: a child's id names its parent only
    /// under it.
    pub sessions: Option<&'a Path>,
    /// Inputs accepted while this turn runs, including shared scripted
    /// roots. Direct offline/library callers may supply no queue.
    pub queued: Option<&'a Queue>,
    /// The log length the user last saw, so a turn never answers what they
    /// did not see: a log of another length, or one gone, fails with
    /// `SessionChanged` before anything is written. Direct offline or
    /// library callers may omit it.
    pub seen: Option<u64>,
    /// Where the log ends after the turn's Done, when the log took it and
    /// made it durable.
    pub done_at: Option<u64>,
    /// Where the log ends after each record the turn reports, for whoever
    /// publishes those records.
    pub end: Option<&'a std::sync::atomic::AtomicU64>,
}

impl Sink<'_> {
    /// Reports `event` to whoever is watching, then writes what a reader that
    /// joined mid-turn cannot get from the log: streamed text, a warning, an
    /// approval and its resolution, a prompt sent back. Records are left out:
    /// a reader takes those from the log itself.
    pub fn report(&mut self, event: Event) -> Result<()> {
        if let Some(live) = self.live.as_mut() {
            match &event {
                Event::Requested => live.append(Kind::State {
                    name: Phase::Requested,
                }),
                Event::Generating => live.append(Kind::State {
                    name: Phase::Generating,
                }),
                // The text streamed so far is not kept: the line says so,
                // and a reader drops what it showed.
                Event::Dropped => live.append(Kind::State {
                    name: Phase::Dropping,
                }),
                Event::Compacting => live.append(Kind::State {
                    name: Phase::Compacting,
                }),
                Event::Compacted { removed, failure } => live.append(Kind::Compacted {
                    removed: *removed,
                    failure: failure.clone(),
                }),
                Event::Text { content } => live.append(Kind::Delta {
                    kind: Chunk::Text,
                    content: content.clone(),
                    elapsed_ms: None,
                }),
                Event::Reasoning {
                    content,
                    elapsed_ms,
                } => live.append(Kind::Delta {
                    kind: Chunk::Reasoning,
                    content: content.clone(),
                    elapsed_ms: Some(*elapsed_ms),
                }),
                // A warning may echo what the provider said or what was
                // asked, which the log never keeps: neither does this file. A
                // `/` command's note is the status line's. Approvals, their
                // answers and returned input reach views from the runtime's
                // status alone, and the rest never leaves the daemon.
                Event::Approval { .. }
                | Event::Resolved { .. }
                | Event::Returned { .. }
                | Event::Warning { .. }
                | Event::Note { .. }
                | Event::Control { .. }
                | Event::Reset
                | Event::Record(_) => {}
            }
        }
        (self.emit)(event)
    }
}
/// How a turn ended, for a reader that joined while it ran. A cancellation
/// is a decision, not a failure.
fn disposition(result: &Result<Outcome>) -> Disposition {
    match result {
        Ok(_) => Disposition::Done,
        Err(error) if error.name() == Error::CANCELLED => Disposition::Aborted,
        Err(_) => Disposition::Failed,
    }
}

/// The event a live line reports, for a reader that joined mid-turn: the
/// inverse of `Sink::report`. Records are not here — they come from the log,
/// which holds them — and neither is the turn's end, which a reader treats as
/// a boundary rather than an event.
pub fn event(kind: &Kind) -> Option<Event> {
    Some(match kind {
        Kind::State { name } => match name {
            Phase::Requested => Event::Requested,
            Phase::Generating => Event::Generating,
            Phase::Dropping => Event::Dropped,
            Phase::Compacting => Event::Compacting,
        },
        Kind::Delta {
            kind,
            content,
            elapsed_ms,
        } => match kind {
            Chunk::Text => Event::Text {
                content: content.clone(),
            },
            Chunk::Reasoning => Event::Reasoning {
                content: content.clone(),
                elapsed_ms: elapsed_ms.unwrap_or_default(),
            },
        },
        Kind::Note { content, level } => match level {
            Level::Warning => Event::Warning {
                content: content.clone(),
            },
            Level::Detail => Event::Note {
                content: content.clone(),
            },
        },
        Kind::Compacted { removed, failure } => Event::Compacted {
            removed: *removed,
            failure: failure.clone(),
        },
        Kind::TurnEnd { .. } => return None,
    })
}

/// Run `task` in the session at `path`, named `name` if given. Every run
/// ends with a `done` record, kept in the log once the turn began.
/// Runs one turn on the session at `path` through `host`, the native host's
/// session-lived part: its writer, loaded once and kept, or opened here. A
/// writer whose log faulted is dropped; another keeps its history but lets go
/// of the lock.
#[allow(clippy::too_many_arguments)]
pub fn run(
    cfg: &Config,
    task: &Task,
    path: &Path,
    host: &mut NativeHost,
    name: Option<&str>,
    sink: &mut Sink<'_>,
    flag: &Flag,
    clock: &Clock,
) -> Result<Outcome> {
    let started = clock.moment();
    let done = |result: &Result<Outcome>| {
        let mut done = Record::done(result, clock.since_moment(started));
        if cfg.file.tracing
            && let Record::Done { at_ms, .. } = &mut done
        {
            *at_ms = Some(clock.wall().millis());
        }
        done
    };
    let mut turn = match Turn::open(cfg, task, path, host, sink, flag, clock) {
        Ok(turn) => turn,
        Err(error) => {
            // Billing the turn could not take stays for the owner's idle
            // append, which tries once.
            if let Some(content) = host.lane(cfg).and_then(|lane| lane.join_active()) {
                let _ = sink.report(Event::Warning { content });
            }
            if let Some(session) = host.session.as_mut() {
                session.release();
            }
            let result = Err(error);
            let _ = sink.report(Event::Record(done(&result)));
            return result;
        }
    };
    let result = turn.start(task, name).map_err(|error| turn.files(error));
    // A turn that stops for an approval no one can give lets its children
    // finish, so their logs end as they would have, not cancelled.
    if let Ok(Outcome::ApprovalRequired) = result {
        turn.lane.iter().for_each(|lane| lane.set_active(false));
        turn.agents.finish(flag);
    }
    // Children stop with the turn that started them: one cancel stops all.
    turn.agents.stop();
    // A child that needed an approval no one could give leaves its parent
    // needing it too, up to the top.
    let result = match result {
        Ok(Outcome::Completed) if turn.agents.stuck => Ok(Outcome::ApprovalRequired),
        result => result,
    };
    // Refresh billing never changes the turn's outcome.
    turn.finish_warming();
    let done = done(&result);
    // A turn that began ends in the log; else it is only reported. A Done
    // the log could not take, or not make durable, faults it: nothing
    // follows this turn until the session is reopened.
    let done_at = if turn.session.history.open {
        match turn.session.append(done.clone()) {
            Ok(()) => Some(turn.session.bytes()),
            Err(error) => {
                turn.fault(&error);
                None
            }
        }
    } else {
        None
    };
    // A reader joining the finished turn reads its reply from the log, so the
    // live file says where that reply ends and stops.
    let disposition = disposition(&result);
    if let Some(live) = turn.sink.live.as_mut() {
        live.mark(turn.session.bytes());
        live.append(Kind::TurnEnd {
            disposition,
            done_at,
        });
    }
    // A reply the turn did not keep is not this file's to keep either: a
    // reader that has it open reads on to its end; a later one finds the run
    // over and reads the log.
    if !matches!(disposition, Disposition::Done)
        && let Some(live) = turn.sink.live.take()
    {
        let name = live.name().to_owned();
        drop(live);
        let _ = turn.session.journal.dir.remove(&name);
    }
    // A faulted log's length is no completion boundary: the owner reads
    // this turn's end from its report instead.
    if turn.session.journal.failed {
        turn.sink.faulted = true;
    } else {
        turn.sink.done_at = done_at;
    }
    let _ = turn.emit(Event::Record(done));
    let faulted = turn.sink.faulted;
    drop(turn);
    match faulted {
        true => host.session = None,
        false => host.session.as_mut().map_or((), Session::release),
    }
    result
}

/// This build's own version and revision, which its build script knows.
fn build() -> lh_core::trace::Build {
    lh_core::trace::Build {
        version: env!("CARGO_PKG_VERSION").into(),
        revision: option_env!("LH_BUILD_REVISION").map(str::to_owned),
        dirty: option_env!("LH_BUILD_DIRTY").map(|value| value == "true"),
    }
}

/// What applying `cfg` to the session `history` holds changes, in words,
/// such as "changes model, tools; re-reads ~N tokens, $X": the frame's
/// fields, then what `change` says.
pub fn note(cfg: &Config, history: &History, session: &Path) -> Option<String> {
    let (changed, cache) = projected(cfg, history, session)?;
    match cache {
        Ok(cache) => cache.map(|cache| format!("changes {}; {cache}", changed.join(", "))),
        Err(error) => {
            let prefix = match changed.is_empty() {
                true => String::new(),
                false => format!("changes {}; ", changed.join(", ")),
            };
            Some(format!("{prefix}cannot send: {}", error.name()))
        }
    }
}
fn changed(old: &Frame, new: &Frame) -> Vec<&'static str> {
    let fields = [
        ("endpoint", old.endpoint != new.endpoint),
        ("wire", old.wire != new.wire),
        ("model", old.model != new.model),
        ("effort", old.effort != new.effort),
        ("max_tokens", old.max_tokens != new.max_tokens),
        ("instructions", old.instructions != new.instructions),
        ("tools", old.tools != new.tools),
        ("extra_body", old.extra_body != new.extra_body),
        ("cache_ttl", old.cache_ttl != new.cache_ttl),
    ];
    fields
        .into_iter()
        .filter(|(_, changed)| *changed)
        .map(|(name, _)| name)
        .collect()
}
/// A headless profile application must validate before it writes settings or
/// a frame. Interactive previews show the same failure without changing it.
fn check(cfg: &Config, history: &History, session: &Path) -> Result<Option<String>> {
    let Some((changed, cache)) = projected(cfg, history, session) else {
        return Ok(None);
    };
    Ok(cache?.map(|cache| format!("changes {}; {cache}", changed.join(", "))))
}
/// The frame `cfg` makes over the newest in `history`, built once (TRN13): the
/// fields it changes, and what it does to the cache or why it cannot send.
fn projected(
    cfg: &Config,
    history: &History,
    session: &Path,
) -> Option<(Vec<&'static str>, Result<Option<String>>)> {
    let old = history.frame.as_ref()?;
    let new = frame(cfg, &history.messages);
    let cost = lh_engine::settings::rates(&cfg.profile, &new.model);
    let cache = project(history, &new, cost, session, &cfg.profile.media);
    Some((changed(old, &new), cache))
}
/// What recording `new` over the newest frame in `history` does to the
/// provider's cache, in words, such as "re-reads ~N tokens, $X": `None`
/// when it changes nothing. N is the last request's prompt, unknown after an
/// edit; $X its price as a cache write, else as input, at `cost`'s rates
/// for a prompt of N. It also says how many replies' reasoning the target
/// request leaves out, or why it cannot send the conversation.
pub fn change(
    history: &History,
    new: &Frame,
    cost: Option<Cost>,
    session: &Path,
    taken: &[lh_core::media::Kind],
) -> Option<String> {
    preview(project(history, new, cost, session, taken))
}
fn preview(result: Result<Option<String>>) -> Option<String> {
    match result {
        Ok(note) => note,
        Err(error) => Some(format!("cannot send: {}", error.name())),
    }
}
fn project(
    history: &History,
    new: &Frame,
    cost: Option<Cost>,
    session: &Path,
    taken: &[lh_core::media::Kind],
) -> Result<Option<String>> {
    let Some(old) = history.frame.as_ref() else {
        return Ok(None);
    };
    // Validate even an unchanged frame: its profile's media policy or files
    // may have changed. Only project the target, not two aggregate counts
    // whose equality can hide different replies becoming unavailable.
    let unsent = model::dropped(new, &history.messages, session, taken)?;
    if old == new {
        return Ok(None);
    }
    // The model reads the prefix anew, or the provider may: effort and
    // extra fields can be part of the cache key. Another endpoint or wire
    // has no cache of this conversation.
    let reread = old.endpoint != new.endpoint
        || old.wire != new.wire
        || old.model != new.model
        || old.instructions != new.instructions;
    let verb = match reread || old.tools != new.tools {
        true => "re-reads",
        false => "may re-read",
    };
    let size = history.usage.last.map(|usage| usage.prompt_tokens);
    let mut note = match (size, cost) {
        (None, _) => format!("{verb} the conversation, size unknown"),
        (Some(n), None) => format!("{verb} ~{n} tokens"),
        (Some(n), Some(cost)) => {
            let rates = cost.rates(n);
            let rate = rates
                .cache_write_usd_per_million
                .unwrap_or(rates.input_usd_per_million);
            let price = lh_core::usage::dollars(n as f64 * rate / 1e6);
            format!("{verb} ~{n} tokens, {price}")
        }
    };
    if unsent > 0 {
        let noun = if unsent == 1 { "reply" } else { "replies" };
        note += &format!("; leaves out reasoning from {unsent} {noun}");
    }
    Ok(Some(note))
}
/// Writes the settings and frame `cfg` makes to the session at `path`,
/// where they differ from the newest: what `--profile` does to a session
/// that exists. What it changes, in words, or `None`.
pub fn apply(cfg: &Config, path: &Path, flag: &Flag) -> Result<Option<String>> {
    let mut session = Session::existing(path)?;
    session.load(flag)?;
    let note = check(cfg, &session.history, path)?;
    settle(&mut session, cfg, None)?;
    session.frame(frame(cfg, &session.history.messages))?;
    Ok(note)
}
/// Records the settings `cfg` and `name` make, where they differ from the
/// newest; a session keeps its name unless given one.
fn settle(session: &mut Session, cfg: &Config, name: Option<&str>) -> Result<()> {
    let logged = session.history.settings.as_ref();
    let settings = Settings {
        name: name.map(str::to_owned).or_else(|| logged?.name.clone()),
        profile: cfg.name.clone(),
        effort: cfg.effort,
        // The launcher in effect is the log's, whether the header's or one
        // `/environment` recorded: only that command changes it.
        environment: logged.and_then(|logged| logged.environment.clone()),
    };
    if logged != Some(&settings) {
        session.append(Record::Settings(settings))?;
    }
    Ok(())
}

/// The configuration that continues the session at `session`, or `None` when
/// there is none yet. It takes `profile`, else the profile the session used
/// last, and the effort used last when that profile offers it. When the file
/// no longer has the last profile, `strict` fails (`UnknownProfile`), as a
/// script needs; else the file picks one.
pub fn resume(
    config: &Path,
    session: &Path,
    profile: Option<&str>,
    strict: bool,
) -> Result<Option<Config>> {
    let (_, settings) = match lh_host::session::list::recorded(session) {
        Err(error) if error.name() == Error::FILE_NOT_FOUND => return Ok(None),
        recorded => recorded?,
    };
    let last = settings.as_ref().map(|settings| settings.profile.as_str());
    let cfg = match strict {
        true => Config::load(config, profile.or(last))?,
        false => Config::load_last(config, profile, last)?,
    };
    let effort = settings.and_then(|settings| settings.effort);
    continued(cfg, effort).map(Some)
}
/// `cfg` continuing a session at `effort`, when its profile offers it. The
/// profile cannot change where the session's work happens: an existing turn
/// takes its launcher from the loaded header, or the one `/environment`
/// recorded after it.
pub fn continued(mut cfg: Config, effort: Option<Effort>) -> Result<Config> {
    if let Some(effort) = effort
        && cfg.efforts().contains(&effort)
    {
        cfg.set_effort(effort)?;
    }
    Ok(cfg)
}

/// The key `command` prints, run on this machine in the config's directory
/// with the configured command time limit: never through the environment,
/// so the key stays here, and never in the project, so a relative helper
/// path cannot be one the project put there.
/// A failure names the profile and the field, never the command, which may
/// hold a key inline; `lh auth token` exiting 5 asks for a new login.
pub(crate) fn api_key(cfg: &Config, command: &str, flag: &Flag, clock: &Clock) -> Result<String> {
    let timeout = std::time::Duration::from_secs(cfg.file.command_timeout_s.0.into());
    let dir = cfg.path.parent().unwrap_or(Path::new("/"));
    auth::command_key_with_environment(command, dir, &cfg.variables, timeout, flag, clock).map_err(
        |error| {
            let exit = Fact::Detail("exit", auth::RELOGIN.to_string());
            match error.name() {
                Error::CANCELLED => error,
                "ApiKeyCommandFailed" if auth::login(command) && error.facts().contains(&exit) => {
                    key_failure(cfg, Error::new("LoginRequired"), true)
                }
                _ => key_failure(cfg, error, false),
            }
        },
    )
}
/// `error` of the profile's key command, located: the profile, then the
/// field of the configuration file, and how to log in again when `relogin`.
pub(crate) fn key_failure(cfg: &Config, error: Error, relogin: bool) -> Error {
    let mut error = error.with(Fact::Detail("profile", cfg.name.clone()));
    if relogin {
        error = error.with(Fact::Detail("fix", "run `lh auth login`".into()));
    }
    error.field("api_key_command").path(&cfg.path)
}

struct Turn<'a, 'b> {
    cfg: &'a Config,
    /// The host's connection: its client, and the key it fetched once.
    connection: Arc<Connection>,
    clock: Clock,
    session: &'a mut Session,
    path: PathBuf,
    /// The launcher the session's commands run through, frozen from the
    /// loaded session's settings record, else its header.
    environment: Argv,
    /// The key requests carry, fetched once the cheap refusals passed.
    key: Option<String>,
    /// The session's engine, the policy of its model calls and compaction,
    /// and the run's own state: its routing token and what failed in it.
    engine: &'a lh_engine::Engine,
    run: lh_engine::Run,
    agents: agents::Agents,
    /// The owner's warming lane while the profile warms.
    lane: Option<Arc<crate::warming::Lane>>,
    /// The data URLs of the conversation's files, by SHA-256: each is read
    /// and encoded once per run.
    media: std::collections::HashMap<String, String>,
    sink: &'a mut Sink<'b>,
    flag: &'a Flag,
}
impl<'a, 'b> Turn<'a, 'b> {
    /// Everything a turn needs, checked, and its session open or started.
    fn open(
        cfg: &'a Config,
        task: &Task,
        path: &Path,
        host: &'a mut NativeHost,
        sink: &'a mut Sink<'b>,
        flag: &'a Flag,
        clock: &Clock,
    ) -> Result<Self> {
        let path = file::absolute(path)?;
        if cfg.file.allow_http {
            sink.report(Event::Warning {
                content: "Plaintext HTTP explicitly enabled".into(),
            })?;
        }
        let host::Lent {
            session: log,
            engine,
            connection,
            lane,
        } = host.lend(cfg, &path, clock)?;
        cancel::check(flag)?;
        let seen = sink.seen;
        // A session this turn would start has no refusal to wait for: its
        // key comes first, so a failing command leaves no session behind.
        let starts = matches!(task, Task::Prompt(_)) && seen.unwrap_or(0) == 0;
        let mut key = None;
        if starts && log.is_none() && !path.exists() {
            key = connection.credential(cfg, false, flag, clock)?;
        }
        // The owner's session keeps its history unless another writer
        // changed the log since. One that cannot load again is let go.
        if let Some(session) = log.as_mut() {
            match session.acquire(flag) {
                Ok(true) => {}
                Ok(false) => *log = None,
                Err(error) => {
                    if error.name() != "SessionBusy" {
                        *log = None;
                    }
                    return Err(error);
                }
            }
        }
        let created = match log.is_some() {
            true => false,
            false => {
                let (mut session, created) = match task {
                    // A view that read a log never starts one where it was.
                    Task::Prompt(_) if starts => Session::open(&path)?,
                    _ => match Session::existing(&path) {
                        Err(error) if error.name() == Error::FILE_NOT_FOUND => {
                            return Err(Error::new(match task {
                                Task::Prompt(_) => "SessionChanged",
                                Task::Compact(_) => "NothingToCompact",
                            }));
                        }
                        session => (session?, false),
                    },
                };
                if !created {
                    session.load(flag)?;
                }
                *log = Some(session);
                created
            }
        };
        let session = log.as_mut().ok_or(Error::new("SessionChanged"))?;
        session.sweep();
        if seen.is_some_and(|seen| seen != session.bytes()) {
            return Err(Error::new("SessionChanged"));
        }
        // A session is never left without its header, even by a cancel.
        if created {
            let header = Header {
                environment: cfg.profile.environment.clone(),
                created_ms: clock.wall_ms(),
            };
            session.start(header, frame(cfg, &[]))?;
        } else if session.history.frame.is_none() {
            // Cut short before its frame: nothing else can follow the header.
            session.frame(frame(cfg, &[]))?;
        }
        let header = session
            .history
            .header()
            .expect("a started session has a header");
        // A launcher `/environment` recorded after the header is the one in
        // effect; the header keeps what the session began with.
        let recorded = session
            .history
            .settings
            .as_ref()
            .and_then(|settings| settings.environment.clone());
        let environment = recorded.unwrap_or_else(|| header.environment.clone());
        // The key comes after every refusal that needs none (TRN08), from
        // the host while it has one for this profile; a changed endpoint
        // needs none, as `start` refuses it.
        let sent = session.history.frame.as_ref().map(|frame| &frame.endpoint);
        if key.is_none() && sent == Some(&cfg.profile.endpoint) {
            key = connection.credential(cfg, false, flag, clock)?;
        }
        cancel::check(flag)?;
        Ok(Turn {
            cfg,
            connection,
            clock: clock.clone(),
            session,
            path,
            environment,
            key,
            engine,
            run: lh_engine::Run::default(),
            agents: agents::Agents::default(),
            lane,
            media: Default::default(),
            sink,
            flag,
        })
    }
}
impl Turn<'_, '_> {
    fn start(&mut self, task: &Task, name: Option<&str>) -> Result<Outcome> {
        if self.session.history.torn {
            self.sink.report(Event::Warning {
                content: "the log ended in a line cut short; it is dropped, \
                          and the log as it was kept as damaged-N.jsonl"
                    .into(),
            })?;
        }
        // The frame changes only when the user applies it. An unchanged
        // frame needs no advisory projection; sending still validates media.
        if self.frame() != &frame(self.cfg, &self.session.history.messages)
            && let Some(note) = note(
                self.cfg,
                &self.session.history,
                self.session.journal.dir.path(),
            )
        {
            // Shared scripted turns also have a queue, but remain
            // noninteractive. Advice follows the actual approver mode.
            let apply = if self.sink.approve.is_some() {
                "/profile"
            } else {
                "--profile"
            };
            let content = format!(
                "config changed: `{apply} {}` applies it ({note})",
                self.cfg.name
            );
            self.sink.report(Event::Warning { content })?;
        }
        // Requests go to the frame's endpoint with the profile's key, which
        // belongs to the profile's endpoint: until the user applies a changed
        // one, nothing is sent or written.
        if self.frame().endpoint != self.cfg.profile.endpoint {
            let error = Error::new("EndpointChanged").field("endpoint");
            return Err(error.path(&self.cfg.path));
        }
        let start = self.session.bytes();
        settle(self.session, self.cfg, name)?;
        if self.session.bytes() > start {
            let settings = self.session.history.settings.clone().unwrap();
            self.emit(Event::Record(Record::Settings(settings)))?;
        }
        let at_ms = self.clock.wall_ms();
        self.log(Record::Started { at_ms })?;
        // Opened under the session lock, after the sweep that cleared the
        // files no turn finished: this turn is followed from here.
        let mut live = match self.sink.incarnation {
            Some(incarnation) => Live::create(
                &self.session.journal.dir,
                incarnation,
                self.sink.run,
                self.sink.wake.clone(),
            )
            .ok(),
            None => None,
        };
        if let Some(live) = &mut live {
            live.turn(self.session.history.turns);
            live.mark(self.session.bytes());
        }
        self.sink.live = live;
        if self.cfg.file.tracing {
            let cost = lh_engine::settings::rates(&self.cfg.profile, &self.frame().model);
            let trace =
                lh_host::session::trace::turn(self.cfg, build(), cost, self.sink.origin.clone());
            self.log(Record::Trace(trace))?;
        }
        // A process that stopped mid-batch left calls without results. Record
        // them truthfully: the first may have run, and may have an artifact.
        let pending: Vec<String> = self
            .session
            .history
            .transcript
            .pending()
            .iter()
            .cloned()
            .collect();
        for (index, id) in pending.into_iter().enumerate() {
            let mut result = ToolResult::new(Status::Interrupted);
            let mut text = result.headline();
            if index == 0 {
                result.artifact = self.claim_artifact();
            }
            if result.artifact.is_some() {
                let number = self.session.history.tool_index;
                text += &format!("\nthe output so far is input \"{number}\"");
            }
            self.record(Message::tool(id, result, text))?;
        }
        match task {
            Task::Prompt(prompt) => {
                // The last response may have already filled the context, and
                // no batch follows this reply. Compact before the user's
                // message is recorded, so the edit cannot delete it: a
                // chat-only session then compacts just like one that calls
                // tools. The resume prompt would only ask for what the user
                // is already asking, so the turn goes on without it.
                // Explicit force-send defers this check once, even if it
                // would have been a no-op. Later compaction is unchanged.
                let deferred = self.sink.queued.is_some_and(Queue::take_deferred);
                if !deferred {
                    self.auto_compact(false)?;
                }
                self.record(Message::text(Role::User, prompt.clone()))?;
                self.steps()
            }
            Task::Compact(text) => {
                let prompt = (text.clone()).unwrap_or_else(|| self.cfg.prompts.compact.clone());
                self.compact(prompt)?;
                // A prompt queued during the compaction goes on in this turn.
                if self.deliver()? {
                    self.steps()
                } else {
                    Ok(Outcome::Completed)
                }
            }
        }
    }
    /// Model calls and tool batches until the model stops calling tools and
    /// nothing waits to go in.
    fn steps(&mut self) -> Result<Outcome> {
        loop {
            cancel::check(self.flag)?;
            // A prompt sent while the last reply or its commands ran goes in
            // here: after the batch, before the next request.
            self.deliver()?;
            let response = self.model_call()?;
            let calls = response.message.tool_calls.clone();
            self.record(response.message)?;
            let (calls, replaced) = match calls.is_empty() {
                // The turn would end; a queued prompt keeps it going, and
                // children that run hold it: lh waits for them, as if the
                // model had called `wait`, and the model reads their answers.
                true if self.deliver()? => continue,
                true => match self.waiting()? {
                    Some(wait) => (vec![wait], Vec::new()),
                    None => return Ok(Outcome::Completed),
                },
                false => (calls, response.replaced),
            };
            if self.batch(&calls, &replaced)? {
                return Ok(Outcome::ApprovalRequired);
            }
            // The batch answered every call, so the results end a completed
            // exchange; the resume prompt then goes on with the turn.
            self.auto_compact(true)?;
        }
    }
    /// Record the prompts the user sent while the turn ran, in the order they
    /// were sent, so the next request carries them. False when none waited.
    /// Only the normal turn calls this: a summary never delivers queued input.
    fn deliver(&mut self) -> Result<bool> {
        let Some(queue) = self.sink.queued else {
            return Ok(false);
        };
        let mut delivered = false;
        // A prompt leaves the queue once it is recorded, so a failure to
        // record gives it back to the prompt instead of losing it.
        while let Some(text) = queue.claim() {
            cancel::check(self.flag)?;
            self.record(Message::text(Role::User, text))?;
            queue.pop();
            delivered = true;
        }
        Ok(delivered)
    }

    /// Runs `f` with the engine and the run, this turn as their host.
    fn engine<T>(
        &mut self,
        f: impl FnOnce(&lh_engine::Engine, &mut Self, &mut lh_engine::Run) -> T,
    ) -> T {
        let (engine, mut run) = (self.engine, std::mem::take(&mut self.run));
        let result = f(engine, self, &mut run);
        self.run = run;
        result
    }
    /// One model call, retried and renewed as the engine decides.
    fn model_call(&mut self) -> Result<lh_core::wire::ModelResult> {
        self.engine(|engine, host, run| engine.call(host, run))
    }
    fn auto_compact(&mut self, resume: bool) -> Result<()> {
        self.engine(|engine, host, run| engine.auto_compact(host, run, resume))
    }
    fn compact(&mut self, prompt: String) -> Result<()> {
        self.engine(|engine, host, run| engine.compact(host, run, prompt))
    }
    fn record(&mut self, message: Message) -> Result<()> {
        self.log(Record::Message { message })
    }
    /// Append the record to the session, then report it.
    fn log(&mut self, record: Record) -> Result<()> {
        self.write(record.clone())?;
        self.emit(Event::Record(record))
    }
    /// Append the record to the session: refresh billing first, and a user
    /// message ends the warm prefix. A failed write faults the log.
    fn write(&mut self, record: Record) -> Result<()> {
        if let Some(lane) = self.lane.clone() {
            self.warm_records(lane.billing(&record));
        }
        self.session.append(record).inspect_err(|error| {
            // A write or sync that failed faults the log: say so with why.
            if self.session.journal.failed {
                self.fault(error);
            }
        })
    }
    /// Append refresh billing. A refresh never changes the turn: a record
    /// the log cannot take faults it, and the rest of the batch is dropped
    /// rather than kept to be written again.
    fn warm_records(&mut self, records: Vec<crate::record::Warm>) {
        for warm in records {
            let record = Record::Warm(warm);
            if let Err(error) = self.session.append(record.clone()) {
                self.fault(&error);
                break;
            }
            // Published or not, the record is in the log a view reads.
            let _ = self.emit(Event::Record(record));
        }
    }
    fn finish_warming(&mut self) {
        let Some(lane) = self.lane.clone() else {
            return;
        };
        let (records, warning) = lane.finish_active();
        self.warm_records(records);
        if let Some(content) = warning {
            let _ = self.sink.report(Event::Warning { content });
        }
    }
    /// Fault the log after `error`: it takes no more records until the
    /// session is reopened, and the user is told once.
    fn fault(&mut self, error: &Error) {
        self.session.journal.failed = true;
        if !std::mem::replace(&mut self.sink.faulted, true) {
            let content = format!("{LOG_FAILED}: {}", error.name());
            let _ = self.sink.report(Event::Warning { content });
        }
    }
    fn emit(&mut self, event: Event) -> Result<()> {
        self.mark();
        self.sink.report(event)
    }
    /// Sets the log length every live line from here carries. Called after
    /// the records a turn appends, and before an attempt streams.
    fn mark(&mut self) {
        let at = self.session.bytes();
        if let Some(lane) = &self.lane {
            let lifetime = self.cfg.profile.prompt_cache_lifetime(self.frame());
            lane.capacity(lifetime.is_some() && self.session.reserve_warming());
            lane.boundary(at);
        }
        if let Some(end) = self.sink.end {
            end.store(at, std::sync::atomic::Ordering::Release);
        }
        if let Some(live) = self.sink.live.as_mut() {
            live.mark(at);
        }
    }
    /// `error`, noting the files if the provider refused the request, the
    /// request outgrew lh's limit, or a stored file is gone or changed:
    /// removing them may fix it.
    fn files(&self, error: Error) -> Error {
        let refused = match error.name() {
            "HttpStatus" => (error.facts().iter()).any(|f| matches!(f, Fact::Status(400 | 413))),
            name => matches!(
                name,
                "MissingMedia" | "MediaChanged" | "UnsupportedMedia" | "JsonLimit" | "RequestLimit"
            ),
        };
        let messages = &self.session.history.messages;
        match refused && messages.iter().any(|m| !m.files.is_empty()) {
            true => error.with(Fact::Files(self.path.to_owned())),
            false => error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::Failure;
    use lh_host::executor::Variables;
    use lh_testkit::{Peer, chat, config, response, tempdir, write};
    use serde_json::json;

    fn fixture(path: &Path) -> Config {
        write(
            path,
            config(json!({
                "endpoint": "http://127.0.0.1:1/model", "model": "fixture"
            })),
        );
        Config::load(path, None).unwrap()
    }

    /// A turn served by `body`, with the live file its sink writes named
    /// `live-aa-1.jsonl` in the session the turn opens.
    fn followed(tmp: &std::path::Path, body: Vec<u8>) -> (Peer, Config, Clock) {
        let peer = Peer::start(vec![body]);
        let path = tmp.join("config.json");
        let endpoint = format!("{}/model", peer.url);
        write(
            &path,
            config(json!({
                "endpoint": endpoint, "model": "fixture", "allow_http": true})),
        );
        (peer, Config::load(&path, None).unwrap(), Clock::test(None))
    }
    /// Every line the turn's live file holds.
    fn live_lines(dir: &std::path::Path, name: &str) -> Vec<lh_host::session::live::Line> {
        let directory = lh_host::file::Directory::open(dir).unwrap();
        let mut reader = lh_host::session::live::Reader::open(&directory, name)
            .unwrap()
            .expect("the turn wrote a live file");
        let mut all = Vec::new();
        loop {
            let batch = reader.read().unwrap();
            if batch.is_empty() {
                return all;
            }
            all.extend(batch.into_iter().map(|(_, line)| line));
        }
    }

    #[test]
    fn a_live_line_reports_the_event_it_was_written_from() {
        let tmp = tempdir();
        let path = tmp.path().join("session");
        let dir = lh_host::file::Directory::create(&path).unwrap();
        let live = Live::create(&dir, "aa", 1, None).unwrap();
        let clock = Clock::test(None);
        let servers = Servers::new(clock.clone());
        let mut emit = |_: Event| Ok(());
        let events = vec![
            Event::Requested,
            Event::Generating,
            // A drop cuts the text before it, so it comes first here.
            Event::Dropped,
            Event::Text {
                content: "reply".into(),
            },
            Event::Reasoning {
                content: "thought".into(),
                elapsed_ms: 12,
            },
            Event::Compacting,
            Event::Compacted {
                removed: 2,
                failure: Failure::default(),
            },
        ];
        {
            let mut sink = Sink {
                faulted: false,
                origin: None,
                spawn: Arc::new(|_| Err(Error::new("UnexpectedChild"))),
                emit: &mut emit,
                live: Some(live),
                incarnation: None,
                wake: None,
                run: 0,
                approve: None,
                servers: &servers,
                sessions: None,
                queued: None,
                seen: None,
                done_at: None,
                end: None,
            };
            for event in &events {
                sink.report(event.clone()).unwrap();
            }
            // A warning may echo the provider's words, which no file may
            // hold; approvals, answers and returned input reach views from
            // the runtime alone. None of them writes a line.
            let silent = [
                Event::Approval {
                    incarnation: "aa".into(),
                    run: 1,
                    id: 3,
                    tool_call_id: "c0".into(),
                    call: "pwd".into(),
                    why: "ask".into(),
                    child: Some("worker".into()),
                },
                Event::Resolved { id: 3 },
                Event::Returned {
                    incarnation: "aa".into(),
                    sequence: 1,
                    text: "back".into(),
                },
                Event::Warning {
                    content: "provider: kept in memory".into(),
                },
            ];
            for event in silent {
                sink.report(event).unwrap();
            }
        }
        let lines = live_lines(&path, "live-aa-1.jsonl");
        assert_eq!(lines.len(), events.len(), "a silent event writes no line");
        // The `--json` line a reader writes from the file is the line the
        // daemon published, byte for byte: the inverse drops nothing a reader
        // needs and invents nothing the log never held. `Kind::Compacted` is
        // why the file cannot be a state line alone: it carries the numbers.
        let line = |event: &Event| {
            let mut bytes = serde_json::to_vec(event).unwrap();
            bytes.push(b'\n');
            bytes
        };
        let mut from_file = Vec::new();
        for (live, event) in lines.iter().zip(&events) {
            let read = super::event(&live.kind).expect("a turn event");
            assert_eq!(
                line(&read),
                line(event),
                "a live line re-serialises to the event it was written from"
            );
            from_file.extend(line(&read));
        }
        let published: Vec<u8> = events.iter().flat_map(line).collect();
        assert_eq!(
            from_file, published,
            "the whole stream a reader takes from the file is the whole stream that was published"
        );
    }

    /// TRN07: a finish reason that contradicts the calls is the provider's
    /// final word, not a fault a repeat may fix: one attempt.
    #[test]
    fn a_finish_that_contradicts_the_calls_makes_one_attempt() {
        let tmp = tempdir();
        let delta = json!({"tool_calls": [lh_testkit::call(0, "c1", "pwd")]});
        let body = lh_testkit::events(&[
            json!({"choices": [{"index": 0, "delta": delta, "finish_reason": "stop"}]}),
        ]) + "data: [DONE]\n\n";
        let peer = Peer::start(vec![response(&body), response(&body)]);
        let path = tmp.path().join("config.json");
        let endpoint = format!("{}/model", peer.url);
        write(
            &path,
            config(json!({"endpoint": endpoint, "model": "fixture", "allow_http": true})),
        );
        let mut cfg = Config::load(&path, None).unwrap();
        cfg.file.retry_max = 3;
        let clock = Clock::test(None);
        let servers = Servers::new(clock.clone());
        let mut emit = |_: Event| Ok(());
        let error = run(
            &cfg,
            &Task::Prompt("ask".into()),
            &tmp.path().join("session"),
            &mut NativeHost::default(),
            None,
            &mut Sink {
                faulted: false,
                origin: None,
                spawn: Arc::new(|_| Err(Error::new("UnexpectedChild"))),
                emit: &mut emit,
                live: None,
                incarnation: None,
                wake: None,
                run: 1,
                approve: None,
                servers: &servers,
                sessions: None,
                queued: None,
                seen: None,
                done_at: None,
                end: None,
            },
            &Flag::new(false),
            &clock,
        )
        .unwrap_err();
        assert_eq!(error.name(), "InconsistentFinish");
        assert_eq!(peer.stop().len(), 1);
    }

    #[test]
    fn a_running_turn_writes_the_lines_a_reader_joins_on() {
        let tmp = tempdir();
        let (_peer, cfg, clock) = followed(tmp.path(), response(&chat(None)));
        let servers = Servers::new(clock.clone());
        let flag = Flag::new(false);
        let mut emit = |_: Event| Ok(());
        let path = tmp.path().join("session");
        let result = run(
            &cfg,
            &Task::Prompt("ask".into()),
            &path,
            &mut crate::turn::NativeHost::default(),
            None,
            &mut Sink {
                faulted: false,
                origin: None,
                spawn: Arc::new(|_| Err(Error::new("UnexpectedChild"))),
                emit: &mut emit,
                live: None,
                incarnation: Some("aa"),
                wake: None,
                run: 1,
                approve: None,
                servers: &servers,
                sessions: None,
                queued: None,
                seen: None,
                done_at: None,
                end: None,
            },
            &flag,
            &clock,
        );
        assert_eq!(result.unwrap(), Outcome::Completed);
        let lines = live_lines(&path, "live-aa-1.jsonl");
        assert!(lines.iter().all(|line| line.run == 1 && line.turn >= 1));
        // The durable length only grows, so a line never claims to stand
        // before a record the log already holds.
        assert!((lines.windows(2)).all(|pair| pair[0].at <= pair[1].at));
        let states: Vec<_> = (lines.iter())
            .filter_map(|line| match line.kind {
                Kind::State { name } => Some(name),
                _ => None,
            })
            .collect();
        assert_eq!(states.first(), Some(&Phase::Requested));
        assert!(states.contains(&Phase::Generating));
        let text: String = (lines.iter())
            .filter_map(|line| match &line.kind {
                Kind::Delta { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "finished");
        match lines.last().unwrap().kind {
            Kind::TurnEnd {
                disposition,
                done_at: Some(done_at),
            } => {
                assert_eq!(disposition, Disposition::Done);
                // The reply is in the log, and the line says where it ends.
                let log = std::fs::metadata(path.join("conversation.jsonl")).unwrap();
                assert_eq!(done_at, log.len());
            }
            _ => panic!("a finished turn closes its live file"),
        }
    }

    #[test]
    fn a_turn_that_keeps_nothing_leaves_no_live_file_and_no_text() {
        let tmp = tempdir();
        // Text arrives, then the stream ends without a finish: the reply
        // fails for good, and the log keeps none of it.
        let body = response(&lh_testkit::events(&[json!({
            "choices": [{"index": 0, "delta": {"content": "never kept"},
                "finish_reason": null}]
        })]));
        let (_peer, cfg, clock) = followed(tmp.path(), body);
        let servers = Servers::new(clock.clone());
        let flag = Flag::new(false);
        let mut emit = |_: Event| Ok(());
        let path = tmp.path().join("session");
        let result = run(
            &cfg,
            &Task::Prompt("ask".into()),
            &path,
            &mut crate::turn::NativeHost::default(),
            None,
            &mut Sink {
                faulted: false,
                origin: None,
                spawn: Arc::new(|_| Err(Error::new("UnexpectedChild"))),
                emit: &mut emit,
                live: None,
                incarnation: Some("aa"),
                wake: None,
                run: 1,
                approve: None,
                servers: &servers,
                sessions: None,
                queued: None,
                seen: None,
                done_at: None,
                end: None,
            },
            &flag,
            &clock,
        );
        assert!(result.is_err());
        // The turn began, so its failure is in the log; a reader that had
        // the file open read it to its end, and once the turn ends the file
        // keeps nothing of a reply the turn did not keep.
        let log = std::fs::read(path.join(lh_host::session::LOG)).unwrap();
        assert!(String::from_utf8_lossy(&log).contains("\"type\":\"done\""));
        assert!(!path.join("live-aa-1.jsonl").exists());
    }

    /// One reply with the next `kind` sync of its session failing, and a
    /// refresh billed as the reply ends: the result, whether the turn
    /// faulted the log, its warnings, and the log length it reported.
    fn planted(
        tmp: &std::path::Path,
        kind: &'static str,
    ) -> (Result<Outcome>, bool, Vec<String>, u64) {
        let (_peer, cfg, clock) = followed(tmp, response(&chat(None)));
        let path = tmp.join("session");
        let servers = Servers::new(clock.clone());
        let lane = crate::warming::Lane::new(clock.clone(), Arc::new(|| {}));
        match kind {
            "panic" => lane.panicking(),
            kind => lh_host::session::fault::plant(&path, kind),
        }
        let bill = lane.clone();
        let warm = crate::record::Warm {
            at_ms: clock.wall_ms(),
            phase: lh_core::warming::Phase::Streaming,
            source: 0,
            exchange: crate::record::Attempt {
                attempt: 1,
                http_status: 200,
                body_sha256: "0123456789abcdef".into(),
                ..Default::default()
            },
        };
        let flag = Flag::new(false);
        let mut warnings = Vec::new();
        let mut emit = |event: Event| {
            match event {
                // The reply is the last record before the turn finishes.
                Event::Record(Record::Message { message }) if message.role == Role::Assistant => {
                    bill.pend(vec![warm.clone()]);
                }
                Event::Warning { content }
                    if content.starts_with(LOG_FAILED) || content.starts_with("cache warming") =>
                {
                    warnings.push(content);
                }
                _ => {}
            }
            Ok(())
        };
        let mut sink = Sink {
            faulted: false,
            origin: None,
            spawn: Arc::new(|_| Err(Error::new("UnexpectedChild"))),
            emit: &mut emit,
            live: None,
            incarnation: None,
            wake: None,
            run: 1,
            approve: None,
            servers: &servers,
            sessions: None,
            queued: None,
            seen: Some(0),
            done_at: None,
            end: None,
        };
        let result = run(
            &cfg,
            &Task::Prompt("ask".into()),
            &path,
            &mut NativeHost::new(lane),
            None,
            &mut sink,
            &flag,
            &clock,
        );
        let (faulted, seen) = (sink.faulted, sink.done_at.unwrap_or(0));
        drop(sink);
        (result, faulted, warnings, seen)
    }

    #[test]
    fn a_done_the_log_cannot_keep_faults_it_once_and_reports_no_end() {
        let tmp = tempdir();
        let (result, faulted, warnings, seen) = planted(tmp.path(), "done");
        assert_eq!(result.unwrap(), Outcome::Completed);
        assert!(faulted, "the owner starts nothing after this turn");
        assert_eq!(warnings, [format!("{LOG_FAILED}: IoError")]);
        assert_eq!(seen, 0, "an unsynced Done is no completion boundary");
    }

    #[test]
    fn a_panicking_refresh_warns_and_the_turn_still_completes() {
        let tmp = tempdir();
        let (result, faulted, warnings, _) = planted(tmp.path(), "panic");
        assert_eq!(result.unwrap(), Outcome::Completed);
        assert!(!faulted);
        assert_eq!(warnings, ["cache warming failed: WarmingWorkerFailed"]);
    }

    #[test]
    fn a_refresh_the_log_cannot_keep_faults_it_and_the_turn_still_completes() {
        let tmp = tempdir();
        let (result, faulted, warnings, seen) = planted(tmp.path(), "warm");
        assert_eq!(result.unwrap(), Outcome::Completed);
        assert!(faulted);
        assert_eq!(warnings, [format!("{LOG_FAILED}: IoError")]);
        assert_eq!(seen, 0);
        // Nothing follows the faulted refresh: not even the Done.
        let history =
            lh_host::session::history(&tmp.path().join("session"), &Flag::new(false)).unwrap();
        assert!(history.open);
    }

    #[test]
    fn a_decision_the_log_cannot_keep_runs_no_call() {
        let tmp = tempdir();
        let counter = tmp.path().join("counter");
        let command = format!("printf x > {}", counter.display());
        let peer = Peer::start(vec![response(&chat(Some(json!([lh_testkit::call(
            0, "c1", &command
        )]))))]);
        let path = tmp.path().join("config.json");
        write(
            &path,
            config(
                json!({"endpoint": format!("{}/model", peer.url), "model": "fixture",
                "allow_http": true, "environment": ["/bin/sh", "-c"],
                "policy": {"shell": "allow"}}),
            ),
        );
        let cfg = Config::load(&path, None).unwrap();
        let clock = Clock::test(None);
        let session = tmp.path().join("session");
        lh_host::session::fault::plant(&session, "policy");
        let servers = Servers::new(clock.clone());
        let mut warnings = Vec::new();
        let mut emit = |event: Event| {
            if let Event::Warning { content } = event
                && content.starts_with(LOG_FAILED)
            {
                warnings.push(content);
            }
            Ok(())
        };
        let mut sink = Sink {
            faulted: false,
            origin: None,
            spawn: Arc::new(|_| Err(Error::new("UnexpectedChild"))),
            emit: &mut emit,
            live: None,
            incarnation: None,
            wake: None,
            run: 1,
            approve: None,
            servers: &servers,
            sessions: None,
            queued: None,
            seen: None,
            done_at: None,
            end: None,
        };
        let flag = Flag::new(false);
        let result = run(
            &cfg,
            &Task::Prompt("ask".into()),
            &session,
            &mut crate::turn::NativeHost::default(),
            None,
            &mut sink,
            &flag,
            &clock,
        );
        assert_eq!(result.unwrap_err().name(), "IoError");
        assert!(sink.faulted);
        drop(sink);
        assert_eq!(warnings, [format!("{LOG_FAILED}: IoError")]);
        assert!(
            !counter.exists(),
            "the call ran before its decision was durable"
        );
        let history = lh_host::session::history(&session, &Flag::new(false)).unwrap();
        assert!(history.open);
    }

    #[test]
    fn queued_delivery_checks_cancellation_before_each_record_and_keeps_the_suffix() {
        let tmp = tempdir();
        let mut cfg = fixture(&tmp.path().join("config.json"));
        cfg.variables = Arc::new(Variables::new(Vec::new()));
        let clock = Clock::test(None);
        let servers = Servers::new(clock.clone());
        let queue = Queue::default();
        queue.push("queued one").unwrap();
        queue.push("queued two").unwrap();
        let flag = Flag::new(false);
        let mut delivered = Vec::new();
        let mut emit = |event| {
            if let Event::Record(Record::Message { message }) = event
                && message.role == Role::User
            {
                let text = message.content.unwrap();
                if text == "queued one" {
                    flag.store(true, Ordering::Release);
                }
                delivered.push(text);
            }
            Ok(())
        };
        let result = run(
            &cfg,
            &Task::Prompt("initial".into()),
            &tmp.path().join("session"),
            &mut crate::turn::NativeHost::default(),
            None,
            &mut Sink {
                faulted: false,
                origin: None,
                spawn: Arc::new(|_| Err(Error::new("UnexpectedChild"))),
                live: None,
                incarnation: None,
                wake: None,
                run: 0,
                emit: &mut emit,
                approve: None,
                servers: &servers,
                sessions: None,
                queued: Some(&queue),
                seen: None,
                done_at: None,
                end: None,
            },
            &flag,
            &clock,
        );
        assert_eq!(result.unwrap_err().name(), "Cancelled");
        assert_eq!(delivered, ["initial", "queued one"]);
        assert_eq!(queue.take(), ["queued two"]);
        queue.push("next turn").unwrap();
        assert_eq!(queue.claim().as_deref(), Some("next turn"));
    }

    #[test]
    fn deferred_compaction_is_prompt_only_one_shot_and_does_not_disable_later_compaction() {
        for (deferred, prompt, full) in [
            (false, true, true),
            (true, true, true),
            (true, true, false),
            (true, false, true),
        ] {
            let tmp = tempdir();
            let mut cfg = fixture(&tmp.path().join("config.json"));
            cfg.variables = Arc::new(Variables::new(Vec::new()));
            cfg.profile.compact_threshold = Some(lh_core::json::Int(1));
            let clock = Clock::test(None);
            let servers = Servers::new(clock.clone());
            let queue = Queue::default();
            if deferred {
                queue.defer_compaction();
            }
            let flag = Flag::new(false);
            // Stop at either boundary, before any provider request. An old
            // message plus synthetic usage makes automatic compaction due.
            let mut emit = |event| match event {
                Event::Compacting => Err(Error::new("SyntheticCompacting")),
                Event::Record(Record::Message { message })
                    if message.role == Role::User
                        && message.content.as_deref() == Some("initial") =>
                {
                    Err(Error::new("SyntheticInitial"))
                }
                _ => Ok(()),
            };
            let mut sink = Sink {
                faulted: false,
                origin: None,
                spawn: Arc::new(|_| Err(Error::new("UnexpectedChild"))),
                live: None,
                incarnation: None,
                wake: None,
                run: 0,
                emit: &mut emit,
                approve: None,
                servers: &servers,
                sessions: None,
                queued: Some(&queue),
                seen: None,
                done_at: None,
                end: None,
            };
            let path = tmp.path().join("session");
            let seed = Task::Prompt("seed".into());
            let mut log = crate::turn::NativeHost::default();
            let mut turn =
                Turn::open(&cfg, &seed, &path, &mut log, &mut sink, &flag, &clock).unwrap();
            turn.record(Message::text(Role::User, "older input".into()))
                .unwrap();
            turn.session.history.usage.last = Some(
                lh_core::usage::Usage::parse(&json!({
                    "prompt_tokens": u64::from(full), "completion_tokens": 0,
                }))
                .unwrap(),
            );
            let task = if prompt {
                Task::Prompt("initial".into())
            } else {
                Task::Compact(None)
            };
            let expected = if prompt && (deferred || !full) {
                "SyntheticInitial"
            } else {
                "SyntheticCompacting"
            };
            assert_eq!(turn.start(&task, None).unwrap_err().name(), expected);
            assert_eq!(
                queue.take_deferred(),
                deferred && !prompt,
                "only a prompt consumes the mark, even when not full"
            );
            if deferred && prompt && full {
                assert_eq!(
                    turn.auto_compact(true).unwrap_err().name(),
                    "SyntheticCompacting",
                    "a later mid-turn automatic compaction is not deferred"
                );
            }
            assert!(!queue.take_deferred());
        }
    }

    #[test]
    fn events_roundtrip_with_tagged_records_as_the_untagged_fallback() {
        let tmp = tempdir();
        let cfg = fixture(&tmp.path().join("config.json"));
        let failure = Failure {
            error: Some("SyntheticFailure".into()),
            detail: Some("synthetic detail".into()),
            at: Some("fixture.rs:1".into()),
        };
        let events = vec![
            Event::Requested,
            Event::Generating,
            Event::Text {
                content: "reply".into(),
            },
            Event::Reasoning {
                content: "thought".into(),
                elapsed_ms: 12,
            },
            Event::Warning {
                content: "warning".into(),
            },
            Event::Dropped,
            Event::Compacting,
            Event::Compacted {
                removed: 2,
                failure: Failure::default(),
            },
            Event::Compacted {
                removed: 0,
                failure,
            },
            Event::Note {
                content: "note".into(),
            },
            Event::Control {
                incarnation: "synthetic-authority".into(),
                run: None,
                seen: 0,
            },
            Event::Control {
                incarnation: "synthetic-authority".into(),
                run: Some(1),
                seen: 123,
            },
            Event::Returned {
                incarnation: "synthetic-authority".into(),
                sequence: 1,
                text: "full prompt\nincluding the next line".into(),
            },
            Event::Resolved { id: 1 },
            Event::Reset,
            Event::Approval {
                incarnation: "synthetic-authority".into(),
                run: 1,
                id: 1,
                tool_call_id: "call".into(),
                call: "pwd".into(),
                why: "ask".into(),
                child: None,
            },
            Event::Approval {
                incarnation: "synthetic-authority".into(),
                run: 1,
                id: 2,
                tool_call_id: "child-call".into(),
                call: "pwd".into(),
                why: "ask".into(),
                child: Some("child/sub".into()),
            },
        ];
        for event in events {
            let encoded = serde_json::to_value(event.clone()).unwrap();
            let decoded: Event = serde_json::from_value(encoded.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), encoded);
        }
        let records = vec![
            Record::Message {
                message: Message::text(Role::Assistant, "reply".into()),
            },
            Record::Policy(lh_core::record::PolicyRecord {
                tool_call_id: "call".into(),
                command: Some("pwd".into()),
                mcp: None,
                agent: None,
                decision: Some(lh_core::policy::Action::Allow),
                rule: Some(1),
                why: None,
                approval: None,
            }),
            Record::Edit {
                messages: vec![
                    lh_core::record::Entry::Keep(0),
                    lh_core::record::Entry::New(Box::new(Message::text(
                        Role::User,
                        "edited".into(),
                    ))),
                ],
            },
            Record::Frame(frame(&cfg, &[])),
            Record::Settings(Settings {
                name: None,
                profile: cfg.name.clone(),
                effort: None,
                environment: None,
            }),
            Record::Started { at_ms: 42 },
            Record::Attempt(lh_core::record::Attempt {
                attempt: 1,
                http_status: 200,
                body_sha256: "0123456789abcdef".into(),
                ..lh_core::record::Attempt::default()
            }),
            Record::Trace(lh_host::session::trace::turn(&cfg, build(), None, None)),
            Record::Child {
                name: "child".into(),
                profile: "fixture".into(),
            },
            Record::done(&Ok(Outcome::Completed), 7),
            Record::done(&Ok(Outcome::ApprovalRequired), 8),
            Record::done(&Err(Error::new("SyntheticFailure")), 9),
        ];
        for record in records {
            let expected = serde_json::to_value(&record).unwrap();
            let encoded = serde_json::to_value(Event::Record(record).clone()).unwrap();
            assert_eq!(encoded, expected, "records keep their existing wire schema");
            let decoded: Event = serde_json::from_value(encoded.clone()).unwrap();
            assert!(matches!(&decoded, Event::Record(_)), "{encoded}");
            assert_eq!(serde_json::to_value(decoded).unwrap(), encoded);
        }
    }

    #[test]
    fn tasks_roundtrip_with_an_explicit_tagged_schema() {
        for (task, expected) in [
            (
                Task::Prompt("hello".into()),
                json!({"type":"prompt","content":"hello"}),
            ),
            (
                Task::Compact(None),
                json!({"type":"compact","content":null}),
            ),
            (
                Task::Compact(Some("summarize".into())),
                json!({"type":"compact","content":"summarize"}),
            ),
        ] {
            let encoded = serde_json::to_value(task.clone()).unwrap();
            assert_eq!(encoded, expected);
            let decoded: Task = serde_json::from_value(encoded.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), encoded);
        }
    }

    #[test]
    fn a_turn_uses_submitting_auth_and_proxy_variables_in_the_host_config_directory() {
        if !Path::new("/bin/sh").is_file() {
            eprintln!("skipping: /bin/sh is not available");
            return;
        }
        let tmp = tempdir();
        let host = tmp.path().join("host");
        let project = tmp.path().join("project");
        std::fs::create_dir(&host).unwrap();
        std::fs::create_dir(&project).unwrap();
        std::fs::write(host.join("key"), "printf '%s' \"$LH_TEST_TOKEN\"").unwrap();
        std::fs::write(project.join("key"), "printf project-key").unwrap();
        let proxy = Peer::start(vec![response(&chat(None))]);
        let path = host.join("config.json");
        write(
            &path,
            config(json!({
                "endpoint": "http://provider.invalid/model", "model": "fixture",
                "api_key_command": ". ./key", "allow_http": true, "proxy_env": true,
                "environment": ["/bin/sh", "-c"]
            })),
        );
        let mut cfg = Config::load(&path, None).unwrap();
        cfg.variables = Arc::new(Variables::new(vec![
            ("HOME".into(), tmp.path().into()),
            ("XDG_CONFIG_HOME".into(), tmp.path().into()),
            ("XDG_STATE_HOME".into(), tmp.path().into()),
            ("XDG_CACHE_HOME".into(), tmp.path().into()),
            ("PATH".into(), "/submitting/bin".into()),
            (
                "LH_TEST_TOKEN".into(),
                "synthetic-turn-submitting-key".into(),
            ),
            ("BASH_ENV".into(), project.join("key").into()),
            ("http_proxy".into(), proxy.url.clone().into()),
        ]));
        let clock = Clock::test(None);
        let servers = Servers::new(clock.clone());
        let mut emit = |_| Ok(());
        let host = crate::runtime::Host::new(Some(tmp.path()), clock.clone()).unwrap();
        let mut sink = Sink {
            faulted: false,
            origin: None,
            spawn: host.spawn(),
            live: None,
            incarnation: None,
            wake: None,
            run: 0,
            emit: &mut emit,
            approve: None,
            servers: &servers,
            sessions: Some(tmp.path()),

            queued: None,
            seen: None,
            done_at: None,
            end: None,
        };
        let outcome = run(
            &cfg,
            &Task::Prompt("go".into()),
            &tmp.path().join("session"),
            &mut crate::turn::NativeHost::default(),
            None,
            &mut sink,
            &Flag::new(false),
            &clock,
        )
        .unwrap();
        assert_eq!(outcome, Outcome::Completed);
        let requests = proxy.finish();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0]
                .head
                .starts_with("POST http://provider.invalid/model HTTP/1.1\r\n")
        );
        assert!(
            requests[0]
                .head
                .contains("authorization: Bearer synthetic-turn-submitting-key\r\n")
        );
        assert!(!requests[0].head.contains("project-key"));
    }

    #[test]
    fn a_failed_log_stops_compaction_without_a_request_or_history_change() {
        use crate::turn::{Sink, Task};
        use lh_host::{cancel::Flag, clock::Clock, config::Config, mcp::Servers};
        use lh_testkit::{config, tempdir, write};
        use serde_json::json;
        let tmp = tempdir();
        let path = tmp.path().join("config");
        write(
            &path,
            config(json!({"endpoint":"http://127.0.0.1:1","model":"fixture","allow_http":true})),
        );
        let cfg = Config::load(&path, None).unwrap();
        let flag = Flag::new(false);
        let clock = Clock::test(None);
        let servers = Servers::new(clock.clone());
        let host = crate::runtime::Host::new(None, clock.clone()).unwrap();
        let mut events = Vec::new();
        let mut emit = |event| {
            events.push(serde_json::to_value(event).unwrap());
            Ok(())
        };
        let mut sink = Sink {
            faulted: false,
            origin: None,
            spawn: host.spawn(),
            live: None,
            incarnation: None,
            wake: None,
            run: 0,
            emit: &mut emit,
            approve: None,
            servers: &servers,
            sessions: None,
            queued: None,
            seen: None,
            done_at: None,
            end: None,
        };
        let session = tmp.path().join("session");
        let task = Task::Prompt("work".into());
        let mut log = crate::turn::NativeHost::default();
        let mut turn =
            Turn::open(&cfg, &task, &session, &mut log, &mut sink, &flag, &clock).unwrap();
        turn.record(Message::text(Role::User, "work".into()))
            .unwrap();
        turn.record(Message::text(Role::Assistant, "answer".into()))
            .unwrap();
        let before = serde_json::to_value(&turn.session.history.messages).unwrap();
        turn.session.journal.failed = true;
        assert_eq!(
            turn.compact("summarize".into()).unwrap_err().name(),
            "LogFailed"
        );
        assert_eq!(
            serde_json::to_value(&turn.session.history.messages).unwrap(),
            before
        );
        drop(turn);
        assert!(
            events
                .iter()
                .any(|e| e["type"] == "compacted" && e["error"] == "LogFailed")
        );
        assert!(!events.iter().any(|e| e["type"] == "attempt"));
    }

    #[test]
    fn a_rollback_reporting_failure_is_fatal_and_ends_compaction() {
        use crate::turn::{Sink, Task};
        use lh_host::{cancel::Flag, clock::Clock, config::Config, mcp::Servers};
        use lh_testkit::{Peer, config, tempdir, write};
        use serde_json::json;
        let tmp = tempdir();
        let peer = Peer::start(vec![
            b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
        ]);
        let path = tmp.path().join("config");
        write(
            &path,
            config(json!({"endpoint":peer.url,"model":"fixture","allow_http":true})),
        );
        let cfg = Config::load(&path, None).unwrap();
        let flag = Flag::new(false);
        let clock = Clock::test(None);
        let servers = Servers::new(clock.clone());
        let host = crate::runtime::Host::new(None, clock.clone()).unwrap();
        let mut events = Vec::new();
        let mut emit = |event| {
            let restoring = matches!(&event, Event::Record(Record::Edit { .. }));
            events.push(serde_json::to_value(event).unwrap());
            if restoring {
                Err(Error::new("RestoreReportingFailed"))
            } else {
                Ok(())
            }
        };
        let mut sink = Sink {
            faulted: false,
            origin: None,
            spawn: host.spawn(),
            live: None,
            incarnation: None,
            wake: None,
            run: 0,
            emit: &mut emit,
            approve: None,
            servers: &servers,
            sessions: None,
            queued: None,
            seen: None,
            done_at: None,
            end: None,
        };
        let session = tmp.path().join("session");
        let task = Task::Prompt("work".into());
        let mut log = crate::turn::NativeHost::default();
        let mut turn =
            Turn::open(&cfg, &task, &session, &mut log, &mut sink, &flag, &clock).unwrap();
        turn.log(Record::Started { at_ms: 1 }).unwrap();
        turn.record(Message::text(Role::User, "work".into()))
            .unwrap();
        let before = serde_json::to_value(&turn.session.history.messages).unwrap();
        // A request failure would normally be recoverable. Failure to report
        // its rollback must instead be fatal, even though the log is writable.
        assert_eq!(
            turn.compact("summarize".into()).unwrap_err().name(),
            "RestoreReportingFailed"
        );
        assert!(!turn.session.journal.failed);
        assert_eq!(
            serde_json::to_value(&turn.session.history.messages).unwrap(),
            before
        );
        drop(turn);
        let persisted = lh_host::session::history(&session, &flag).unwrap();
        assert_eq!(serde_json::to_value(&persisted.messages).unwrap(), before);
        assert!(
            events
                .iter()
                .any(|e| e["type"] == "compacted" && e["error"] == "RestoreReportingFailed")
        );
        assert_eq!(peer.finish().len(), 1);
    }
}
