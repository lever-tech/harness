//! The planners: what each tool's call asks for, in the terms the shared
//! steps of `call.rs` need. Nothing here reads a file or runs anything.
use super::{AgentCall, Machine, McpCall, ToolRequest};
use crate::record::Record;
use lh_core::tool::Builtin;
use lh_core::{
    argv::InputMode,
    conversation::{AgentAction, Call, McpAsk, McpInput, Tool, agent_text, mcp_line},
    error::Result,
    grant::unstartable,
    record::{Dispatch, McpRecord},
    tool::ShellCall,
    value::Load,
};
use serde_json::{Value, json};
use std::sync::Arc;

impl ToolRequest {
    /// Every input the call names, as the slot of its target it fills and
    /// the name to resolve: a command's stdin, an MCP tool's arguments, what
    /// is added to a child's prompt.
    pub(super) fn loads(&self) -> Vec<(String, &str)> {
        match self {
            Self::Shell(call) => call
                .load
                .iter()
                .enumerate()
                .map(|(index, name)| {
                    let slot = match index {
                        0 => "stdin".to_owned(),
                        index => format!("stdin/{index}"),
                    };
                    (slot, name.as_str())
                })
                .collect(),
            Self::Mcp(call) => call
                .arguments
                .from()
                .map(|name| ("arguments".to_owned(), name))
                .into_iter()
                .collect(),
            Self::Agent(call) => match &call.arguments.action {
                AgentAction::Send { attach, .. } => attach
                    .as_deref()
                    .map(|name| ("prompt".to_owned(), name))
                    .into_iter()
                    .collect(),
                AgentAction::Stop { .. } => Vec::new(),
            },
        }
    }

    /// Correlates a worker result with its outstanding call.
    pub fn call(&self) -> &str {
        match self {
            Self::Shell(call) => &call.tool_call_id,
            Self::Mcp(call) => &call.tool_call_id,
            Self::Agent(call) => &call.tool_call_id,
        }
    }

    /// Gives the status line a short description without changing call
    /// arguments. As in the transcript, a shell a profile named leads its
    /// command with the name: it says where the command runs.
    pub(super) fn label(&self) -> String {
        match self {
            Self::Shell(call) => {
                let text = call.command.as_deref().unwrap_or("read");

                match call.name == lh_core::argv::SHELL_NAME {
                    true => text.into(),
                    false => format!("{} {text}", call.name),
                }
            }
            Self::Mcp(call) => {
                let args = &call.arguments;

                mcp_line(&args.server, args.tool(), None, None)
            }
            Self::Agent(call) => agent_text(&call.arguments.action),
        }
    }

    /// Supplies the old spine's rule text; direct reads, waits and stops bypass rules.
    pub(super) fn policy_text(&self) -> Option<(&str, String)> {
        match self {
            Self::Shell(call) => {
                let command = call.command.as_ref()?;
                let text = match call.load.is_empty() {
                    true => command.clone(),
                    false => {
                        let reads: Vec<_> =
                            call.load.iter().map(|load| format!("{load:?}")).collect();
                        format!("{command} < {}", reads.join(" < "))
                    }
                };

                Some((&call.name, text))
            }
            Self::Mcp(call) => {
                let args = &call.arguments;
                let text = mcp_line(&args.server, args.tool(), None, args.from());

                Some((Builtin::Mcp.name(), text))
            }
            Self::Agent(call) => match &call.arguments.action {
                AgentAction::Send { profile, .. } => {
                    let profile = profile.clone().expect("a planned send has a profile");

                    Some((Builtin::Agent.name(), profile))
                }
                AgentAction::Stop { .. } => None,
            },
        }
    }

    /// Leaves MCP listing and describing unasked unless a rule explicitly matches.
    pub(super) fn discovery(&self) -> bool {
        match self {
            Self::Mcp(call) => call.arguments.discovery(),
            Self::Shell(_) | Self::Agent(_) => false,
        }
    }

    /// What a policy program reads about the call. Each load is there as it
    /// was frozen: slot, name, and the value's id, kind and size. The host
    /// adds the path of each value's object file. A shell's call says what
    /// its command runs through, and the directory it runs in.
    pub(super) fn policy_input(
        &self,
        tool: &str,
        text: &str,
        profile: &str,
        loads: &[Load],
    ) -> Value {
        let mut input = json!({
            "tool": tool,
            "text": text,
            "profile": profile,
        });

        if !loads.is_empty() {
            input["loads"] = json!(loads);
        }

        match self {
            Self::Shell(call) => {
                input["launcher"] = json!(call.shell.words());

                if let Some(cwd) = &call.cwd {
                    input["cwd"] = json!(cwd.display().to_string());
                }
            }
            // What it is called with, where the call says so itself: a
            // stored value that holds it is among the loads, and a list or
            // a describe gives the tool nothing.
            Self::Mcp(call) => match &call.arguments.ask {
                McpAsk::Call {
                    arguments: McpInput::From(_),
                    ..
                } => {}
                McpAsk::Call {
                    arguments: McpInput::Given(given),
                    ..
                } => input["arguments"] = json!(given),
                McpAsk::List | McpAsk::Describe { .. } => input["arguments"] = json!({}),
            },
            Self::Agent(call) => {
                if let AgentAction::Send { name, prompt, .. } = &call.arguments.action {
                    input["name"] = json!(name);
                    input["prompt"] = json!(prompt);
                }
            }
        }

        input
    }

    /// Records exactly the tool facts on which the durable decision was made.
    pub(super) fn policy_fields(&self) -> (Option<String>, Option<McpRecord>, Option<String>) {
        match self {
            Self::Shell(call) => (call.command.clone(), None, None),
            Self::Mcp(call) => {
                let args = &call.arguments;
                // A call says what it gave, `{}` for nothing: a tool with
                // neither arguments nor a load is one described.
                let (arguments, load) = match &args.ask {
                    McpAsk::List | McpAsk::Describe { .. } => (None, None),
                    McpAsk::Call { arguments, .. } => match arguments {
                        McpInput::Given(given) => (Some(given.clone()), None),
                        McpInput::From(from) => (None, Some(from.clone())),
                    },
                };
                let record = McpRecord {
                    server: args.server.clone(),
                    tool: args.tool().map(str::to_owned),
                    arguments,
                    load,
                };

                (None, Some(record), None)
            }
            Self::Agent(call) => {
                let profile = match &call.arguments.action {
                    AgentAction::Send { profile, .. } => profile.clone(),
                    AgentAction::Stop { .. } => None,
                };

                (None, None, profile)
            }
        }
    }
}

impl Machine {
    /// Plans a call against the log as it stands when the call is taken:
    /// only offered tools parse, and a child is known from its first send,
    /// also one made earlier in the same reply.
    pub(super) fn prepare(&self, call: &Call) -> std::result::Result<ToolRequest, String> {
        let name = &call.function.name;
        let frame = self.state.frame().expect("a session has a frame");

        if let Some(unknown) = frame.unknown(name) {
            return Err(unknown);
        }

        match call.tool(self.config.view)? {
            Tool::Shell(args) => {
                // The profile was read again since the frame was written,
                // and no longer has the shell.
                let shell = (self.state.shell(name))
                    .ok_or_else(|| format!("the tool {name:?} is not there any more"))?;
                let dashed = args
                    .command
                    .as_deref()
                    .is_some_and(|command| command.starts_with('-'));

                if dashed && !shell.launcher.takes_dash() {
                    return Err("a command must not start with \"-\": the program \
                                that runs it would read it as an option"
                        .into());
                }

                // A shell that reads its command on its stdin has no room
                // there for what `load` would put; bare `load` without a
                // command never spawns the shell.
                if args.command.is_some()
                    && !args.read.is_empty()
                    && shell.input == InputMode::Stdin
                {
                    return Err(format!(
                        "the tool {name:?} reads its command on its stdin: \
                         give the command as it is, without `read`"
                    ));
                }

                let limits = self.config.limits(name);
                if let Some(given) = args.timeout
                    && limits.max_timeout_s > 0
                    && (given == 0 || given > limits.max_timeout_s)
                {
                    return Err(format!(
                        "timeout must be a whole number from 1 to {}, not {given}",
                        limits.max_timeout_s
                    ));
                }
                let call = ShellCall {
                    tool_call_id: call.id.clone(),
                    name: name.clone(),
                    command: args.command,
                    shell: shell.launcher.clone(),
                    cwd: shell.cwd.clone(),
                    input: shell.input,
                    env: shell.env.clone(),
                    timeout: args.timeout.unwrap_or(limits.timeout_s),
                    max_timeout: limits.max_timeout_s,
                    view: args.view,
                    load: args.read,
                    store: args.store,
                    output_bytes: limits.output_bytes,
                };

                Ok(ToolRequest::Shell(call))
            }
            Tool::Mcp(arguments) => {
                let grant = self.grant();
                let server = &arguments.server;

                // One the person turned off is as one the grant lacks.
                if self.state.off(Builtin::Mcp, server) || !grant.shows(server, None) {
                    let servers = self.state.has(Builtin::Mcp).unwrap_or_default();
                    let servers = match servers.as_slice() {
                        [] => "none is available now".into(),
                        names => format!("the servers are {}", names.join(", ")),
                    };
                    return Err(format!("unknown server {server:?}; {servers}"));
                }

                if let Some(tool) = arguments.tool()
                    && !grant.shows(server, Some(tool))
                {
                    return Err(format!("server {server:?} has no tool {tool:?}"));
                }

                Ok(ToolRequest::Mcp(McpCall {
                    tool_call_id: call.id.clone(),
                    arguments: Arc::new(arguments),
                }))
            }
            Tool::Agent(mut arguments) => {
                match &mut arguments.action {
                    AgentAction::Send { name, profile, .. } => {
                        let known = self.state.child(name);
                        let profiles = self.state.has(Builtin::Agent).unwrap_or_default();
                        let sole = match profiles.as_slice() {
                            [only] => Some(*only),
                            _ => None,
                        };
                        let resolved = Self::child_profile(name, profile.as_deref(), known, sole)?;

                        let off = self.state.off(Builtin::Agent, &resolved);

                        if off || !self.grant().starts(&resolved) {
                            let profiles = self.state.has(Builtin::Agent).unwrap_or_default();

                            return Err(unstartable(&resolved, &profiles));
                        }

                        let mut names = self.state.children().keys();
                        let collision =
                            names.find(|known| *known != name && known.eq_ignore_ascii_case(name));

                        if let Some(known) = collision {
                            return Err(format!(
                                "{name} differs only in case from {known}: use {known}, \
                                 or another name"
                            ));
                        }

                        *profile = Some(resolved);
                    }
                    AgentAction::Stop { name } => self.known_child(name)?,
                }

                let directory = self.state.directory().expect("a session has a header");

                let settings = self.state.settings();
                Ok(ToolRequest::Agent(AgentCall {
                    tool_call_id: call.id.clone(),
                    arguments,
                    dispatch: None,
                    directory: directory.into(),
                    agent_model: settings.and_then(|settings| settings.agent_model.clone()),
                    agent_effort: settings.and_then(|settings| settings.agent_effort),
                }))
            }
        }
    }

    /// Keeps a child's first profile authoritative, allowing later sends to
    /// omit it; a new child may omit it too when `sole` is the one allowed.
    fn child_profile(
        name: &str,
        given: Option<&str>,
        known: Option<&str>,
        sole: Option<&str>,
    ) -> std::result::Result<String, String> {
        match (given, known, sole) {
            (Some(given), Some(known), _) if given != known => {
                Err(format!("{name} runs profile {known:?}: leave profile out"))
            }
            (Some(profile), _, _) | (None, Some(profile), _) | (None, None, Some(profile)) => {
                Ok(profile.into())
            }
            (None, None, None) => Err(format!("{name} is a new child: give its profile")),
        }
    }

    /// Makes a send a fact of the log before it leaves the machine: the
    /// child and its profile, and the identity the child's prompt carries.
    pub(super) fn send(&mut self, request: &mut ToolRequest) -> Result<()> {
        let ToolRequest::Agent(call) = request else {
            return Ok(());
        };
        let AgentAction::Send { name, profile, .. } = &call.arguments.action else {
            return Ok(());
        };

        let turn = self.state.turn().expect("a call has a turn");
        let dispatch = Dispatch {
            turn: turn.number,
            tool_call_id: call.tool_call_id.clone(),
            // This is a record ordinal now; the field is renamed at cutover.
            parent_bytes: self.state.next(),
        };

        self.append(Record::Child {
            name: name.clone(),
            profile: profile.clone().expect("a planned send has a profile"),
            dispatch: Some(dispatch.clone()),
        })?;

        call.dispatch = Some(dispatch);
        Ok(())
    }

    /// Explains an unknown child using the names the parent actually knows.
    fn known_child(&self, name: &str) -> std::result::Result<(), String> {
        if self.state.child(name).is_some() {
            return Ok(());
        }

        let known = self.state.children().keys();
        let names: Vec<_> = known.cloned().collect();
        let why = match names.as_slice() {
            [] => format!("no child is named {name:?}: none has been started"),
            names => format!(
                "no child is named {name:?}; the children are {}",
                names.join(", ")
            ),
        };

        Err(why)
    }
}
