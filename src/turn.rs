//! One turn: request → check the whole batch → policy → tools → record, until
//! the model stops calling tools. Prompts the user sends while it runs wait in
//! a queue and go in at the next pause: after a reply and its batch, before
//! the next request. A broken stream retries or continues from the text so
//! far; every attempt and decision is reported as an `Event`. A turn ends
//! only once the children it started are idle.
mod agents;
mod compact;
mod model;
mod tools;

use crate::{
    auth,
    cancel::{self, Flag},
    clock::Clock,
    config::Config,
    conversation::{self, AgentAction, Message, Role, Status, ToolResult},
    error::{Error, Fact, Result},
    executor::{Argv, ShellCall},
    file,
    http::Client,
    mcp::Servers,
    policy::Approval,
    queue::Queue,
    session::{Frame, Header, History, Origin, Outcome, Record, Session, Settings, Trace},
    usage::Cost,
    wire::Effort,
};
pub use model::unsent;
use serde::Serialize;
use serde_json::{Map, Value};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
pub(crate) use tools::scrub;

pub use crate::session::Failure;

/// Everything a turn reports. `--json` prints these one per line and the UI
/// draws them: each record as the log keeps it, and around them what the log
/// never keeps, streamed text, warnings, and compaction.
// A record is the common event and lives only until it is drawn or printed,
// so boxing it saves nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// Streamed text. It is final once its message record arrives.
    Text {
        content: String,
    },
    Reasoning {
        content: String,
        /// Since the attempt began, when this delta arrived.
        elapsed_ms: u64,
    },
    Warning {
        content: String,
    },
    /// The text streamed so far is not kept: the retry starts the reply over.
    Dropped,
    /// A compaction prompt was sent; the reply that follows is its summary.
    Compacting,
    /// The end of compaction: the messages removed, or its failure. A failed
    /// log can leave already-written messages active instead of restoring history.
    Compacted {
        removed: usize,
        #[serde(flatten)]
        failure: Failure,
    },
    /// A `/` command ran outside a turn; `content` says what it did. The
    /// terminal UI shows this on its status line instead, so only the web
    /// client receives one.
    Note {
        content: String,
    },
    /// A call waiting for the user's answer, which the web client gives
    /// over HTTP: `id` is what its answer names, and `call` is the command,
    /// the MCP call, or the message to a child, as it is shown.
    Approval {
        id: u64,
        tool_call_id: String,
        call: String,
        why: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        child: Option<String>,
    },
    #[serde(untagged)]
    Record(Record),
}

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
    /// Shown to the user in place of the call, where descriptions are on.
    pub fn description(&self) -> &str {
        match self {
            Self::Shell(call) => &call.description,
            Self::Mcp(call) => &call.description,
            Self::Agent(call) => &call.description,
        }
    }
}
/// An `agent` call, checked: a message's `profile` is its child's, and its
/// prompt holds its input.
#[derive(Clone, Debug)]
pub struct AgentCall {
    pub tool_call_id: String,
    pub action: AgentAction,
    pub description: String,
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
    pub description: String,
    pub timeout_s: u32,
    pub output: Option<String>,
}

/// Asks about one `ask` call, given the policy rule that asks.
pub type Approve<'a> = dyn FnMut(&Request, &str) -> Result<Approval> + 'a;
/// Asks about a call of the child labeled first, such as `NAME` or
/// `NAME/SUB`, while its own flag says whether it still runs.
pub type Ask = dyn Fn(&str, &Request, &str, &Flag) -> Result<Approval> + Send + Sync;
pub struct Sink<'a> {
    /// Parent dispatch, present only when this child's own tracing is on.
    pub origin: Option<Origin>,
    pub emit: &'a mut dyn FnMut(Event) -> Result<()>,
    /// Without an approver, `ask` ends the turn with `approval_required`.
    pub approve: Option<&'a mut Approve<'a>>,
    /// The MCP servers this lh process started; they outlive the turn.
    pub servers: &'a Servers,
    /// The sessions root, if known: a child's id names its parent only
    /// under it.
    pub sessions: Option<&'a Path>,
    /// Asks the user about children's calls, in the order they come;
    /// without it, a child's `ask` ends its turn with `approval_required`.
    pub ask: Option<Arc<Ask>>,
    /// Prompts the user sent while the turn runs; `None` in scripted runs,
    /// which cannot type.
    pub queued: Option<&'a Queue>,
    /// The log length the user last saw, so a turn never answers what they
    /// did not see: a log of another length, or one gone, fails with
    /// `SessionChanged` before anything is written. Set to the length the
    /// turn leaves. `None` in scripted runs.
    pub seen: Option<&'a mut u64>,
}

/// What a run does.
pub enum Task {
    /// Answer a prompt.
    Prompt(String),
    /// Compact with this text, else the compaction prompt.
    Compact(Option<String>),
}

/// Run `task` in the session at `path`, named `name` if given. Every run
/// ends with a `done` record, kept in the log once the turn began.
pub fn run(
    cfg: &Config,
    task: &Task,
    path: &Path,
    name: Option<&str>,
    sink: &mut Sink<'_>,
    flag: &Flag,
    clock: &Clock,
) -> Result<Outcome> {
    let started = clock.now();
    let done = |result: &Result<Outcome>| {
        let mut done = Record::done(result, clock.since(started).as_millis() as u64);
        if cfg.file.tracing
            && let Record::Done { at_ms, .. } = &mut done
        {
            *at_ms = Some(clock.wall_ms());
        }
        done
    };
    let mut turn = match Turn::open(cfg, task, path, sink, flag, clock) {
        Ok(turn) => turn,
        Err(error) => {
            let result = Err(error);
            let _ = (sink.emit)(Event::Record(done(&result)));
            return result;
        }
    };
    let result = turn.start(task, name).map_err(|error| turn.files(error));
    // A turn that stops for an approval no one can give lets its children
    // finish, so their logs end as they would have, not cancelled.
    if let Ok(Outcome::ApprovalRequired) = result {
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
    let done = done(&result);
    // A turn that began ends in the log; else it is only reported.
    if turn.session.history.open {
        let _ = turn.session.append(done.clone());
    }
    if let Some(seen) = turn.sink.seen.as_deref_mut() {
        *seen = turn.session.bytes();
    }
    let _ = turn.emit(Event::Record(done));
    result
}

/// Where requests go, how, and what they carry besides `messages`, as `cfg`
/// makes it. `mcp` and `agent` stay declared for a conversation that called
/// them, as providers may refuse calls to a tool they were not offered.
pub fn frame(cfg: &Config, messages: &[Message]) -> Frame {
    let profile = &cfg.profile;
    let (timeout_s, described) = (cfg.file.command_timeout_s.0, cfg.file.command_descriptions);
    let mut tools = vec![conversation::shell_schema(
        &cfg.prompts.shell,
        timeout_s,
        described,
        &profile.media,
    )];
    if !profile.mcp.is_empty() || conversation::used(messages, "mcp") {
        let servers = profile.servers();
        tools.push(conversation::mcp_schema(
            &cfg.prompts.mcp,
            &servers,
            timeout_s,
            described,
        ));
    }
    if !profile.agents.is_empty() || conversation::used(messages, "agent") {
        tools.push(conversation::agent_schema(
            &cfg.prompts.agent,
            &profile.agents,
            profile.max_running_agents.0,
            described,
        ));
    }
    Frame {
        endpoint: profile.endpoint.clone(),
        wire: profile.wire,
        model: profile.model.clone(),
        effort: profile.reasoning_effort,
        max_tokens: profile.max_tokens.map(|n| n.0),
        instructions: cfg.prompts.instructions.clone(),
        tools,
        extra_body: profile.extra_body.clone(),
        cache_ttl: profile.effective_cache_ttl(),
    }
}

/// What applying `cfg` to the session `history` holds changes, in words,
/// such as "changes model, tools; re-reads ~N tokens, ~$X": the frame's
/// fields, then what `change` says.
pub fn note(cfg: &Config, history: &History, session: &Path) -> Option<String> {
    match check(cfg, history, session) {
        Ok(note) => note,
        Err(error) => {
            let new = frame(cfg, &history.messages);
            let changed = history
                .frame
                .as_ref()
                .map(|old| changed(old, &new))
                .unwrap_or_default();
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
    let Some(old) = history.frame.as_ref() else {
        return Ok(None);
    };
    let new = frame(cfg, &history.messages);
    let changed = changed(old, &new);
    let Some(cache) = project(
        history,
        &new,
        rates(cfg, &new.model),
        session,
        &cfg.profile.media,
    )?
    else {
        return Ok(None);
    };
    Ok(Some(format!("changes {}; {cache}", changed.join(", "))))
}
/// What recording `new` over the newest frame in `history` does to the
/// provider's cache, in words, such as "re-reads ~N tokens, ~$X": `None`
/// when it changes nothing. N is the last request's prompt, unknown after an
/// edit; $X its price as a cache write, else as input, at `cost`'s rates
/// for a prompt of N. It also says how many replies' reasoning the target
/// request leaves out, or why it cannot send the conversation.
pub fn change(
    history: &History,
    new: &Frame,
    cost: Option<Cost>,
    session: &Path,
    taken: &[crate::media::Kind],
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
    taken: &[crate::media::Kind],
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
            let price = crate::usage::dollars(n as f64 * rate / 1e6);
            format!("{verb} ~{n} tokens, ~{price}")
        }
    };
    if unsent > 0 {
        let noun = if unsent == 1 { "reply" } else { "replies" };
        note += &format!("; leaves out reasoning from {unsent} {noun}");
    }
    Ok(Some(note))
}
/// The rates of `cfg`'s profile, when they price `model`: a price belongs to
/// the model the request goes to, not to a profile edited or picked since.
pub fn rates(cfg: &Config, model: &str) -> Option<Cost> {
    cfg.profile.cost.filter(|_| cfg.profile.model == model)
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
    let (Header { cwd, .. }, settings) = match crate::session::recorded(session) {
        Err(error) if error.name() == "FileNotFound" => return Ok(None),
        recorded => recorded?,
    };
    let last = settings.as_ref().map(|settings| settings.profile.as_str());
    let cfg = if strict {
        Config::load(config, profile.or(last))?
    } else {
        let profiles = Config::names(config)?;
        let profile = profile.or(last.filter(|name| profiles.iter().any(|p| p == name)));
        Config::load(config, profile)?
    };
    let effort = settings.and_then(|settings| settings.effort);
    continued(cfg, &cwd, effort).map(Some)
}
/// `cfg` continuing a session in its host directory `cwd`, at `effort` when
/// its profile offers it. `cfg.file.environment` stays a new-session default;
/// an existing turn always takes its actual launcher from the loaded header.
pub fn continued(mut cfg: Config, cwd: &Path, effort: Option<Effort>) -> Result<Config> {
    if let Some(effort) = effort
        && cfg.efforts().contains(&effort)
    {
        cfg.set_effort(effort)?;
    }
    cwd.clone_into(&mut cfg.cwd);
    Ok(cfg)
}

/// The key `command` prints, run on this machine in the config's directory
/// with the configured command time limit: never through the environment,
/// so the key stays here, and never in the project, so a relative helper
/// path cannot be one the project put there.
pub(crate) fn api_key(cfg: &Config, command: &str, flag: &Flag, clock: &Clock) -> Result<String> {
    let timeout = std::time::Duration::from_secs(cfg.file.command_timeout_s.0.into());
    let dir = cfg.path.parent().unwrap_or(&cfg.cwd);
    auth::command_key(command, dir, timeout, flag, clock)
}

struct Turn<'a, 'b> {
    cfg: &'a Config,
    client: Client,
    session: Session,
    path: PathBuf,
    /// Host launch context, frozen from the loaded session header.
    cwd: PathBuf,
    environment: Argv,
    key: Option<String>,
    agents: agents::Agents,
    /// The last model call failed by its request: the network, the provider,
    /// or what the provider sent; not lh, its log, or a cancel.
    request_failed: bool,
    sink: &'a mut Sink<'b>,
    flag: &'a Flag,
}
impl<'a, 'b> Turn<'a, 'b> {
    /// Everything a turn needs, checked, and its session open or started.
    fn open(
        cfg: &'a Config,
        task: &Task,
        path: &Path,
        sink: &'a mut Sink<'b>,
        flag: &'a Flag,
        clock: &Clock,
    ) -> Result<Self> {
        let path = file::absolute(path)?;
        if cfg.file.allow_http {
            (sink.emit)(Event::Warning {
                content: "Plaintext HTTP explicitly enabled".into(),
            })?;
        }
        let client = Client::new(
            cfg.file.ca_file.as_deref(),
            cfg.file.proxy_env,
            clock.clone(),
        )?;
        let key = cfg.profile.api_key_command.as_deref();
        let key = key
            .map(|command| api_key(cfg, command, flag, clock))
            .transpose()?;
        cancel::check(flag)?;
        let seen = sink.seen.as_deref().copied();
        let (mut session, created) = match task {
            // A view that read a log never starts one where it was.
            Task::Prompt(_) if seen.unwrap_or(0) == 0 => Session::open(&path)?,
            _ => match Session::existing(&path) {
                Err(error) if error.name() == "FileNotFound" => {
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
        if seen.is_some_and(|seen| seen != session.bytes()) {
            return Err(Error::new("SessionChanged"));
        }
        // A session is never left without its header, even by a cancel.
        if created {
            let header = Header {
                cwd: cfg.cwd.clone(),
                environment: cfg.file.environment.clone(),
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
        let (cwd, environment) = (header.cwd.clone(), header.environment.clone());
        cancel::check(flag)?;
        Ok(Turn {
            cfg,
            client,
            session,
            path,
            cwd,
            environment,
            key,
            agents: agents::Agents::default(),
            request_failed: false,
            sink,
            flag,
        })
    }
}
impl Turn<'_, '_> {
    fn start(&mut self, task: &Task, name: Option<&str>) -> Result<Outcome> {
        if self.session.history.torn {
            (self.sink.emit)(Event::Warning {
                content: "the log ended in a line cut short; it is dropped, \
                          and the log as it was kept as damaged-N.jsonl"
                    .into(),
            })?;
        }
        // The frame changes only when the user applies it. An unchanged
        // frame needs no advisory projection; sending still validates media.
        if self.frame() != &frame(self.cfg, &self.session.history.messages)
            && let Some(note) = note(self.cfg, &self.session.history, self.session.dir.path())
        {
            let apply = match self.sink.queued {
                Some(_) => "/profile",
                None => "--profile",
            };
            let content = format!(
                "config changed: `{apply} {}` applies it ({note})",
                self.cfg.name
            );
            (self.sink.emit)(Event::Warning { content })?;
        }
        // Requests go to the frame's endpoint with the profile's key, which
        // belongs to the profile's endpoint: until the user applies a changed
        // one, nothing is sent or written.
        if self.frame().endpoint != self.cfg.profile.endpoint {
            let error = Error::new("EndpointChanged").field("endpoint");
            return Err(error.path(&self.cfg.path));
        }
        let start = self.session.bytes();
        settle(&mut self.session, self.cfg, name)?;
        if self.session.bytes() > start {
            let settings = self.session.history.settings.clone().unwrap();
            self.emit(Event::Record(Record::Settings(settings)))?;
        }
        let at_ms = self.client.clock().wall_ms();
        self.log(Record::Started { at_ms })?;
        if self.cfg.file.tracing {
            let cost = rates(self.cfg, &self.frame().model);
            let trace = Trace::turn(self.cfg, cost, self.sink.origin.clone());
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
                self.auto_compact(false)?;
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
            let response = self.respond()?;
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
        while let Some(text) = queue.first() {
            self.record(Message::text(Role::User, text))?;
            queue.pop();
            delivered = true;
        }
        Ok(delivered)
    }

    fn record(&mut self, message: Message) -> Result<()> {
        self.log(Record::Message { message })
    }
    /// Append the record to the session, then report it.
    fn log(&mut self, record: Record) -> Result<()> {
        self.session.append(record.clone())?;
        self.emit(Event::Record(record))
    }
    fn emit(&mut self, event: Event) -> Result<()> {
        (self.sink.emit)(event)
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
