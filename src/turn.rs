//! One turn: request → check the whole batch → policy → tools → record, until
//! the model stops calling tools. Prompts the user sends while it runs wait in
//! a queue and go in at the next pause: after a reply and its batch, before
//! the next request. A broken stream retries or continues from the text so
//! far; every attempt and decision is reported as an `Event`.
mod compact;
mod model;
mod tools;

use crate::{
    auth,
    cancel::{self, Flag},
    clock::Clock,
    config::Config,
    conversation::{Message, PROMPT_LIMIT, Role, Status, ToolResult},
    error::{Error, Fact, Result},
    executor::ShellCall,
    file,
    http::Client,
    policy::{Approval, Decision, Policy},
    queue::Queue,
    session::{Auth, Header, Meta, Record, Session},
    usage::{Speed, Usage, UsageTotal},
    wire::Wire,
};
use serde::Serialize;
use serde_json::json;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    time::Instant,
};
use tools::environment;

/// Everything a turn reports. `--json` prints these one per line and the UI
/// draws them. The session's debug log keeps `started`, `attempt`,
/// `approval_required`, the compaction events, and `done` as they are, and
/// recorded messages in short form, never their content; streamed text and
/// warnings stay out.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Started {
        session: PathBuf,
        /// The turn's number in this session, from the session's own log.
        turn: u64,
        continued: bool,
        cwd: PathBuf,
        shell: PathBuf,
        /// Who is answering: the profile, model, effort, and wire.
        profile: String,
        model: String,
        effort: Option<&'static str>,
        wire: Wire,
    },
    /// Streamed text. It is final once its `assistant` message arrives.
    Text {
        content: String,
    },
    /// A prompt the user sent while the turn ran, taken from the queue and
    /// recorded where it entered the conversation.
    User {
        message: Message,
    },
    Reasoning {
        content: String,
        /// Since the turn began, when this delta arrived.
        elapsed_ms: u64,
    },
    /// One HTTP exchange. `retry_ms` is set when another attempt follows;
    /// `speed` when it succeeded. `body_sha256` is a short hash of the
    /// request body, never its text: two requests that share a prefix share
    /// it, so a cache hit or a prefix break is auditable.
    Attempt {
        attempt: u32,
        http_status: u16,
        #[serde(flatten)]
        failure: Failure,
        bytes: usize,
        ms: u64,
        retry_ms: Option<u64>,
        speed: Option<Speed>,
        body_sha256: String,
    },
    /// A recorded assistant message: a full answer, or the text kept from a
    /// broken or cancelled stream (never with tool calls).
    Assistant {
        message: Message,
        usage: Option<Usage>,
    },
    ApprovalRequired {
        tool_call_id: String,
        command: String,
        cwd: PathBuf,
        shell: PathBuf,
        decision: Decision,
    },
    Tool {
        message: Message,
    },
    Warning {
        content: String,
    },
    /// A compaction prompt was sent; the reply that follows is its summary.
    Compacting,
    /// The end of a compaction: the messages it removed, or why it failed and
    /// changed nothing.
    Compacted {
        removed: usize,
        #[serde(flatten)]
        failure: Failure,
    },
    /// `totals` only in the debug log.
    Done {
        outcome: Option<Outcome>,
        #[serde(flatten)]
        failure: Failure,
        #[serde(skip_serializing_if = "Option::is_none")]
        totals: Option<Totals>,
    },
}

/// How an event records a failure: `error`, the name scripts match; then,
/// for a failure, `detail`, its facts in one line, when it has any, and
/// `at`, where in lh it was made.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Failure {
    pub error: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
}
impl Failure {
    pub fn of<T>(result: &Result<T>) -> Self {
        let Err(error) = result else {
            return Self::default();
        };
        Self {
            error: Some(error.name()),
            detail: (!error.facts().is_empty()).then(|| error.to_string()),
            at: Some(error.location().to_string()),
        }
    }
}

/// One turn's totals: what it did, what it cost, and how long it took. Only
/// the debug log writes them, on the line that ends the turn. Token counts are
/// the recorded usage of its replies; a reply that reported none leaves a
/// count short rather than wrong.
#[derive(Serialize)]
pub struct Totals {
    /// Replies recorded in this turn.
    replies: u64,
    /// Calls the model asked for, run or not.
    calls: u64,
    prompt_tokens: u64,
    completion_tokens: u64,
    reasoning_tokens: u64,
    /// Provider-reported cost, when every response reported one.
    cost_usd: Option<f64>,
    /// Milliseconds since the turn began.
    ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Completed,
    ApprovalRequired,
}

/// Asks about one `ask` call.
pub type Approve<'a> = dyn FnMut(&ShellCall) -> Result<Approval> + 'a;
pub struct Sink<'a> {
    pub emit: &'a mut dyn FnMut(Event) -> Result<()>,
    /// Without an approver, `ask` ends the turn with `approval_required`.
    pub approve: Option<&'a mut Approve<'a>>,
    /// Prompts the user sent while the turn runs; `None` in scripted runs,
    /// which cannot type.
    pub queued: Option<&'a Queue>,
}

/// What a run does.
pub enum Task {
    /// Answer a prompt.
    Prompt(String),
    /// Compact with this text, else the compaction prompt.
    Compact(Option<String>),
}

pub fn run(
    cfg: &Config,
    task: &Task,
    path: &Path,
    sink: &mut Sink<'_>,
    flag: &Flag,
    clock: &Clock,
) -> Result<Outcome> {
    let policy = cfg.policy()?;
    let header = header(cfg)?;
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
        .map(|command| auth::command_key(command, flag, clock))
        .transpose()?;
    let compact_prompt = prompt(cfg, "compact", &cfg.file.compact, DEFAULT_COMPACT)?;
    let resume_prompt = prompt(cfg, "resume", &cfg.file.resume, DEFAULT_RESUME)?;
    if compact_prompt.is_empty() || resume_prompt.is_empty() {
        return Err(Error::new("InvalidPrompt"));
    }
    cancel::check(flag)?;
    let (mut session, created) = match task {
        Task::Prompt(_) => Session::open(&path)?,
        Task::Compact(_) => match Session::existing(&path) {
            Err(error) if error.name() == "FileNotFound" => {
                return Err(Error::new("NothingToCompact"));
            }
            session => (session?, false),
        },
    };
    let shell = header.shell.clone();
    if created {
        session.start(header)?;
        // When it began, and the file a :name goes in. Best effort: a
        // session without it is simply undated and unnamed.
        let _ = Meta::begin(&path, clock.wall_ms());
    } else {
        session.load(&header, flag)?;
    }
    cancel::check(flag)?;
    let number = session.turns();
    let mut turn = Turn {
        cfg,
        client,
        policy,
        session,
        path: &path,
        shell,
        environment: environment(std::env::vars_os(), &path, key.as_deref()),
        key,
        compact_prompt,
        resume_prompt,
        compacting: false,
        sink,
        flag,
        started: clock.now(),
        turn: number,
        replies: 0,
        calls: 0,
        usage: UsageTotal::default(),
    };
    let result = turn
        .start(task, !created)
        .map_err(|error| turn.files(error));
    // The caller reports the end; the debug log records it too, with totals.
    turn.end(result.as_ref().ok().copied(), Failure::of(&result));
    result
}

/// The same identity is used for read-only UI history and turn execution.
pub fn header(cfg: &Config) -> Result<Header> {
    let instructions = prompt(
        cfg,
        "instructions",
        &cfg.file.instructions,
        DEFAULT_INSTRUCTIONS,
    )?;
    let shell = cfg.file.shell.clone().unwrap_or_else(|| {
        if Path::new("/bin/bash").is_file() {
            "/bin/bash".into()
        } else {
            "/bin/sh".into()
        }
    });
    if !shell.is_file() {
        let error = Error::new("InvalidShell").path(&shell);
        return Err(match cfg.file.shell {
            Some(_) => cfg.named("shell", error),
            None => error,
        });
    }
    Ok(Header {
        endpoint: cfg.profile.endpoint.clone(),
        model: cfg.profile.model.clone(),
        wire: cfg.profile.wire,
        auth_mode: match cfg.profile.auth_dir {
            Some(_) => Auth::Chatgpt,
            None => Auth::External,
        },
        cwd: cfg.cwd.clone(),
        shell,
        instructions,
    })
}

/// The prompts used when the config names no file.
const DEFAULT_INSTRUCTIONS: &str = include_str!("prompts/instructions.md");
const DEFAULT_COMPACT: &str = include_str!("prompts/compact.md");
const DEFAULT_RESUME: &str = include_str!("prompts/resume.md");
/// The text of the prompt file at `path`, else the default.
/// The prompt file at `path`, which the configuration's `field` names, else
/// `default`.
fn prompt(
    cfg: &Config,
    field: &'static str,
    path: &Option<PathBuf>,
    default: &str,
) -> Result<String> {
    let Some(path) = path else {
        return Ok(default.into());
    };
    let bytes = file::read(path, PROMPT_LIMIT).map_err(|error| cfg.named(field, error))?;
    String::from_utf8(bytes).map_err(|_| Error::new("InvalidUtf8"))
}

struct Turn<'a, 'b> {
    cfg: &'a Config,
    client: Client,
    policy: Policy,
    session: Session,
    path: &'a Path,
    shell: PathBuf,
    environment: Vec<(OsString, OsString)>,
    key: Option<String>,
    compact_prompt: String,
    resume_prompt: String,
    /// A compaction is running: its own requests never start another.
    compacting: bool,
    sink: &'a mut Sink<'b>,
    flag: &'a Flag,
    started: Instant,
    /// The turn's number in the session, stamped on every debug line.
    turn: u64,
    /// Assistant replies recorded in this turn.
    replies: u64,
    /// Tool calls the model asked for in this turn.
    calls: u64,
    /// Usage recorded in this turn, for its totals.
    usage: UsageTotal,
}
impl Turn<'_, '_> {
    fn start(&mut self, task: &Task, continued: bool) -> Result<Outcome> {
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
            if let Some(artifact) = &result.artifact {
                text += &format!("\noutput so far in {artifact}");
            }
            self.record(Message::tool(id, result, text), None)?;
        }
        let (cfg, path, shell) = (self.cfg, self.path, self.shell.clone());
        self.emit(Event::Started {
            session: path.into(),
            turn: self.turn,
            continued,
            cwd: cfg.cwd.clone(),
            shell,
            profile: cfg.name.clone(),
            model: cfg.profile.model.clone(),
            effort: cfg.profile.reasoning_effort.map(|effort| effort.label()),
            wire: cfg.profile.wire,
        })?;
        match task {
            Task::Prompt(prompt) => {
                // The last response may have already filled the context, and
                // no batch follows this reply. Compact before the user's
                // message is recorded, so the edit cannot delete it: a
                // chat-only session then compacts just like one that calls
                // tools. The resume prompt would only ask for what the user
                // is already asking, so the turn goes on without it.
                self.auto_compact(false)?;
                self.record(Message::text(Role::User, prompt.clone()), None)?;
                self.steps()
            }
            Task::Compact(text) => {
                let prompt = text.clone().unwrap_or_else(|| self.compact_prompt.clone());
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
            self.calls += calls.len() as u64;
            self.record(response.message, response.usage)?;
            if calls.is_empty() {
                // The turn would end; a queued prompt keeps it going.
                if self.deliver()? {
                    continue;
                }
                return Ok(Outcome::Completed);
            }
            if self.batch(&calls, &response.replaced)? {
                return Ok(Outcome::ApprovalRequired);
            }
            // The batch answered every call, so the results end a completed
            // exchange; the resume prompt then goes on with the turn.
            self.auto_compact(true)?;
        }
    }
    /// Record the prompts the user sent while the turn ran, in the order they
    /// were sent, so the next request carries them. False when none waited.
    /// A compaction takes none: its edit would delete them again.
    fn deliver(&mut self) -> Result<bool> {
        if self.compacting {
            return Ok(false);
        }
        let Some(queue) = self.sink.queued else {
            return Ok(false);
        };
        let mut delivered = false;
        // A prompt leaves the queue once it is recorded, so a failure to
        // record gives it back to the prompt instead of losing it.
        while let Some(text) = queue.first() {
            self.record(Message::text(Role::User, text), None)?;
            queue.pop();
            delivered = true;
            let message = self.session.history.messages.last().unwrap().clone();
            (self.sink.emit)(Event::User { message })?;
        }
        Ok(delivered)
    }

    /// Append the message to the session, then report it.
    fn record(&mut self, message: Message, usage: Option<Usage>) -> Result<()> {
        self.session.append(Record::Message { message, usage })?;
        let message = self.session.history.messages.last().unwrap().clone();
        if message.role == Role::Assistant {
            self.replies += 1;
            self.usage.add(usage);
        }
        self.debug(&debug_line(&message, usage));
        match message.role {
            Role::Assistant => (self.sink.emit)(Event::Assistant { message, usage }),
            Role::Tool => (self.sink.emit)(Event::Tool { message }),
            _ => Ok(()),
        }
    }
    fn emit(&mut self, event: Event) -> Result<()> {
        self.debug(&event);
        (self.sink.emit)(event)
    }
    /// Every line says which turn and which of its replies it belongs to, so
    /// a reader groups rounds without rescanning: `reply` counts the turn's
    /// replies so far, and the line of a reply and of the calls it asked for
    /// carry the same number.
    fn debug(&mut self, value: &impl Serialize) {
        let clock = self.client.clock();
        let at = clock.wall_ms();
        let (turn, reply) = (self.turn, self.replies);
        let ms = clock.since(self.started).as_millis() as u64;
        self.session
            .debug(&json!({"at_ms":at,"turn":turn,"reply":reply,"turn_ms":ms,"event":value}));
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
    /// Record the end of the turn: the `done` event, and its totals with it.
    fn end(&mut self, outcome: Option<Outcome>, failure: Failure) {
        let totals = Totals {
            replies: self.replies,
            calls: self.calls,
            prompt_tokens: self.usage.prompt,
            completion_tokens: self.usage.completion,
            reasoning_tokens: self.usage.reasoning,
            cost_usd: self.usage.provider_cost(),
            ms: self.client.clock().since(self.started).as_millis() as u64,
        };
        self.debug(&Event::Done {
            outcome,
            failure,
            totals: Some(totals),
        });
    }
}

/// Debug-log form of a recorded message: sizes, statuses, and what a command
/// did, never content. A tool line carries the whole result, so a reader need
/// not join the conversation log to see exit codes and timings.
fn debug_line(message: &Message, usage: Option<Usage>) -> serde_json::Value {
    let text = message.content.as_ref().map_or(0, String::len);
    match message.role {
        Role::Tool => {
            let result = message.result.as_ref();
            json!({"type":"tool",
                "tool_call_id":message.tool_call_id,
                "status":result.map(|r| r.status),
                "exit_code":result.and_then(|r| r.exit_code),
                "signal":result.and_then(|r| r.signal),
                "output_bytes":result.map_or(0, |r| r.output_bytes),
                "elapsed_ms":result.and_then(|r| r.elapsed_ms),
                "artifact":result.and_then(|r| r.artifact.as_deref()),
                "error":result.and_then(|r| r.error.as_deref()),
                "files":message.files.len(),
                "file_bytes":message.files.iter().map(|f| f.bytes).sum::<usize>()})
        }
        role => json!({"type":"message","role":role,"bytes":text,
            "reasoning_bytes":message.reasoning.as_ref().map_or(0, String::len),
            "tool_calls":message.tool_calls.len(),"usage":usage}),
    }
}
