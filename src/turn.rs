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
    policy::Approval,
    queue::Queue,
    session::{Header, Record, Session, Settings},
};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};
pub(crate) use tools::environment;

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
    /// A compaction prompt was sent; the reply that follows is its summary.
    Compacting,
    /// The end of a compaction: the messages it removed, or why it failed and
    /// changed nothing.
    Compacted {
        removed: usize,
        #[serde(flatten)]
        failure: Failure,
    },
    #[serde(untagged)]
    Record(Record),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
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
    let ms = || clock.since(started).as_millis() as u64;
    let mut turn = match Turn::open(cfg, task, path, sink, flag, clock) {
        Ok(turn) => turn,
        Err(error) => {
            let result = Err(error);
            let _ = (sink.emit)(Event::Record(Record::done(&result, ms())));
            return result;
        }
    };
    let result = turn.start(task, name).map_err(|error| turn.files(error));
    let done = Record::done(&result, ms());
    // A turn that began ends in the log; else it is only reported.
    if turn.session.history.open {
        let _ = turn.session.append(done.clone());
    }
    let _ = turn.emit(Event::Record(done));
    result
}

/// The same identity is used for read-only UI history and turn execution.
pub fn header(cfg: &Config) -> Result<Header> {
    if let Some(header) = &cfg.continues {
        let (cwd, created_ms) = (cfg.cwd.clone(), 0);
        return Ok(Header {
            cwd,
            created_ms,
            ..header.clone()
        });
    }
    let instructions = prompt(cfg, "instructions", DEFAULT_INSTRUCTIONS)?;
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
            Some(_) => error.field("shell").path(&cfg.path),
            None => error,
        });
    }
    Ok(Header {
        endpoint: cfg.profile.endpoint.clone(),
        model: cfg.profile.model.clone(),
        wire: cfg.profile.wire,
        cwd: cfg.cwd.clone(),
        shell,
        instructions,
        created_ms: 0,
    })
}

/// The configuration that continues the session at `session`, or `None` when
/// there is none yet. It takes `profile`, else the profile the session used
/// last, and that profile's key, rules, and limits; the session keeps its
/// model, wire, shell, and instructions, and its effort when the profile still
/// offers it. The key belongs to its endpoint, so the endpoint must be the
/// session's. When the file no longer has the last profile, `strict` fails
/// (`UnknownProfile`), as a script needs; else the UI's fallback picks one.
pub fn resume(
    config: &Path,
    session: &Path,
    profile: Option<&str>,
    strict: bool,
) -> Result<Option<Config>> {
    let (header, settings) = match crate::session::recorded(session) {
        Err(error) if error.name() == "FileNotFound" => return Ok(None),
        recorded => recorded?,
    };
    let last = settings.as_ref().map(|settings| settings.profile.as_str());
    let mut cfg = if strict {
        Config::load(config, profile.or(last))?
    } else {
        let profiles = Config::file(config)?.profiles;
        let profile = profile.or(last.filter(|name| profiles.contains_key(*name)));
        Config::start(config, profile, None)?
    };
    if cfg.profile.endpoint != header.endpoint {
        let error = Error::new("SessionConfigMismatch").field("endpoint");
        return Err(error.path(config));
    }
    if let Some(effort) = settings.and_then(|settings| settings.effort)
        && cfg.efforts().contains(&effort)
    {
        cfg.set_effort(effort)?;
    }
    (cfg.profile.model, cfg.profile.wire) = (header.model.clone(), header.wire);
    cfg.continues = Some(header);
    Ok(Some(cfg))
}

/// The prompts used when no snippet has their name.
const DEFAULT_INSTRUCTIONS: &str = include_str!("prompts/instructions.md");
const DEFAULT_COMPACT: &str = include_str!("prompts/compact.md");
const DEFAULT_RESUME: &str = include_str!("prompts/resume.md");
/// The first snippet file called `name`, else `default`. One that is
/// executable runs only on the user's Tab, so here it fails.
fn prompt(cfg: &Config, name: &str, default: &str) -> Result<String> {
    let entries = cfg.file.snippets.iter().flatten();
    let mut paths = entries.map(|entry| match entry.is_dir() {
        true => entry.join(name),
        false => entry.clone(),
    });
    let Some(path) = paths.find(|path| path.is_file() && path.ends_with(name)) else {
        return Ok(default.into());
    };
    if file::executable(&path) {
        return Err(Error::new("ExecutableSnippet").path(&path));
    }
    Ok(String::from_utf8(file::read(&path, PROMPT_LIMIT)?).unwrap_or_default())
}

/// The key `command` prints, run in the session's shell and directory with
/// the configured command time limit.
fn api_key(
    cfg: &Config,
    command: &str,
    shell: &Path,
    flag: &Flag,
    clock: &Clock,
) -> Result<String> {
    let timeout = std::time::Duration::from_secs(cfg.file.command_timeout_s.0.into());
    auth::command_key(command, (shell, &cfg.cwd), timeout, flag, clock)
}

struct Turn<'a, 'b> {
    cfg: &'a Config,
    client: Client,
    session: Session,
    path: PathBuf,
    shell: PathBuf,
    environment: Vec<(OsString, OsString)>,
    key: Option<String>,
    compact_prompt: String,
    resume_prompt: String,
    /// A compaction is running: its own requests never start another.
    compacting: bool,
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
        let mut header = header(cfg)?;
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
            .map(|command| api_key(cfg, command, &header.shell, flag, clock))
            .transpose()?;
        let compact_prompt = prompt(cfg, "compact", DEFAULT_COMPACT)?;
        let resume_prompt = prompt(cfg, "resume", DEFAULT_RESUME)?;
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
            header.created_ms = clock.wall_ms();
            session.start(header)?;
        } else {
            session.load(&header, flag)?;
        }
        cancel::check(flag)?;
        Ok(Turn {
            cfg,
            client,
            session,
            environment: environment(std::env::vars_os(), (&path, &cfg.path), key.as_deref()),
            path,
            shell,
            key,
            compact_prompt,
            resume_prompt,
            compacting: false,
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
        let history = &self.session.history;
        let name = name.map(str::to_owned);
        let settings = Settings {
            name: name.or_else(|| history.settings.as_ref()?.name.clone()),
            cwd: self.cfg.cwd.clone(),
            profile: self.cfg.name.clone(),
            effort: self.cfg.effort,
        };
        let (turn, at_ms) = (history.turns + 1, self.client.clock().wall_ms());
        self.log(Record::Started {
            turn,
            at_ms,
            settings,
        })?;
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
            self.record(response.message)?;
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
