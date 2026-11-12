//! Per-tool planning supplies the shared batch, policy and execution paths.
use super::{AddressedCall, AgentCall, Machine, McpCall, ToolRequest};
use crate::record::Record;
use lh_core::{
    argv::Argv,
    conversation::{AgentAction, Call, Tool, agent_text, mcp_line},
    error::Result,
    record::{Dispatch, McpRecord},
    tool::ShellCall,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

impl ToolRequest {
    /// Freezes the fold's addresses for any tool, without paging the log.
    pub fn addressed(self, state: &crate::fold::State) -> Option<AddressedCall> {
        let addresses = state.addresses(self.call())?;

        Some(AddressedCall {
            request: self,
            addresses,
        })
    }

    /// Correlates a worker result with its outstanding call.
    pub fn call(&self) -> &str {
        match self {
            Self::Shell(call) => &call.tool_call_id,
            Self::Mcp(call) => &call.tool_call_id,
            Self::Agent(call) => &call.tool_call_id,
        }
    }

    /// Gives the status line a short description without changing call arguments.
    pub(super) fn label(&self) -> String {
        match self {
            Self::Shell(call) => call.command.as_deref().unwrap_or("load").into(),
            Self::Mcp(call) => {
                let args = &call.arguments;

                mcp_line(&args.server, args.tool.as_deref(), None, None)
            }
            Self::Agent(call) => agent_text(&call.arguments.action),
        }
    }

    /// Supplies the old spine's rule text; direct reads, waits and stops bypass rules.
    pub(super) fn policy_text(&self) -> Option<(&'static str, String)> {
        match self {
            Self::Shell(call) => {
                let command = call.command.as_ref()?;
                let text = match &call.load {
                    Some(load) => format!("{command} < {load:?}"),
                    None => command.clone(),
                };

                Some(("shell", text))
            }
            Self::Mcp(call) => {
                let args = &call.arguments;
                let tool = args.tool.as_deref();
                let load = args.load.as_deref();
                let text = mcp_line(&args.server, tool, None, load);

                Some(("mcp", text))
            }
            Self::Agent(call) => match &call.arguments.action {
                AgentAction::Send { profile, .. } => {
                    let profile = profile.clone().expect("a planned send has a profile");

                    Some(("agent", profile))
                }
                AgentAction::Wait { .. } | AgentAction::Stop { .. } => None,
            },
        }
    }

    /// Leaves MCP listing and describing unasked unless a rule explicitly matches.
    pub(super) fn discovery(&self) -> bool {
        match self {
            Self::Mcp(call) => {
                let args = &call.arguments;
                let calls =
                    args.tool.is_some() && (args.arguments.is_some() || args.load.is_some());

                !calls
            }
            Self::Shell(_) | Self::Agent(_) => false,
        }
    }

    /// Carries the tool-specific facts a policy program saw in the old spine.
    pub(super) fn policy_input(
        &self,
        tool: &str,
        text: &str,
        profile: &str,
        shell: &Argv,
    ) -> Value {
        let mut input = json!({
            "tool": tool,
            "text": text,
            "profile": profile,
            "shell": shell.words(),
        });

        match self {
            Self::Shell(call) => {
                if let Some(load) = &call.load {
                    input["load"] = json!(load);
                }
            }
            Self::Mcp(call) => {
                let args = &call.arguments;

                match &args.load {
                    Some(load) => input["load"] = json!(load),
                    None => {
                        let arguments = args.arguments.clone().unwrap_or_default();
                        input["arguments"] = json!(arguments);
                    }
                }
            }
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
                let record = McpRecord {
                    server: args.server.clone(),
                    tool: args.tool.clone(),
                    arguments: args.arguments.clone(),
                    load: args.load.clone(),
                };

                (None, Some(record), None)
            }
            Self::Agent(call) => {
                let profile = match &call.arguments.action {
                    AgentAction::Send { profile, .. } => profile.clone(),
                    AgentAction::Wait { .. } | AgentAction::Stop { .. } => None,
                };

                (None, None, profile)
            }
        }
    }
}

impl Machine {
    /// Parses only offered tools and resolves profiles from history or earlier
    /// sends in this batch, before any policy program or worker can act.
    pub(super) fn prepare(
        &self,
        call: &Call,
        children: &mut BTreeMap<String, String>,
    ) -> std::result::Result<ToolRequest, String> {
        let tool = call.tool(self.config.view, self.config.mcp, self.config.agents)?;

        match tool {
            Tool::Shell(args) => {
                let shell = self.state.shell().expect("a session has a shell");
                let dashed = args
                    .command
                    .as_deref()
                    .is_some_and(|command| command.starts_with('-'));

                if dashed && !shell.takes_dash() {
                    return Err("a command must not start with \"-\": the program \
                                that runs it would read it as an option"
                        .into());
                }

                let call = ShellCall {
                    tool_call_id: call.id.clone(),
                    command: args.command,
                    shell: shell.clone(),
                    timeout: args.timeout.unwrap_or(self.config.command_timeout_s),
                    load: args.load,
                    store: args.store,
                    view: args.view,
                };

                Ok(ToolRequest::Shell(call))
            }
            Tool::Mcp(arguments) => Ok(ToolRequest::Mcp(McpCall {
                tool_call_id: call.id.clone(),
                arguments: Arc::new(arguments),
            })),
            Tool::Agent(mut arguments) => {
                if let AgentAction::Send { name, profile, .. } = &mut arguments.action {
                    let recorded = self.state.child(name);
                    let established = recorded.or_else(|| children.get(name).map(String::as_str));
                    let resolved = Self::child_profile(name, profile.as_deref(), established)?;

                    let mut known = self.state.children().keys().chain(children.keys());
                    let collision =
                        known.find(|known| *known != name && known.eq_ignore_ascii_case(name));

                    if let Some(known) = collision {
                        return Err(format!(
                            "{name} differs only in case from {known}: use {known}, or another name"
                        ));
                    }

                    let planned = children.entry(name.clone());
                    planned.or_insert_with(|| resolved.clone());
                    *profile = Some(resolved);
                }

                Ok(ToolRequest::Agent(AgentCall {
                    tool_call_id: call.id.clone(),
                    arguments,
                    dispatch: None,
                }))
            }
        }
    }

    /// Keeps a child's first profile authoritative, allowing later sends to omit it.
    fn child_profile(
        name: &str,
        given: Option<&str>,
        known: Option<&str>,
    ) -> std::result::Result<String, String> {
        match (given, known) {
            (Some(given), Some(known)) if given != known => {
                Err(format!("{name} runs profile {known:?}: leave profile out"))
            }
            (Some(profile), _) | (None, Some(profile)) => Ok(profile.into()),
            (None, None) => Err(format!("{name} is a new child: give its profile")),
        }
    }

    /// Resolves child names against earlier effects and makes every send durable
    /// before it leaves the machine; invalid readiness is a tool result, not a fault.
    pub(super) fn ready(
        &mut self,
        request: &mut ToolRequest,
    ) -> Result<std::result::Result<(), String>> {
        let ToolRequest::Agent(call) = request else {
            return Ok(Ok(()));
        };

        match &mut call.arguments.action {
            AgentAction::Send { name, profile, .. } => {
                let given = profile.as_deref();
                let known = self.state.child(name);
                let resolved = Self::child_profile(name, given, known);
                let profile = match resolved {
                    Ok(profile) => profile,
                    Err(why) => return Ok(Err(why)),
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
                    profile,
                    dispatch: Some(dispatch.clone()),
                })?;

                call.dispatch = Some(dispatch);
            }
            AgentAction::Wait { names, .. } => {
                if self.state.children().is_empty() {
                    return Ok(Err(
                        "no child has been started: there is nothing to wait for".into(),
                    ));
                }

                for name in names.iter() {
                    if let Err(why) = self.known_child(name) {
                        return Ok(Err(why));
                    }
                }

                if names.is_empty() {
                    let known = self.state.children().keys();
                    *names = known.cloned().collect();
                }
            }
            AgentAction::Stop { name } => {
                if let Err(why) = self.known_child(name) {
                    return Ok(Err(why));
                }
            }
        }

        Ok(Ok(()))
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
