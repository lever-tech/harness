//! Whole-batch validation and policy precede every effect. Only the host
//! consults programs, asks a user, discovers MCP tools or executes a call.
use crate::{Engine, host::Host};
use lh_core::{
    conversation::{AgentAction, AgentArguments, Call, Message, Skip, Tool, ToolResult},
    error::{Error, Result},
    event::Event,
    policy::{Action, Approval, Rules, Verdict},
    record::{McpRecord, PolicyRecord, Record, WHY_LIMIT},
    text,
    tool::ShellCall,
};
use serde_json::{Map, Value, json};
use std::{collections::BTreeMap, path::PathBuf};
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
/// prompt holds what it loads.
#[derive(Clone, Debug)]
pub struct AgentCall {
    pub tool_call_id: String,
    pub action: AgentAction,
    pub store: Option<String>,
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
/// one without `arguments` or `load`, else call it.
#[derive(Clone, Debug)]
pub struct McpCall {
    pub tool_call_id: String,
    pub server: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub tool: Option<String>,
    pub arguments: Option<Map<String, Value>>,
    /// What `load` names that holds the arguments, read when the call runs.
    pub load: Option<String>,
    pub timeout: u32,
    pub store: Option<String>,
}
impl McpCall {
    /// Whether it calls its tool, rather than listing or describing.
    pub fn calls(&self) -> bool {
        self.tool.is_some() && (self.arguments.is_some() || self.load.is_some())
    }
}

enum Checked {
    Shell(ShellCall),
    Mcp(McpCall),
    /// An `agent` call's ID and arguments: what it does depends on the
    /// children, which earlier calls of the batch may start.
    Agent(String, AgentArguments),
}

impl Engine {
    /// Returns true when an `ask` call without an approver ended the turn.
    /// A call that cannot run gets an `invalid` result that says why. Every
    /// call is decided before any runs, so a stop anywhere in the batch
    /// stops it before its first effect, and no server starts for a call
    /// policy refuses. Original decisions remain durable facts; a later
    /// cancellation or failure shows as truthful NotRun results.
    pub fn batch(
        &self,
        host: &mut dyn Host,
        run: &mut crate::Run,
        calls: &[Call],
        replaced: &[(String, String)],
    ) -> Result<bool> {
        // Check the immutable batch before consulting policy or spawning anything.
        let checked: Vec<_> = (calls.iter())
            .map(|call| {
                let why = replaced.iter().find(|(id, _)| *id == call.id);
                match why {
                    Some((_, why)) => Err(why.clone()),
                    None => self.prepare(host, call),
                }
            })
            .collect();
        let (mut started, mut halt) = (BTreeMap::new(), false);
        let mut decided = Vec::with_capacity(calls.len());
        for checked in checked {
            decided.push(checked.and_then(|checked| {
                let request = self.policy_request(host, &checked, &mut started)?;
                let decision = if halt {
                    Decided::default()
                } else {
                    self.decide(host, run, &request)
                };
                halt |= decision.stops();
                Ok((request, decision))
            }));
        }
        // Persist every original decision. If any approval remains unanswered
        // or a consultation failed, even the earlier allows must not execute.
        let mut stop = None;
        let mut policies = false;
        for (request, decision) in decided.iter().flatten() {
            let record = Self::policy_record(request, decision);
            host.append(record.clone())?;
            policies = true;
            stop = stop.or(host.observe(Event::Record(record)).err());
        }
        if policies {
            host.sync_decisions()?;
        }
        // A readiness check can depend on an earlier result (saved stdin,
        // child creation). It remains here, after the one durable batch fence.
        for (call, decided) in calls.iter().zip(decided) {
            let answer = match decided {
                Ok((request, decision)) => {
                    self.tool_call(host, run, request, decision, halt || stop.is_some())?
                }
                Err(why) => self.invalid(host, call.id.clone(), &why)?,
            };
            stop = stop.or(answer);
        }
        match stop {
            None => Ok(false),
            Some(error) if error.name() == Error::APPROVAL_REQUIRED => Ok(true),
            Some(error) => Err(error),
        }
    }
    fn prepare(&self, host: &dyn Host, call: &Call) -> std::result::Result<Checked, String> {
        let cfg = &self.settings;
        // What the model was offered is in the frame.
        let frame = host.history().frame.as_ref();
        let offered = |name| frame.and_then(|frame| frame.tool(name));
        let view = offered("shell")
            .is_some_and(|shell| shell["parameters"]["properties"].get("view").is_some());
        let default = cfg.file.command_timeout_s.0;
        let timeout = |timeout: Option<u32>| timeout.unwrap_or(default);
        let (mcp, agent) = (offered("mcp").is_some(), offered("agent").is_some());
        match call.tool(view, mcp, agent)? {
            Tool::Shell(args) => {
                let shell = host.shell();
                // A leading dash would be an option of the shell's own,
                // unless its argv ends in `--`.
                if args
                    .command
                    .as_deref()
                    .is_some_and(|command| command.starts_with('-'))
                    && !shell.takes_dash()
                {
                    return Err("a command must not start with \"-\": the program \
                                that runs it would read it as an option"
                        .into());
                }
                let shell = ShellCall {
                    tool_call_id: call.id.clone(),
                    command: args.command,
                    shell: shell.clone(),
                    timeout: timeout(args.timeout),
                    load: args.load,
                    store: args.store,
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
                let lh_config::layer::McpTransport::Stdio(command) = &server.transport else {
                    return Err("remote MCP requires the daemon runtime".into());
                };
                Ok(Checked::Mcp(McpCall {
                    tool_call_id: call.id.clone(),
                    server: args.server,
                    program: command.program.clone(),
                    args: command.args.clone(),
                    tool: args.tool,
                    arguments: args.arguments,
                    load: args.load,
                    timeout: (args.timeout)
                        .or(server.timeout_s.map(|timeout| timeout.0))
                        .unwrap_or(default),
                    store: args.store,
                }))
            }
            Tool::Agent(args) => Ok(Checked::Agent(call.id.clone(), args)),
        }
    }
    fn invalid(&self, host: &mut dyn Host, id: String, why: &str) -> Result<Option<Error>> {
        let result = ToolResult::invalid(why);
        let text = result.headline();
        self.answer(host, Message::tool(id, result, text))
    }
    /// What policy decides on for `checked`: a message to a child goes to
    /// the profile it runs, or the one an earlier message of the batch,
    /// listed in `started`, starts it with.
    fn policy_request(
        &self,
        host: &dyn Host,
        checked: &Checked,
        started: &mut BTreeMap<String, String>,
    ) -> std::result::Result<Request, String> {
        let (id, args) = match checked {
            Checked::Shell(call) => return Ok(Request::Shell(call.clone())),
            Checked::Mcp(call) => return Ok(Request::Mcp(call.clone())),
            Checked::Agent(id, args) => (id, args),
        };
        let action = match &args.action {
            AgentAction::Send {
                name,
                profile,
                prompt,
                load,
            } => {
                let children = &host.history().children;
                let profile = (profile.clone())
                    .or_else(|| children.get(name).map(|child| child.profile.clone()))
                    .or_else(|| started.get(name).cloned());
                let profile = profile.ok_or_else(|| {
                    let allowed = &self.settings.profile.agents;
                    let profiles = match allowed.as_slice() {
                        [] => "no profile is available now".into(),
                        names => format!("the profiles are {}", names.join(", ")),
                    };
                    format!("{name} is a new child: give its profile; {profiles}")
                })?;
                // The first established profile resolves later omissions even
                // if a subsequent explicit send conflicts and fails readiness.
                started
                    .entry(name.clone())
                    .or_insert_with(|| profile.clone());
                AgentAction::Send {
                    name: name.clone(),
                    profile: Some(profile),
                    prompt: prompt.clone(),
                    load: load.clone(),
                }
            }
            action => action.clone(),
        };
        Ok(Request::Agent(AgentCall {
            tool_call_id: id.clone(),
            action,
            store: args.store.clone(),
        }))
    }
    fn policy_record(request: &Request, decided: &Decided) -> Record {
        let (command, mcp, agent) = match request {
            Request::Shell(call) => (call.command.clone(), None, None),
            Request::Mcp(call) => (
                None,
                Some(McpRecord {
                    server: call.server.clone(),
                    tool: call.tool.clone(),
                    arguments: call.arguments.clone(),
                    load: call.load.clone(),
                }),
                None,
            ),
            Request::Agent(call) => (None, None, call.profile().map(str::to_owned)),
        };
        Record::Policy(PolicyRecord {
            layer: 0,
            tool_call_id: request.tool_call_id().into(),
            command,
            mcp,
            agent,
            decision: decided.decision,
            rule: decided.rule,
            why: decided.why.clone(),
            approval: decided.approval,
            loads: Vec::new(),
        })
    }
    /// Execute against the call's original durable decision. An earlier
    /// failure never rewrites an allow; its result truthfully says NotRun.
    fn tool_call(
        &self,
        host: &mut dyn Host,
        run: &mut crate::Run,
        request: Request,
        decided: Decided,
        halted: bool,
    ) -> Result<Option<Error>> {
        let skip = lh_core::policy::skip_reason(decided.decision, decided.approval)?;
        let id = request.tool_call_id().to_owned();
        let mut stop = decided.stop;
        let message = match skip {
            Some(Skip::ApprovalRequired) => {
                stop = stop.or(Some(Error::new(Error::APPROVAL_REQUIRED)));
                skipped(id, Skip::ApprovalRequired, None)
            }
            Some(skip) => skipped(id, skip, decided.reason),
            None => {
                if halted {
                    skipped(id, Skip::NotRun, None)
                } else if let Err(error) = run.boundary(host, crate::host::Boundary::Step) {
                    stop = Some(error);
                    skipped(id, Skip::NotRun, None)
                } else {
                    let request = match request {
                        Request::Agent(call) => match self.agent_ready(host, &call)? {
                            Ok(call) => Request::Agent(call),
                            Err(why) => return self.invalid(host, id, &why),
                        },
                        request => request,
                    };
                    let (phase, label) = match &request {
                        Request::Shell(call) => (
                            lh_core::status::Phase::Tool,
                            call.command.as_deref().unwrap_or("load"),
                        ),
                        Request::Mcp(call) => (
                            lh_core::status::Phase::Tool,
                            call.tool.as_deref().unwrap_or(&call.server),
                        ),
                        Request::Agent(_) => (lh_core::status::Phase::Agents, "agent"),
                    };
                    host.phase(phase, Some(label))?;
                    let mut finished = None;
                    if let Request::Agent(call) = &request {
                        match self.await_children(host, run, call) {
                            Ok(name) => finished = name,
                            Err(error) => stop = Some(error),
                        }
                    }
                    let (message, error) = match host.tool(&request, finished.as_deref())? {
                        Ok(ran) => ran,
                        Err(why) => return self.invalid(host, id, &why),
                    };
                    stop = error.or(stop);
                    message
                }
            }
        };
        let answer = self.answer(host, message)?;
        Ok(stop.or(answer))
    }
    fn answer(&self, host: &mut dyn Host, message: Message) -> Result<Option<Error>> {
        match crate::model::log(
            host,
            Record::Message {
                input: None,
                message,
            },
        ) {
            Ok(()) => Ok(None),
            // Losing the UI must stop execution, but still reconcile the rest
            // of the immutable batch as not executed in the private log.
            Err(error) if !host.failed() => Ok(Some(error)),
            Err(error) => Err(error),
        }
    }
    /// Policy, then the approver for `ask`. An MCP list is checked as
    /// `SERVER` and a describe or a call as `SERVER TOOL`; a list or a
    /// describe that no rule matches is allowed unasked, as it always was. A
    /// message to a child is checked as its profile's name; waiting and
    /// stopping are never gated.
    pub(crate) fn decide(
        &self,
        host: &mut dyn Host,
        run: &mut crate::Run,
        request: &Request,
    ) -> Decided {
        let stopped = |error| Decided {
            stop: Some(error),
            ..Decided::default()
        };
        if let Err(error) = run.boundary(host, crate::host::Boundary::Step) {
            return stopped(error);
        }
        // `--auto` allows every call: no rule, no program, no approval. The
        // record says so by naming no rule.
        if self.settings.auto {
            return Decided {
                decision: Some(Action::Allow),
                ..Decided::default()
            };
        }
        // A direct read reaches only declared readable mounts or this session's data.
        // Opening and visibility checks stay in the host; regexes and programs see no read.
        if matches!(request, Request::Shell(call) if call.command.is_none()) {
            return Decided {
                decision: Some(Action::Allow),
                ..Decided::default()
            };
        }
        let policy = &self.settings.file.policy;
        let (tool, text, rules) = match request {
            // Stdin is part of what runs: a rule sees it as a redirect, which
            // the safe class excludes, so the call asks.
            Request::Shell(call) => match &call.load {
                Some(load) => {
                    let text = format!(
                        "{} < {:?}",
                        call.command.as_deref().expect("command policy"),
                        load
                    );
                    ("shell", text, &policy.shell)
                }
                None => (
                    "shell",
                    call.command.clone().expect("command policy"),
                    &policy.shell,
                ),
            },
            // A call carries its tool and arguments, and the rules decide it;
            // arguments a stored output holds are a redirect, as for a
            // command. A list or a describe is decided only by a rule that
            // names it: without one it stays allowed, as it always was, so a
            // profile that wrote rules for its tools still lists them unasked.
            // A rule for the server, or a blanket one, now reaches both.
            Request::Mcp(call) => {
                let text = lh_core::conversation::mcp_line(
                    &call.server,
                    call.tool.as_deref(),
                    None,
                    call.load.as_deref(),
                );
                if !call.calls() && policy.mcp.decide(&text).is_none() {
                    return Decided {
                        decision: Some(Action::Allow),
                        ..Decided::default()
                    };
                }
                ("mcp", text, &policy.mcp)
            }
            Request::Agent(AgentCall {
                action: AgentAction::Send { profile, .. },
                ..
            }) => ("agent", profile.clone().unwrap_or_default(), &policy.agent),
            Request::Agent(_) => {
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
                    "tool": tool, "text": text, "profile": self.settings.name,
                    "shell": host.shell().words(),
                });
                match request {
                    Request::Mcp(McpCall {
                        load: Some(load), ..
                    })
                    | Request::Shell(ShellCall {
                        load: Some(load), ..
                    }) => input["load"] = json!(load),
                    Request::Mcp(call) => {
                        let arguments = call.arguments.clone().unwrap_or_default();
                        input["arguments"] = Value::Object(arguments);
                    }

                    Request::Agent(AgentCall {
                        action: AgentAction::Send { name, prompt, .. },
                        ..
                    }) => {
                        input["name"] = json!(name);
                        input["prompt"] = json!(prompt);
                    }
                    _ => {}
                }
                match host.consult(program, &input) {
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
        if decision != Action::Ask {
            return decided;
        }
        let answer = match host.ask(request, &why) {
            Ok(None) => return decided,
            Ok(Some(answer)) => Ok(answer),
            Err(error) => Err(error),
        };
        let (approval, stop) = match answer
            .and_then(|c| run.boundary(host, crate::host::Boundary::Step).map(|()| c))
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
}
/// Why a call names a tool that `server` does not have, or that the profile
/// hides: the same words, so a hidden tool's name is never confirmed.
fn no_tool(server: &str, tool: &str) -> String {
    format!("server {server:?} has no tool {tool:?}; list them with {{\"server\":{server:?}}}")
}

#[derive(Default)]
pub(crate) struct Decided {
    pub(crate) decision: Option<Action>,
    rule: Option<u32>,
    pub(crate) approval: Option<Approval>,
    /// Which rule decided, for the record.
    why: Option<String>,
    /// A program's reason for a deny, for the result.
    reason: Option<String>,
    pub(crate) stop: Option<Error>,
}
impl Decided {
    fn stops(&self) -> bool {
        self.stop.is_some() || (self.decision == Some(Action::Ask) && self.approval.is_none())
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
