//! The tool calls of one reply: decode the batch, then decide, record, and run
//! or skip each call in order.
use super::{AgentCall, Event, McpCall, Request, Turn};
use crate::policy;
use lh_core::conversation::{
    AgentAction, AgentArguments, CAPTURE_FAILED, Call, Message, OUTPUT_LIMIT, SERVER_FAILED, Skip,
    Status, Tool, ToolResult,
};
use lh_core::{
    error::{Error, Result},
    media::Media,
};
use lh_core::{
    policy::Action, policy::Approval, policy::Rules, policy::Verdict, record::McpRecord,
    record::PolicyRecord, record::Record,
};
use lh_core::{record::WHY_LIMIT, text};
use lh_host::executor::scrub;
use lh_host::{
    cancel::{self, Flag},
    executor::{self, Input, Run, ShellCall},
    file::Open,
    mcp::{self, Failure, Launch},
    media::{self, Store},
};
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
    Shell(ShellCall),
    Mcp(McpCall),
    /// An `agent` call's ID and arguments: what it does depends on the
    /// children, which earlier calls of the batch may start.
    Agent(String, AgentArguments),
}

/// A call that is to run, checked again just before it does.
enum Ready<'c> {
    /// A shell call and its input, opened.
    Shell(&'c ShellCall, Option<Input>),
    /// An MCP call, and how long checking its tool took.
    Mcp(&'c McpCall, Duration),
    Agent(AgentCall),
}

impl Turn<'_, '_> {
    /// Returns true when an `ask` call without an approver ended the turn.
    /// A call that cannot run gets an `invalid` result that says why. Every
    /// call is decided before any runs, so a stop anywhere in the batch
    /// stops it before its first effect, and no server starts for a call
    /// policy refuses. After a stop, a call keeps its decision only if it
    /// was refused; the rest are recorded as not executed.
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
        let (mut started, mut halt) = (Vec::new(), None);
        let mut decided = Vec::with_capacity(calls.len());
        for (index, checked) in checked.into_iter().enumerate() {
            decided.push(checked.map(|checked| {
                let request = self.request(&checked, &mut started);
                let decision = match halt {
                    None => self.decide(&request),
                    Some(_) => Decided::default(),
                };
                if halt.is_none() && decision.stops() {
                    halt = Some(index);
                }
                (checked, request, decision)
            }));
        }
        let mut stop = None;
        for (index, (call, decided)) in calls.iter().zip(decided).enumerate() {
            let answer = match decided {
                Ok((checked, request, decision)) => {
                    let keep = halt.is_none_or(|halt| halt == index) || decision.refused();
                    let decision = match keep && stop.is_none() {
                        true => decision,
                        false => Decided::default(),
                    };
                    self.call(&checked, request, decision)?
                }
                Err(why) => self.invalid(call.id.clone(), &why)?,
            };
            stop = stop.or(answer);
        }
        match stop {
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
                    input: args.input,
                    output: args.output,
                    view: args.view,
                };
                Ok(Checked::Shell(shell))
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
    /// What policy decides on for `checked`: a message to a child goes to
    /// the profile it runs, or the one an earlier message of the batch,
    /// listed in `started`, starts it with.
    fn request(&self, checked: &Checked, started: &mut Vec<(String, String)>) -> Request {
        let (id, args) = match checked {
            Checked::Shell(call) => return Request::Shell(call.clone()),
            Checked::Mcp(call) => return Request::Mcp(call.clone()),
            Checked::Agent(id, args) => (id, args),
        };
        let action = match &args.action {
            AgentAction::Send {
                name,
                profile,
                prompt,
                input,
            } => {
                let children = &self.session.history.children;
                let profile = (profile.clone())
                    .or_else(|| children.get(name).map(|child| child.profile.clone()))
                    .or_else(|| {
                        let earlier = started.iter().find(|(earlier, _)| earlier == name);
                        earlier.map(|(_, profile)| profile.clone())
                    });
                if let Some(profile) = &profile {
                    started.push((name.clone(), profile.clone()));
                }
                AgentAction::Send {
                    name: name.clone(),
                    profile,
                    prompt: prompt.clone(),
                    input: input.clone(),
                }
            }
            action => action.clone(),
        };
        Request::Agent(AgentCall {
            tool_call_id: id.clone(),
            action,
            output: args.output.clone(),
        })
    }
    /// Record `decided` about `request`, then run the call or skip it.
    /// Returns why the batch stops.
    fn call(
        &mut self,
        checked: &Checked,
        request: Request,
        decided: Decided,
    ) -> Result<Option<Error>> {
        let Decided {
            decision,
            rule,
            approval,
            why,
            reason,
            mut stop,
        } = decided;
        let skip = lh_core::policy::skip_reason(decision, approval)?;
        let id = request.tool_call_id().to_owned();
        // A call that runs is checked again now: earlier calls of the batch
        // may have saved what it reads, or started the child it names.
        let ready = match skip {
            Some(skip) => Err(skip),
            None => match self.ready(checked) {
                Ok(ready) => Ok(ready),
                Err(why) => return self.invalid(id, &why),
            },
        };
        let (command, mcp, agent) = match &request {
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
            tool_call_id: id.clone(),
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
        let message = match ready {
            Err(Skip::ApprovalRequired) => {
                stop = Some(shown.err().unwrap_or(Error::new(Error::APPROVAL_REQUIRED)));
                skipped(id, Skip::ApprovalRequired, None)
            }
            Err(skip) => {
                stop = stop.or(shown.err());
                // A program's reason for a deny goes to the user and the model.
                skipped(id, skip, reason)
            }
            Ok(ready) => {
                // Every decision before this effect is durable before it runs.
                if let Err(error) = self.session.sync_decisions() {
                    self.fault(&error);
                    return Err(error);
                }
                let (message, error) = match ready {
                    Ready::Shell(call, input) => self.execute(call, input.as_ref()),
                    Ready::Mcp(call, checking) => self.serve(call, checking),
                    Ready::Agent(call) => self.agent(&call),
                };
                stop = error.or(stop).or(shown.err());
                message
            }
        };
        let answer = self.answer(message)?;
        Ok(stop.or(answer))
    }
    /// What `checked` needs to run, now: its input opened, its child
    /// checked, or its MCP tool listed, with how long the listing took from
    /// the call's time limit. Else why it cannot run.
    fn ready<'c>(&self, checked: &'c Checked) -> std::result::Result<Ready<'c>, String> {
        match checked {
            Checked::Shell(call) => {
                let input = call.input.as_deref().map(|name| self.input(name));
                Ok(Ready::Shell(call, input.transpose()?))
            }
            Checked::Mcp(call) => {
                let clock = self.clock.clone();
                let started = clock.now();
                // Asking a server about a tool it does not have helps no one.
                match self.unknown(call) {
                    Some(why) => Err(why),
                    None => Ok(Ready::Mcp(call, clock.since(started))),
                }
            }
            Checked::Agent(id, args) => self.agent_call(id, args).map(Ready::Agent),
        }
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
                    let text = format!("{} < {:?}", call.command, input);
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
                let mut input = json!({
                    "tool": tool, "text": text, "profile": self.cfg.name,
                    "environment": self.environment.words(),
                });
                match request {
                    Request::Mcp(call) => {
                        let arguments = call.arguments.clone().unwrap_or_default();
                        input["arguments"] = Value::Object(arguments);
                    }
                    Request::Shell(ShellCall {
                        input: Some(stdin), ..
                    }) => input["input"] = json!(stdin),
                    Request::Agent(AgentCall {
                        action: AgentAction::Send { name, prompt, .. },
                        ..
                    }) => {
                        input["name"] = json!(name);
                        input["prompt"] = json!(prompt);
                    }
                    _ => {}
                }
                let variables = self.variables();
                let place = (&self.session.journal.dir, variables.as_slice());
                match policy::consult(program, &input, place, flag, &self.clock) {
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
        let answer = awaiting(&self.lane, || approve(request, &why));
        let (approval, stop) = match answer.and_then(|c| cancel::check(flag).map(|()| c)) {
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
        let clock = &self.clock;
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
        let clock = self.clock.clone();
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
    fn execute(&mut self, call: &ShellCall, input: Option<&Input>) -> (Message, Option<Error>) {
        let id = call.tool_call_id.clone();
        let artifact = lh_core::conversation::artifact(self.session.history.tool_index);
        let variables = (&self.variables()[..], self.cfg.variables.directory());
        let (dir, flag) = (&self.session.journal.dir, self.flag);
        let clock = &self.clock;
        let mut stdout = Vec::new();
        let run = cancel::check(flag)
            .and_then(|()| dir.file(&artifact, Open::New))
            .and_then(|mut file| {
                let keep = self.cfg.profile.command_output_bytes.0 as usize;
                let bounds = (OUTPUT_LIMIT, keep);
                let call = (call, input.map(|input| &*input.file));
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

/// Runs `f` with the warming lane inactive: no refresh is paid for while
/// the run waits on the user or on its children.
pub(super) fn awaiting<T>(lane: &Option<Arc<crate::warming::Lane>>, f: impl FnOnce() -> T) -> T {
    lane.iter().for_each(|lane| lane.set_active(false));
    let done = f();
    lane.iter().for_each(|lane| lane.set_active(true));
    done
}
/// How much of a refused file's stdout the model reads.
const STDOUT_SLICE: usize = 4096;
/// How a refused file starts, so the model sees what went wrong: a command
/// may print its error to stdout.
fn start(stdout: &[u8]) -> String {
    match stdout.len() {
        0 => String::new(),
        _ => format!(
            "; it starts \"{}\"",
            stdout[..stdout.len().min(STDOUT_SLICE)].escape_ascii()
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
impl Decided {
    /// Whether the batch stops here: an error, or an `ask` no one answered.
    fn stops(&self) -> bool {
        self.stop.is_some() || (self.decision == Some(Action::Ask) && self.approval.is_none())
    }
    /// Whether policy or the user refused the call.
    fn refused(&self) -> bool {
        self.decision == Some(Action::Deny) || self.approval == Some(Approval::Deny)
    }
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
            "the user's policy forbids this call: do not work around it; \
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The shipped MCP fixture, run only by this test's absolute launcher.
    #[test]
    fn environment_server() {
        lh_testkit::mcp_server();
    }

    #[test]
    fn shell_policy_and_reused_mcp_servers_use_each_submitting_environment() {
        use crate::turn::{Sink, Task};
        use lh_host::{clock::Clock, config::Config, mcp::Servers};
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
            cfg.variables = Arc::new(executor::Variables::new(vec![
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
            let task = Task::Prompt("go".into());
            let session = tmp.path().join(format!("session-{view}"));
            let flag = Flag::new(false);
            let mut log = crate::turn::NativeHost::default();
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
            let (message, stop) = turn.execute(&shell, None);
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
        use crate::turn::{self, Sink, Task};
        use lh_host::{clock::Clock, config::Config, mcp::Servers};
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
                origin: None,
                spawn: host.spawn(),
                live: None,
                incarnation: None,
                wake: None,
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
            let outcome = turn::run(
                &cfg,
                &task,
                &session,
                &mut turn::NativeHost::default(),
                None,
                sink,
                &flag,
                &clock,
            );
            assert_eq!(outcome.err().map(|error| error.name()), Some("Cancelled"));
            lh_host::session::history(&session, &Flag::new(false)).unwrap();
            let log = records(&session.join("conversation.jsonl"));
            let result = log.iter().find_map(|r| r["message"]["result"].as_object());
            let result = result.unwrap();
            assert_eq!(
                (&result["status"], &result["error"]),
                (&json!("failed"), &json!("Cancelled"))
            );
        }
    }

    /// H5: a turn's model calls go over one kept connection.
    #[test]
    fn ten_model_steps_share_one_connection() {
        use crate::turn::{self, Sink, Task};
        use lh_host::{clock::Clock, config::Config, mcp::Servers};
        use lh_testkit::{call, chat, config, read_request, tempdir, write};
        use serde_json::json;
        use std::{io::Write, net::TcpListener, thread};
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let endpoint = format!("http://{}/model", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
            for step in 0..10 {
                read_request(&mut socket);
                let body = chat((step < 9).then(|| json!([call(0, &format!("c{step}"), "true")])));
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                socket.write_all((head + &body).as_bytes()).unwrap();
            }
            listener.set_nonblocking(true).unwrap();
            listener.accept().err().map(|error| error.kind())
        });
        let tmp = tempdir();
        let path = tmp.path().join("config.json");
        let file = json!({"endpoint": endpoint, "model": "fixture", "allow_http": true,
            "environment": ["/bin/sh", "-c"], "policy": {"shell": {"true": "allow"}}});
        write(&path, config(file));
        let cfg = Config::load(&path, None).unwrap();
        let flag = Flag::new(false);
        let mut emit = |_| Ok(());
        let (clock, servers) = (Clock::test(None), Servers::new(Clock::test(None)));
        let host = crate::runtime::Host::new(Some(tmp.path()), clock.clone()).unwrap();
        let sink = &mut Sink {
            faulted: false,
            origin: None,
            spawn: host.spawn(),
            live: None,
            incarnation: None,
            wake: None,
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
        let outcome = turn::run(
            &cfg,
            &task,
            &session,
            &mut turn::NativeHost::default(),
            None,
            sink,
            &flag,
            &clock,
        );
        assert_eq!(outcome.err().map(|error| error.name()), None);
        let again = server.join().unwrap();
        assert_eq!(
            again,
            Some(std::io::ErrorKind::WouldBlock),
            "a second connection"
        );
    }

    /// `check` on a turn in `tmp` with config `file`, the warming `lane`,
    /// and `approve` as its approver.
    fn with_turn(
        tmp: &std::path::Path,
        file: Value,
        lane: Option<Arc<crate::warming::Lane>>,
        mut approve: impl FnMut(&Request, &str) -> Result<Approval>,
        check: impl FnOnce(&mut Turn),
    ) {
        use crate::turn::{NativeHost, Sink, Task};
        use lh_host::{clock::Clock, config::Config, mcp::Servers};
        let path = tmp.join("config.json");
        lh_testkit::write(&path, lh_testkit::config(file));
        let cfg = Config::load(&path, None).unwrap();
        let clock = Clock::test(None);
        let servers = Servers::new(clock.clone());
        let host = crate::runtime::Host::new(Some(tmp), clock.clone()).unwrap();
        let mut emit = |_| Ok(());
        let mut sink = Sink {
            faulted: false,
            origin: None,
            spawn: host.spawn(),
            live: None,
            incarnation: None,
            wake: None,
            run: 0,
            emit: &mut emit,
            approve: Some(&mut approve),
            servers: &servers,
            sessions: Some(tmp),
            queued: None,
            seen: None,
            done_at: None,
            end: None,
        };
        let (task, flag) = (Task::Prompt("go".into()), Flag::new(false));
        let mut log = lane.map_or_else(NativeHost::default, NativeHost::new);
        let session = tmp.join("session");
        let mut turn =
            Turn::open(&cfg, &task, &session, &mut log, &mut sink, &flag, &clock).unwrap();
        check(&mut turn);
    }
    fn shell(turn: &Turn, command: &str) -> Request {
        Request::Shell(ShellCall {
            tool_call_id: "shell".into(),
            command: command.into(),
            environment: turn.environment.clone(),
            timeout: 60,
            input: None,
            output: None,
            view: false,
        })
    }

    /// W03: no refresh is paid for while an approval waits.
    #[test]
    fn a_pending_approval_keeps_warming_inactive() {
        let tmp = lh_testkit::tempdir();
        let lane = crate::warming::Lane::new(lh_host::clock::Clock::test(None), Arc::new(|| {}));
        let seen = lane.clone();
        let mut asked = Vec::new();
        let approve = |_: &Request, _: &str| {
            asked.push(seen.active());
            Ok(Approval::AllowOnce)
        };
        let file = json!({"endpoint": "http://127.0.0.1:1/model", "model": "fixture",
            "environment": ["/bin/sh", "-c"], "policy": {"shell": {}}});
        with_turn(tmp.path(), file, Some(lane.clone()), approve, |turn| {
            lane.set_active(true);
            let decided = turn.decide(&shell(turn, "true"));
            assert_eq!(
                (decided.decision, decided.approval),
                (Some(Action::Ask), Some(Approval::AllowOnce))
            );
            assert!(lane.active(), "the run warms again once it goes on");
        });
        assert_eq!(
            asked,
            [false],
            "the lane was inactive while the user was asked"
        );
    }

    /// TL03: a program rule sees where a command runs, and what a child is
    /// told.
    #[test]
    fn program_rules_see_the_launcher_and_the_childs_name_and_prompt() {
        // Denies a command through `ssh`, and a message to `kid` saying `hi`.
        let judge = r#"read -r call; case "$call" in
            *'"environment":["ssh",'*|*'"name":"kid"'*'"prompt":"hi"'*) exit 2;; esac"#;
        let judge = json!(["/bin/sh", "-c", judge]);
        for (launcher, expected) in [("/bin/sh", Action::Allow), ("ssh", Action::Deny)] {
            let tmp = lh_testkit::tempdir();
            let file = json!({"endpoint": "http://127.0.0.1:1/model", "model": "fixture",
                "environment": [launcher, "-c"],
                "policy": {"shell": {".*": judge}, "agent": {".*": judge}}});
            let never = |_: &Request, _: &str| Err(Error::new("Unasked"));
            with_turn(tmp.path(), file, None, never, |turn| {
                let decided = turn.decide(&shell(turn, "true"));
                assert_eq!(decided.decision, Some(expected), "{launcher}");
                // The launcher is every call's: through `ssh`, both are denied.
                for (prompt, expected) in [("hi", Action::Deny), ("hello", expected)] {
                    let send = Request::Agent(AgentCall {
                        tool_call_id: "agent".into(),
                        action: AgentAction::Send {
                            name: "kid".into(),
                            profile: Some("fixture".into()),
                            prompt: prompt.into(),
                            input: None,
                        },
                        output: None,
                    });
                    assert_eq!(turn.decide(&send).decision, Some(expected), "{prompt}");
                }
            });
        }
    }

    #[test]
    fn a_refused_file_shows_how_it_starts() {
        assert_eq!(start(b""), "");
        assert_eq!(start(b"usage: x\n"), r#"; it starts "usage: x\n""#);
        assert_eq!(start(b"\x89PNG\r\n"), r#"; it starts "\x89PNG\r\n""#);
        // A command that prints its error to stdout keeps it in view.
        let error = format!("error: {}", "x".repeat(STDOUT_SLICE));
        assert_eq!(
            start(error.as_bytes()),
            format!("; it starts \"{}\"", &error[..STDOUT_SLICE])
        );
    }
}
