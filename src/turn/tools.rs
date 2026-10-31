//! The tool calls of one reply: decode the batch, then decide, record, and run
//! or skip each call in order.
use super::{AgentCall, Event, McpCall, Request, Turn};
use crate::{
    cancel::{self, Flag},
    error::{Error, Result},
    executor::{self, Input, Run, ShellCall, Variables},
    file::Open,
    mcp::{self, Failure, Launch},
    media::{self, Media, Store},
    policy,
};
use lh_core::conversation::{
    AgentAction, AgentArguments, CAPTURE_FAILED, Call, Message, OUTPUT_LIMIT, SERVER_FAILED, Skip,
    Status, Tool, ToolResult,
};
use lh_core::{
    policy::Action, policy::Approval, policy::Rules, policy::Verdict, record::McpRecord,
    record::PolicyRecord, record::Record,
};
use lh_core::{record::WHY_LIMIT, text};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    io::Write,
    os::unix::process::ExitStatusExt,
    process::ExitStatus,
    sync::Arc,
    time::{Duration, Instant},
};

/// A call checked against the tools offered.
enum Checked {
    /// A shell call and the saved output it reads, if any.
    Shell(ShellCall, Option<String>),
    Mcp(McpCall),
    /// An `agent` call's ID and arguments: what it does depends on the
    /// children, which earlier calls of the batch may start.
    Agent(String, AgentArguments),
}

impl Turn<'_, '_> {
    /// Returns true when an `ask` call without an approver ended the turn.
    /// A call that cannot run gets an `invalid` result that says why. After
    /// the first call that stops the batch, the rest are recorded as not
    /// executed.
    pub(super) fn batch(&mut self, calls: &[Call], replaced: &[(String, String)]) -> Result<bool> {
        // Check the entire immutable batch before consulting policy or spawning anything.
        let checked: Vec<_> = (calls.iter())
            .map(|call| {
                let why = replaced.iter().find(|(id, _)| *id == call.id);
                match why {
                    Some((_, why)) => Err(why.clone()),
                    None => self.prepare(call),
                }
            })
            .collect();
        let mut halt = None;
        for (call, checked) in calls.iter().zip(&checked) {
            let stop = match checked {
                Ok(checked) => self.call(checked, halt.is_none())?,
                Err(why) => self.invalid(call.id.clone(), why)?,
            };
            halt = halt.or(stop);
        }
        match halt {
            None => Ok(false),
            Some(error) if error.name() == Error::APPROVAL_REQUIRED => Ok(true),
            Some(error) => Err(error),
        }
    }
    /// The call to run, or why it cannot run.
    fn prepare(&self, call: &Call) -> std::result::Result<Checked, String> {
        let cfg = self.cfg;
        // What the model was offered is in the frame.
        let frame = self.session.history.frame.as_ref();
        let offered = |name| frame.and_then(|frame| frame.tool(name));
        let view = offered("shell")
            .is_some_and(|shell| shell["parameters"]["properties"].get("view").is_some());
        let timeout = |timeout: Option<u32>| timeout.unwrap_or(cfg.file.command_timeout_s.0);
        let (mcp, agent) = (offered("mcp").is_some(), offered("agent").is_some());
        match call.tool(view, mcp, agent)? {
            Tool::Shell(args) => {
                let environment = &self.environment;
                // A leading dash would be an option of the environment's own,
                // unless its argv ends in `--`.
                if args.command.starts_with('-') && !environment.takes_dash() {
                    return Err("a command must not start with \"-\": the program \
                                that runs it would read it as an option"
                        .into());
                }
                let shell = ShellCall {
                    tool_call_id: call.id.clone(),
                    command: args.command,
                    environment: environment.clone(),
                    timeout: timeout(args.timeout),
                    input: None,
                    output: args.output,
                    view: args.view,
                };
                Ok(Checked::Shell(shell, args.input))
            }
            Tool::Mcp(args) => {
                let servers = cfg.profile.servers();
                let offered = servers.contains(&args.server.as_str());
                let server = (cfg.file.mcp_servers.get(args.server.as_str())).filter(|_| offered);
                let Some(server) = server else {
                    let names = match servers.as_slice() {
                        [] => "none is available now".into(),
                        names => format!("the servers are {}", names.join(", ")),
                    };
                    return Err(format!("unknown server {:?}; {names}", args.server));
                };
                // A tool the profile hides is one the server does not have,
                // and the server need not start to say so.
                if let Some(tool) =
                    (args.tool.as_deref()).filter(|t| !cfg.profile.shows(&args.server, t))
                {
                    return Err(no_tool(&args.server, tool));
                }
                Ok(Checked::Mcp(McpCall {
                    tool_call_id: call.id.clone(),
                    server: args.server,
                    program: server.command.program.clone(),
                    args: server.command.args.clone(),
                    env: server.env.iter().map(|name| name.to_string()).collect(),
                    tool: args.tool,
                    arguments: args.arguments,
                    timeout: timeout(args.timeout),
                    output: args.output,
                }))
            }
            Tool::Agent(args) => Ok(Checked::Agent(call.id.clone(), args)),
        }
    }
    /// Answer a call that cannot run with why.
    fn invalid(&mut self, id: String, why: &str) -> Result<Option<Error>> {
        let result = ToolResult::invalid(why);
        let text = result.headline();
        self.answer(Message::tool(id, result, text))
    }
    /// Decide, record, and run or skip one call. Returns why the batch
    /// stops.
    fn call(&mut self, checked: &Checked, live: bool) -> Result<Option<Error>> {
        // Checking an MCP tool takes from the call's time limit.
        let mut checking = Duration::ZERO;
        let request = match checked {
            Checked::Shell(call, input) => {
                let mut call = call.clone();
                // Earlier calls of the batch may have saved the output it reads.
                if let Some(name) = input.as_deref().filter(|_| live) {
                    match self.input(name) {
                        Ok(input) => call.input = Some(input),
                        Err(why) => return self.invalid(call.tool_call_id, &why),
                    }
                }
                Request::Shell(call)
            }
            Checked::Mcp(call) => {
                let clock = self.client.clock().clone();
                let started = clock.now();
                // Asking about a tool the server does not have helps no one.
                if let Some(why) = self.unknown(call).filter(|_| live) {
                    return self.invalid(call.tool_call_id.clone(), &why);
                }
                checking = clock.since(started);
                Request::Mcp(call.clone())
            }
            Checked::Agent(id, args) => match self.agent_call(id, args, live) {
                Ok(call) => Request::Agent(call),
                Err(why) => return self.invalid(id.clone(), &why),
            },
        };
        let request = &request;
        let Decided {
            decision,
            rule,
            approval,
            why,
            reason,
            mut stop,
        } = match live {
            true => self.decide(request),
            false => Decided::default(),
        };
        let skip = lh_core::policy::skip_reason(decision, approval)?;
        let (command, mcp, agent) = match request {
            Request::Shell(call) => (Some(call.command.clone()), None, None),
            Request::Mcp(call) => {
                let mcp = McpRecord {
                    server: call.server.clone(),
                    tool: call.tool.clone(),
                    arguments: call.arguments.clone(),
                };
                (None, Some(mcp), None)
            }
            Request::Agent(call) => (None, None, call.profile().map(str::to_owned)),
        };
        let record = Record::Policy(PolicyRecord {
            tool_call_id: request.tool_call_id().into(),
            command,
            mcp,
            agent,
            decision,
            rule,
            why,
            approval,
        });
        // Persist the exact per-call decision before any process can start.
        self.session.append(record.clone())?;
        let shown = self.emit(Event::Record(record));
        let id = request.tool_call_id().to_owned();
        let message = match skip {
            Some(Skip::ApprovalRequired) => {
                stop = Some(shown.err().unwrap_or(Error::new(Error::APPROVAL_REQUIRED)));
                skipped(id, Skip::ApprovalRequired, None)
            }
            Some(skip) => {
                stop = stop.or(shown.err());
                // A program's reason for a deny goes to the user and the model.
                skipped(id, skip, reason)
            }
            None => {
                // Every decision before this effect is durable before it runs.
                if let Err(error) = self.session.sync_decisions() {
                    self.fault(&error);
                    return Err(error);
                }

                let (message, error) = match request {
                    Request::Shell(call) => self.execute(call),
                    Request::Mcp(call) => self.serve(call, checking),
                    Request::Agent(call) => self.agent(call),
                };
                stop = error.or(stop).or(shown.err());
                message
            }
        };
        let answer = self.answer(message)?;
        Ok(stop.or(answer))
    }
    /// Record a call's result. Returns why the batch stops.
    fn answer(&mut self, message: Message) -> Result<Option<Error>> {
        match self.record(message) {
            Ok(()) => Ok(None),
            // Losing the UI must stop execution, but still reconcile the rest
            // of the immutable batch as not executed in the private log.
            Err(error) if !self.session.journal.failed => Ok(Some(error)),
            Err(error) => Err(error),
        }
    }
    /// The saved output or attached file `name` refers to, opened; or why
    /// there is none.
    pub(super) fn input(&self, name: &str) -> std::result::Result<Input, String> {
        let history = &self.session.history;
        let file = (history.input(name)).ok_or_else(|| format!("no output is named \"{name}\""))?;
        let unreadable =
            |error: Error| format!("input \"{name}\" cannot be read: {}", error.name());
        let file = (self.session.journal.dir)
            .file(&file, Open::Read)
            .map_err(unreadable)?;
        let bytes = (file.metadata())
            .map_err(|error| unreadable(Error::from(error)))?
            .len();
        Ok(Input {
            name: name.into(),
            bytes,
            file: Arc::new(file),
        })
    }
    /// Policy, then the approver for `ask`. Listing and describing MCP
    /// tools are never gated; a call is checked as `SERVER TOOL`. A message
    /// to a child is checked as its profile's name; waiting and stopping
    /// are never gated.
    fn decide(&mut self, request: &Request) -> Decided {
        let flag = self.flag;
        let stopped = |error| Decided {
            stop: Some(error),
            ..Decided::default()
        };
        if let Err(error) = cancel::check(flag) {
            return stopped(error);
        }
        // `--auto` allows every call: no rule, no program, no approval. The
        // record says so by naming no rule.
        if self.cfg.auto {
            return Decided {
                decision: Some(Action::Allow),
                ..Decided::default()
            };
        }
        let policy = &self.cfg.file.policy;
        let (tool, text, rules) = match request {
            // Stdin is part of what runs: a rule sees it as a redirect, which
            // the safe class excludes, so the call asks.
            Request::Shell(call) => match &call.input {
                Some(input) => {
                    let text = format!("{} < {:?}", call.command, input.name);
                    ("shell", text, &policy.shell)
                }
                None => ("shell", call.command.clone(), &policy.shell),
            },
            Request::Mcp(McpCall {
                server,
                tool: Some(tool),
                arguments: Some(_),
                ..
            }) => ("mcp", format!("{server} {tool}"), &policy.mcp),
            Request::Agent(AgentCall {
                action: AgentAction::Send { profile, .. },
                ..
            }) => ("agent", profile.clone().unwrap_or_default(), &policy.agent),
            Request::Mcp(_) | Request::Agent(_) => {
                return Decided {
                    decision: Some(Action::Allow),
                    ..Decided::default()
                };
            }
        };
        let decided = rules.decide(&text);
        let rule = decided.map(|(number, _)| number as u32);
        let mut why = lh_core::policy::describe(tool, decided);
        let (decision, reason) = match Rules::verdict(decided) {
            Verdict::Action(action) => (*action, None),
            Verdict::Program(program) => {
                let mut input = json!({"tool": tool, "text": text, "profile": self.cfg.name});
                match request {
                    Request::Mcp(call) => {
                        let arguments = call.arguments.clone().unwrap_or_default();
                        input["arguments"] = Value::Object(arguments);
                    }
                    Request::Shell(ShellCall {
                        input: Some(stdin), ..
                    }) => input["input"] = json!(stdin.name),
                    _ => {}
                }
                let variables = self.variables();
                let place = (&self.session.journal.dir, variables.as_slice());
                match policy::consult(program, &input, place, flag, self.client.clock()) {
                    Ok(ruling) => (ruling.action, ruling.why),
                    Err(error) => return stopped(error),
                }
            }
        };
        // What the program said goes with the rule; its reason for a deny
        // is the result's.
        if let (Action::Ask, Some(reason)) = (decision, &reason) {
            why = format!("{why}; {reason}");
        }
        let decided = Decided {
            decision: Some(decision),
            rule,
            approval: None,
            why: Some(text::prefix(&why, WHY_LIMIT).into()),
            reason: reason.filter(|_| decision == Action::Deny),
            stop: None,
        };
        let approve = self.sink.approve.as_mut();
        let Some(approve) = approve.filter(|_| decision == Action::Ask) else {
            return decided;
        };
        let (approval, stop) = match approve(request, &why)
            .and_then(|c| cancel::check(flag).map(|()| c))
        {
            Ok(Approval::Cancelled) => (Approval::Cancelled, Some(Error::new(Error::CANCELLED))),
            Ok(choice) => (choice, None),
            Err(error) => (Approval::Cancelled, Some(error)),
        };
        Decided {
            approval: Some(approval),
            stop,
            ..decided
        }
    }
    /// How server `call.server` starts: in the commands' directory, with the
    /// commands' environment, less lh's own variables, plus the ones it
    /// names.
    fn launch<'c>(&'c self, call: &'c McpCall) -> Launch<'c> {
        Launch {
            program: &call.program,
            args: &call.args,
            environment: scrub(&self.cfg.variables, &call.env, self.key.as_deref()),
            directory: self.cfg.variables.directory(),
            logs: Some(&self.session.journal.dir),
        }
    }
    /// The tools of `call`'s server that the profile shows: as listed
    /// before, unless `fresh`.
    fn tools(
        &self,
        call: &McpCall,
        fresh: bool,
        until: (Instant, &Flag),
    ) -> std::result::Result<Vec<mcp::Tool>, Failure> {
        let (server, launch) = (&call.server, self.launch(call));
        let mut tools = self.sink.servers.tools(server, &launch, fresh, until)?;
        tools.retain(|tool| self.cfg.profile.shows(server, &tool.name));
        Ok(tools)
    }
    /// Why `call` names a tool its server does not list, if it does; a
    /// server that cannot list its tools says why. Cancelled, it says
    /// nothing: the policy step stops the batch.
    fn unknown(&self, call: &McpCall) -> Option<String> {
        let tool = call.tool.as_deref()?;
        let clock = self.client.clock();
        let deadline = clock.now() + Duration::from_secs(call.timeout.into());
        let server = &call.server;
        match self.tools(call, false, (deadline, self.flag)) {
            Ok(tools) if tools.iter().any(|t| t.name == tool) => None,
            Ok(_) => Some(no_tool(server, tool)),
            Err(Failure::Cancelled) => None,
            Err(Failure::Timeout) => Some(format!(
                "server {server:?} did not list its tools within {}s",
                call.timeout
            )),
            Err(Failure::Failed(why)) => {
                Some(format!("server {server:?} could not list its tools: {why}"))
            }
        }
    }
    /// Run one `mcp` call: list, describe, or call, in what is left of its
    /// time limit after `checking` its tool. What it gives is saved and read
    /// like a command's output; a tool's error reads like exit 1. Returns
    /// why the batch stops.
    fn serve(&mut self, call: &McpCall, checking: Duration) -> (Message, Option<Error>) {
        let id = call.tool_call_id.clone();
        let number = self.session.history.tool_index;
        let artifact = lh_core::conversation::artifact(number);
        let clock = self.client.clock().clone();
        let started = clock.now();
        let limit = Duration::from_secs(call.timeout.into());
        let deadline = started + limit.saturating_sub(checking);
        let until = (deadline, self.flag);
        let file = cancel::check(self.flag)
            .and_then(|()| self.session.journal.dir.file(&artifact, Open::New));
        // Its policy record expects it to run: a cancel from here on fails it.
        let mut file = match file {
            Ok(file) => file,
            Err(error) => return self.failed(id, error),
        };
        let server = &call.server;
        let given = match (&call.tool, &call.arguments) {
            (None, _) => (self.tools(call, true, until)).map(|tools| (mcp::listing(&tools), false)),
            (Some(tool), None) => self.tools(call, false, until).map(|tools| {
                match tools.iter().find(|t| t.name == *tool) {
                    Some(tool) => (mcp::describe(tool), false),
                    None => (
                        format!("server {server:?} no longer lists tool {tool:?}\n"),
                        true,
                    ),
                }
            }),
            (Some(tool), Some(arguments)) => {
                let launch = self.launch(call);
                (self
                    .sink
                    .servers
                    .call(server, &launch, (tool, arguments), until))
                .map(|result| mcp::content(&result))
            }
        };
        let bytes = match &given {
            Ok((text, _)) => text.as_bytes(),
            Err(_) => b"",
        };
        let kept = &bytes[..bytes.len().min(OUTPUT_LIMIT)];
        // Lost output stops the batch, as it does for a command.
        if file.write_all(kept).is_err() {
            return self.failed(id, Error::new(CAPTURE_FAILED));
        }
        let exit = |code: i32| Some(ExitStatus::from_raw(code << 8));
        let (ended, note) = match &given {
            Ok((_, false)) => ((Status::Exited, None, exit(0)), None),
            Ok((_, true)) => ((Status::Exited, None, exit(1)), None),
            Err(Failure::Timeout) => ((Status::Timeout, None, None), None),
            Err(Failure::Cancelled) => ((Status::Cancelled, None, None), None),
            Err(Failure::Failed(why)) => (
                (Status::Failed, Some(SERVER_FAILED), None),
                Some(format!("server {server:?}: {why}")),
            ),
        };
        let keep = self.cfg.profile.command_output_bytes.0 as usize;
        let mut run = Run::of(ended, bytes, (OUTPUT_LIMIT, keep));
        run.elapsed_ms = (clock.since(started) + checking).as_millis() as u64;
        let (result, text) = run.report(
            (call.output.as_deref(), call.timeout),
            number,
            note.as_deref(),
        );
        let stop = result.stop();
        (Message::tool(id, result, text), stop)
    }
    /// A harness error as a `failed` result, with the artifact if the file
    /// was made.
    pub(super) fn failed(&self, id: String, error: Error) -> (Message, Option<Error>) {
        let result = ToolResult {
            artifact: self.claim_artifact(),
            error: Some(error.name().into()),
            ..ToolResult::new(Status::Failed)
        };
        let text = result.headline();
        (Message::tool(id, result, text), Some(error))
    }
    /// Run one call. A harness error becomes a `failed` result, with the
    /// artifact if the file was made. Returns why the batch stops.
    fn execute(&mut self, call: &ShellCall) -> (Message, Option<Error>) {
        let id = call.tool_call_id.clone();
        let artifact = lh_core::conversation::artifact(self.session.history.tool_index);
        let variables = (&self.variables()[..], self.cfg.variables.directory());
        let (dir, flag) = (&self.session.journal.dir, self.flag);
        let clock = self.client.clock();
        let mut stdout = Vec::new();
        let run = cancel::check(flag)
            .and_then(|()| dir.file(&artifact, Open::New))
            .and_then(|mut file| {
                let keep = self.cfg.profile.command_output_bytes.0 as usize;
                let bounds = (OUTPUT_LIMIT, keep);
                executor::execute(call, variables, &mut file, &mut stdout, bounds, flag, clock)
            })
            .and_then(|run| match call.view {
                true => self.attach(&run, &stdout).map(|file| (run, Some(file))),
                false => Ok((run, None)),
            });
        match run {
            Ok((run, file)) => {
                let note = file.as_ref().map(|file| match file {
                    Ok(media) => format!("attached: {}", media.label()),
                    Err(why) => format!("no file attached: {why}{}", start(&stdout)),
                });
                let number = self.session.history.tool_index;
                let (mut result, text) = run.report(
                    (call.output.as_deref(), call.timeout),
                    number,
                    note.as_deref(),
                );
                // A command that succeeded keeps why it gave no file.
                if result.status == Status::Exited && result.exit_code == Some(0) {
                    result.error = file.as_ref().and_then(|f| f.as_ref().err()).cloned();
                }
                let error = result.stop();
                let mut message = Message::tool(id, result, text);
                message.files.extend(file.and_then(std::result::Result::ok));
                (message, error)
            }
            // Its policy record expects it to run: a cancel before the spawn
            // fails it.
            Err(error) => self.failed(id, error),
        }
    }
    /// The file a view call wrote to stdout, stored before its record; or
    /// why there is none.
    fn attach(&self, run: &Run, stdout: &[u8]) -> Result<std::result::Result<Media, String>> {
        let why = match (run.status, run.exit.and_then(|e| e.code())) {
            (Status::Exited, Some(0)) if stdout.is_empty() => "stdout was empty".into(),
            (Status::Exited, Some(0)) => {
                match media::detect(stdout, &self.cfg.profile.media, "stdout") {
                    Ok(media) => {
                        media.store(&self.session.journal.dir, stdout)?;
                        return Ok(Ok(media));
                    }
                    Err(why) => why,
                }
            }
            (Status::Exited, _) => "the command failed".into(),
            (Status::Timeout, _) => "the command timed out".into(),
            _ => "the command stopped".into(),
        };
        Ok(Err(why))
    }
    /// What commands run with: the submitting environment, scrubbed now, so a key
    /// a child fetched since is gone too.
    fn variables(&self) -> Vec<(OsString, OsString)> {
        scrub(&self.cfg.variables, &[], self.key.as_deref())
    }
    /// The next artifact's name if its file exists.
    pub(super) fn claim_artifact(&self) -> Option<String> {
        let artifact = lh_core::conversation::artifact(self.session.history.tool_index);
        self.session.journal.dir.file(&artifact, Open::Read).ok()?;
        Some(artifact)
    }
}

/// How a refused file starts, so the model sees what went wrong.
fn start(stdout: &[u8]) -> String {
    match stdout.len() {
        0 => String::new(),
        _ => format!(
            "; it starts \"{}\"",
            stdout[..stdout.len().min(128)].escape_ascii()
        ),
    }
}

/// Why a call names a tool that `server` does not have, or that the profile
/// hides: the same words, so a hidden tool's name is never confirmed.
fn no_tool(server: &str, tool: &str) -> String {
    format!("server {server:?} has no tool {tool:?}; list them with {{\"server\":{server:?}}}")
}

/// What policy and the user decided about one call: the action, the rule's
/// number, the approval, a program's reason for a deny, and why the batch
/// stops.
#[derive(Default)]
struct Decided {
    decision: Option<Action>,
    rule: Option<u32>,
    approval: Option<Approval>,
    /// Which rule decided, for the record.
    why: Option<String>,
    /// A program's reason for a deny, for the result.
    reason: Option<String>,
    stop: Option<Error>,
}
/// A call that did not run, for `reason`: what the model reads says why, and
/// what to do. A deny may say why.
fn skipped(id: String, reason: Skip, why: Option<String>) -> Message {
    let result = ToolResult {
        error: why,
        ..ToolResult::skipped(reason)
    };
    let mut text = result.headline();
    let next = match reason {
        Skip::Denied => {
            "the user's policy forbids this command: do not work around it; \
                           tell the user if the task needs it"
        }
        Skip::Declined => "do not run it another way without asking the user",
        Skip::NotRun => "the turn stopped before this call ran",
        _ => "",
    };
    if !next.is_empty() {
        text = text + "\n" + next;
    }
    Message::tool(id, result, text)
}

/// Variables a model-run command never sees: shell startup files the harness
/// already accounts for by hand, credential-agent sockets and stores, and the
/// variable a command would inherit to reach a provider or a secret.
const STRIPPED: &[&str] = &[
    "BASH_ENV",
    "ENV",
    "LH_CONFIG",
    "LH_SESSION_DIR",
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "GPG_AGENT_INFO",
    "KRB5CCNAME",
    "KRB5_CONFIG",
    "NETRC",
    "GNUPGHOME",
];

/// `vars` without the variables a tool never sees, except those named in
/// `pass`, and without any whose value is `key` or a key fetched with this
/// environment context, named or not. A command gets this with nothing passed:
/// no `*_API_KEY`, proxy, credential agent, or shell startup file.
/// Only these names go: a command can still read the user's files. An MCP
/// server's environment is this, with its own `env` as `pass`.
pub(crate) fn scrub(
    vars: &Variables,
    pass: &[String],
    key: Option<&str>,
) -> Vec<(OsString, OsString)> {
    let strip = |name: &str| {
        let upper = name.to_ascii_uppercase();
        let stripped = upper.ends_with("_API_KEY")
            || upper.ends_with("_PROXY")
            || (STRIPPED.iter()).any(|stripped| upper == *stripped);
        stripped && !pass.iter().any(|passed| passed == name)
    };
    (vars.iter())
        .filter(|(name, value)| {
            !name.to_str().is_some_and(strip)
                && key.is_none_or(|key| value != key)
                && !vars.fetched(value)
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The variables a command gets when the harness holds `name=value`.
    fn with_var(name: &str, value: &str, key: Option<&str>) -> Vec<(OsString, OsString)> {
        let vars = Variables::new(vec![
            ("PATH".into(), "/bin".into()),
            (name.into(), value.into()),
        ]);
        scrub(&vars, &[], key)
    }

    fn has(variables: &[(OsString, OsString)], name: &str) -> bool {
        (variables.iter()).any(|(key, _)| key == name)
    }

    /// The shipped MCP fixture, run only by this test's absolute launcher.
    #[test]
    fn environment_server() {
        lh_testkit::mcp_server();
    }

    #[test]
    fn shell_policy_and_reused_mcp_servers_use_each_submitting_environment() {
        use crate::{
            clock::Clock,
            config::Config,
            mcp::Servers,
            turn::{Sink, Task},
        };
        use lh_testkit::{config, mcp_command, tempdir, write};
        use std::path::Path;

        if !Path::new("/bin/sh").is_file() {
            eprintln!("skipping: /bin/sh is not available");
            return;
        }
        let tmp = tempdir();
        let clock = Clock::test(None);
        let servers = Servers::new(clock.clone());
        let received = tmp.path().join("received");
        let command = mcp_command(
            "turn::tools::tests::environment_server",
            &received,
            &tmp.path().join("clock"),
            "2025-06-18",
        );
        for view in ["a", "b"] {
            let policy = format!(
                r#"[ "$PATH" = /{view}/bin ] &&
                [ "$VIRTUAL_ENV" = /{view}/venv ] &&
                [ -z "${{SSH_AUTH_SOCK+x}}${{OPENAI_API_KEY+x}}${{LH_TEST_TOKEN+x}}${{http_proxy+x}}" ]"#
            );
            let path = tmp.path().join("config.json");
            write(
                &path,
                config(json!({
                    "endpoint": "http://127.0.0.1:1/model", "model": "fixture",
                    "api_key_command": "printf '%s' \"$LH_TEST_TOKEN\"",
                    "environment": ["/bin/sh", "-c"], "proxy_env": false,
                    "policy": {"shell": ["/bin/sh", "-c", policy]},
                    "mcp": ["fake"],
                    "mcp_servers": {"fake": {"command": command,
                        "env": ["SSH_AUTH_SOCK", "LINEAR_API_KEY", "LH_TEST_TOKEN"]}}
                })),
            );
            let mut cfg = Config::load(&path, None).unwrap();
            cfg.variables = Arc::new(Variables::new(vec![
                ("HOME".into(), tmp.path().into()),
                ("XDG_CONFIG_HOME".into(), tmp.path().into()),
                ("XDG_STATE_HOME".into(), tmp.path().into()),
                ("XDG_CACHE_HOME".into(), tmp.path().into()),
                ("PATH".into(), format!("/{view}/bin").into()),
                ("VIRTUAL_ENV".into(), format!("/{view}/venv").into()),
                ("SSH_AUTH_SOCK".into(), format!("/{view}/agent").into()),
                (
                    "OPENAI_API_KEY".into(),
                    format!("synthetic-provider-{view}").into(),
                ),
                (
                    "LINEAR_API_KEY".into(),
                    format!("synthetic-server-{view}").into(),
                ),
                (
                    "LH_TEST_TOKEN".into(),
                    format!("synthetic-tools-key-{view}").into(),
                ),
                ("http_proxy".into(), "http://proxy.invalid:1".into()),
            ]));
            let host = crate::runtime::Host::new(Some(tmp.path()), clock.clone()).unwrap();
            let mut emit = |_| Ok(());
            let mut sink = Sink {
                faulted: false,
                warming: None,
                origin: None,
                spawn: host.spawn(),
                live: None,
                incarnation: None,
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
            let task = Task::Prompt("go".into());
            let session = tmp.path().join(format!("session-{view}"));
            let flag = Flag::new(false);
            let mut log = None;
            let mut turn =
                Turn::open(&cfg, &task, &session, &mut log, &mut sink, &flag, &clock).unwrap();
            let shell = ShellCall {
                tool_call_id: "shell".into(),
                command: "printf '%s|%s' \"$PATH\" \"$VIRTUAL_ENV\"".into(),
                environment: turn.environment.clone(),
                timeout: 60,
                input: None,
                output: None,
                view: false,
            };
            let decided = turn.decide(&Request::Shell(shell.clone()));
            assert_eq!(decided.decision, Some(Action::Allow), "view {view}");
            assert!(decided.stop.is_none());
            let (message, stop) = turn.execute(&shell);
            assert!(stop.is_none());
            let result = message.result.unwrap();
            assert_eq!(result.status, Status::Exited);
            assert_eq!(result.exit_code, Some(0));
            let text = message.content.unwrap();
            assert!(
                text.contains(&format!("/{view}/bin|/{view}/venv")),
                "{text}"
            );

            let call: Call = serde_json::from_value(json!({
                "id": "mcp", "type": "function", "function": {"name": "mcp",
                    "arguments": json!({"server":"fake", "tool":"env", "arguments":{}}).to_string()}
            }))
            .unwrap();
            let Checked::Mcp(call) = turn.prepare(&call).unwrap() else {
                unreachable!("an MCP call was prepared");
            };
            let launch = turn.launch(&call);
            let until = (clock.now() + Duration::from_secs(60), &flag);
            let result = servers
                .call("fake", &launch, ("env", &serde_json::Map::new()), until)
                .unwrap();
            let (text, failed) = mcp::content(&result);
            assert!(!failed);
            let environment: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(environment["PATH"], format!("/{view}/bin"));
            assert_eq!(environment["VIRTUAL_ENV"], format!("/{view}/venv"));
            assert_eq!(environment["SSH_AUTH_SOCK"], format!("/{view}/agent"));
            assert_eq!(
                environment["LINEAR_API_KEY"],
                format!("synthetic-server-{view}")
            );
            for stripped in ["OPENAI_API_KEY", "LH_TEST_TOKEN", "http_proxy"] {
                assert!(
                    environment.get(stripped).is_none(),
                    "{stripped}: {environment}"
                );
            }
        }
        let received = std::fs::read_to_string(received).unwrap();
        let initializations = received
            .lines()
            .filter(|line| serde_json::from_str::<Value>(line).unwrap()["method"] == "initialize")
            .count();
        assert_eq!(
            initializations, 2,
            "a changed launch environment restarts the MCP process"
        );
    }

    #[test]
    fn a_cancel_after_the_policy_record_fails_the_call_and_the_log_loads() {
        use crate::{
            clock::Clock,
            config::Config,
            mcp::Servers,
            turn::{self, Sink, Task},
        };
        use lh_testkit::{Peer, call, chat, config, records, response, tempdir, write};
        use serde_json::json;
        use std::sync::atomic::Ordering;
        let mcp = json!({"index": 0, "id": "mcp", "type": "function",
            "function": {"name": "mcp", "arguments": r#"{"server":"fake"}"#}});
        for calls in [json!([call(0, "shell", "true")]), json!([mcp])] {
            let tmp = tempdir();
            let peer = Peer::start(vec![response(&chat(Some(calls)))]);
            let path = tmp.path().join("config.json");
            let endpoint = format!("{}/model", peer.url);
            let file = json!({"endpoint": endpoint, "model": "fixture", "allow_http": true,
                "policy": {"shell": {"true": "allow"}}, "mcp": ["fake"],
                "mcp_servers": {"fake": {"command": ["/nonexistent/server"]}}});
            write(&path, config(file));
            let cfg = Config::load(&path, None).unwrap();
            // The user cancels as the call's policy record is shown, before
            // it runs.
            let flag = Flag::new(false);
            let mut emit = |event| {
                if let Event::Record(Record::Policy(_)) = event {
                    flag.store(true, Ordering::Relaxed);
                }
                Ok(())
            };
            let (clock, servers) = (Clock::test(None), Servers::new(Clock::test(None)));
            let host = crate::runtime::Host::new(Some(tmp.path()), clock.clone()).unwrap();
            let sink = &mut Sink {
                faulted: false,
                warming: None,
                origin: None,
                spawn: host.spawn(),
                live: None,
                incarnation: None,
                run: 0,
                emit: &mut emit,
                approve: None,

                queued: None,
                servers: &servers,
                sessions: Some(tmp.path()),
                seen: None,
                done_at: None,
                end: None,
            };
            let session = tmp.path().join("session");
            let task = Task::Prompt("go".into());
            let outcome = turn::run(&cfg, &task, &session, &mut None, None, sink, &flag, &clock);
            assert_eq!(outcome.err().map(|error| error.name()), Some("Cancelled"));
            crate::session::history(&session, &Flag::new(false)).unwrap();
            let log = records(&session.join("conversation.jsonl"));
            let result = log.iter().find_map(|r| r["message"]["result"].as_object());
            let result = result.unwrap();
            assert_eq!(
                (&result["status"], &result["error"]),
                (&json!("failed"), &json!("Cancelled"))
            );
        }
    }

    #[test]
    fn a_refused_file_shows_how_it_starts() {
        assert_eq!(start(b""), "");
        assert_eq!(start(b"usage: x\n"), r#"; it starts "usage: x\n""#);
        assert_eq!(start(b"\x89PNG\r\n"), r#"; it starts "\x89PNG\r\n""#);
        assert_eq!(
            start(&[b'x'; 200]),
            format!("; it starts \"{}\"", "x".repeat(128))
        );
    }

    #[test]
    fn the_shell_keeps_the_users_ordinary_variables_but_no_credential() {
        assert!(has(
            &with_var("LH_TEST_ORDINARY", "kept", None),
            "LH_TEST_ORDINARY"
        ));
        // Neither the config nor the session's directory is set.
        for name in ["LH_SESSION_DIR", "LH_CONFIG"] {
            let variables = with_var(name, "/tmp/hijack", None);
            assert!(
                !(variables.iter()).any(|(_, value)| value == "/tmp/hijack"),
                "{name} is not passed on"
            );
        }
        // Credential agents and stores, startup files a caller could point
        // at a command of its own, keys, and proxies, in any case.
        let others = ["OPENROUTER_API_KEY", "https_proxy", "HTTPS_PROXY"];
        for name in STRIPPED
            .iter()
            .chain(&others)
            .filter(|n| !n.starts_with("LH_"))
        {
            assert!(
                !has(&with_var(name, "x", None), name),
                "{name} must be stripped"
            );
        }
    }

    #[test]
    fn a_server_gets_the_scrub_without_lh_variables_plus_the_names_it_passes() {
        let vars = [
            ("PATH", "/bin"),
            ("OPENAI_API_KEY", "sk-synthetic"),
            ("LINEAR_API_KEY", "lin-synthetic"),
            ("SSH_AUTH_SOCK", "/tmp/agent"),
            ("KEY_HOLDER", "turn-key"),
            ("LH_SESSION_DIR", "/tmp/hijack"),
        ];
        let vars = Variables::new(vars.map(|(name, value)| (name.into(), value.into())).into());
        let pass = [
            "LINEAR_API_KEY",
            "SSH_AUTH_SOCK",
            "KEY_HOLDER",
            "linear_api_key",
        ];
        let pass = pass.map(String::from);
        let environment = scrub(&vars, &pass, Some("turn-key"));
        let names: Vec<_> = (environment.iter())
            .map(|(name, _)| name.to_str().unwrap())
            .collect();
        // A named variable passes, in its own case only; the turn's key never.
        assert_eq!(names, ["PATH", "LINEAR_API_KEY", "SSH_AUTH_SOCK"]);
        let vars = Variables::new(vec![("linear_api_key".into(), "x".into())]);
        assert!(scrub(&vars, &["LINEAR_API_KEY".into()], None).is_empty());
    }

    #[test]
    fn remembered_key_scrubbing_does_not_contaminate_an_equal_new_context() {
        let values = vec![
            ("PATH".into(), "/bin".into()),
            ("ORDINARY_HOLDER".into(), "synthetic-scoped-key".into()),
        ];
        let old = Variables::new(values.clone());
        old.remember("synthetic-scoped-key");
        let unrelated = Variables::new(values);
        assert!(old == unrelated);
        for pass in [vec![], vec!["ORDINARY_HOLDER".into()]] {
            assert!(!has(&scrub(&old, &pass, None), "ORDINARY_HOLDER"));
            assert!(has(&scrub(&unrelated, &pass, None), "ORDINARY_HOLDER"));
        }
    }

    #[test]
    fn the_turns_own_key_value_is_stripped_whatever_holds_it() {
        let stripped = with_var("LH_TEST_KEY_HOLDER", "secret-value", Some("secret-value"));
        assert!(
            !has(&stripped, "LH_TEST_KEY_HOLDER"),
            "the value of the turn's key never reaches a command"
        );
        // Another value under that name is left alone.
        let untouched = with_var("LH_TEST_KEY_HOLDER", "secret-value", Some("another-value"));
        assert!(has(&untouched, "LH_TEST_KEY_HOLDER"));
    }
}
