//! MCP list, describe and call over the existing host transport and capture envelopes.
mod values;

use super::{Job, Settings, output};
use crate::actor::Handle;
use lh_core::{
    conversation::{Message, OUTPUT_LIMIT, SERVER_FAILED, Status, ToolResult},
    error::{Error, Fact, Result},
    grant::Grant,
    value::Load,
};
use lh_host::{
    cancel::{self, Flag},
    file::Directory,
    mcp::{self, Failure, Launch},
    objects::Objects,
};
use lh_session::machine::{Input, McpCall};
use serde_json::{Map, Value};
use std::{
    os::unix::process::ExitStatusExt,
    panic::{AssertUnwindSafe, catch_unwind},
    process::ExitStatus,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

/// Starts one MCP effect and answers once, including panic or spawn failure.
pub(super) fn start(
    settings: Arc<Settings>,
    call: McpCall,
    number: usize,
    loads: Vec<Load>,
    grant: Arc<Grant>,
    back: Handle,
) -> Option<Job<String>> {
    let cancel = Arc::new(Flag::new(false));
    let flag = cancel.clone();
    let completed = Arc::new(AtomicBool::new(false));
    let done = completed.clone();
    let key = call.tool_call_id.clone();
    let id = key.clone();
    let reply = back.clone();
    let spawned = thread::Builder::new().name("mcp".into()).spawn(move || {
        let ran = catch_unwind(AssertUnwindSafe(|| {
            perform(&settings, &call, number, &loads, &grant, &flag)
        }))
        .unwrap_or_else(|_| Err(Error::new("WorkerPanicked")))
        .map(Box::new)
        .map_err(|error| error.report(false));
        done.store(true, Ordering::Release);
        reply.send(Input::Ran { call: id, ran });
    });
    match spawned {
        Ok(thread) => Some(Job {
            key,
            cancel,
            completed,
            thread,
        }),
        Err(error) => {
            back.send(Input::Ran {
                call: key,
                ran: Err(Error::from(error).report(false)),
            });
            None
        }
    }
}

/// One clear model-facing refusal, without starting an unoffered server or tool.
fn refused(why: String) -> Error {
    Error::new("UnknownTool").with(Fact::Reason(why))
}

/// Resolves loaded arguments as a bounded strict JSON object, not a second request language.
fn arguments(
    settings: &Settings,
    args: &lh_core::conversation::McpArguments,
    loads: &[Load],
) -> Result<Option<Map<String, Value>>> {
    let Some(name) = args.load.as_deref() else {
        return Ok(args.arguments.clone());
    };
    let input = output::input(settings, loads, "arguments")?.ok_or(Error::new("MissingLoad"))?;
    let bytes = lh_host::file::read_all(input, OUTPUT_LIMIT)?;
    match lh_core::json::strict(&bytes) {
        Ok(Value::Object(arguments)) => Ok(Some(arguments)),
        _ => Err(Error::new("InvalidArguments").with(Fact::Reason(format!(
            "load {name:?} must hold the arguments as one JSON object"
        )))),
    }
}

/// Shares the catalog without cloning definitions; hidden tools look absent to the model.
fn visible<'a>(
    grant: &'a Grant,
    server: &'a str,
    catalog: &'a mcp::Catalog,
) -> impl Iterator<Item = &'a mcp::Tool> {
    catalog
        .tools
        .iter()
        .filter(move |tool| grant.shows(server, Some(&tool.name)))
}

/// Executes within one timeout, including discovery, then publishes the same object envelope shell uses.
fn perform(
    settings: &Settings,
    call: &McpCall,
    number: usize,
    loads: &[Load],
    grant: &Grant,
    flag: &Flag,
) -> Result<Message> {
    cancel::check(flag)?;
    let config = &settings.config;
    let args = &call.arguments;
    let server = args.server.as_str();
    if !grant.shows(server, args.tool.as_deref()) {
        return Err(refused(format!("unknown server {server:?}")));
    }
    let configured = config
        .profile
        .mcp_servers
        .get(server)
        .ok_or_else(|| refused(format!("unknown server {server:?}")))?;
    let no_tool = |tool: &str| {
        format!("server {server:?} has no tool {tool:?}; list them with {{\"server\":{server:?}}}")
    };
    let arguments = arguments(settings, args, loads)?;
    let timeout = args
        .timeout
        .or(configured.timeout_s.map(|seconds| seconds.0))
        .unwrap_or(config.profile.command_timeout_s.0);
    let started = settings.clock.moment();
    let deadline = settings.clock.now() + Duration::from_secs(u64::from(timeout));
    let dir = Directory::open(&settings.directory)?;
    let launch = match &configured.transport {
        lh_config::layer::McpTransport::Stdio(command) => Some(Launch {
            program: &command.program,
            args: &command.args,
            environment: config.variables.as_slice().to_vec(),
            directory: config.path.parent(),
            logs: Some(&dir),
        }),
        lh_config::layer::McpTransport::Http(_) => None,
    };
    let target = match (&launch, &configured.transport) {
        (Some(launch), _) => mcp::Target::Stdio(launch),
        (_, lh_config::layer::McpTransport::Http(remote)) => mcp::Target::Http(remote),
        _ => unreachable!("transport and launch agree"),
    };
    let until = (deadline, flag);
    let tools = |fresh| settings.servers.tools(server, target, fresh, until);
    let catalog = args.tool.as_ref().map(|_| tools(false));
    if let Some(tool) = &args.tool
        && let Some(Ok(catalog)) = &catalog
        && catalog.dropped == 0
        && !catalog.tools.iter().any(|listed| listed.name == *tool)
    {
        let result = ToolResult {
            error: Some("UnknownTool".into()),
            ..ToolResult::new(Status::Failed)
        };
        return Ok(Message::tool(
            call.tool_call_id.clone(),
            result,
            format!("not run: {}", no_tool(tool)),
        ));
    }
    let objects = Objects::open(&settings.directory)?;
    let capture = output::Capture::new(
        settings,
        &objects,
        number,
        call.tool_call_id.clone(),
        args.store.as_deref(),
        timeout,
        started,
    )?;
    let given = match (catalog, &args.tool, &arguments) {
        (Some(Err(error)), _, _)
            if matches!(
                configured.transport,
                lh_config::layer::McpTransport::Http(_)
            ) || arguments.is_none() =>
        {
            Err(error)
        }
        (_, None, _) => tools(true).map(|catalog| {
            (
                mcp::listing(visible(grant, server, &catalog), catalog.dropped),
                false,
            )
        }),
        (Some(Ok(catalog)), Some(tool), None) => {
            let described = match visible(grant, server, &catalog)
                .find(|listed| listed.name == *tool)
            {
                Some(tool) => (mcp::describe(tool), false),
                None if catalog.dropped == 0 => (
                    format!("server {server:?} no longer lists tool {tool:?}\n"),
                    true,
                ),
                None => (
                    format!(
                        "server {server:?} lists more tools than lh keeps ({} left out), so tool {tool:?} has no description here; call it with arguments\n",
                        catalog.dropped
                    ),
                    true,
                ),
            };
            Ok(described)
        }
        (_, Some(tool), Some(arguments)) => {
            match settings
                .servers
                .call_raw(server, target, (tool, arguments), until)
            {
                Ok(raw) => return values::finish(settings, &objects, call, number, started, &raw),
                Err(error) => Err(error),
            }
        }
        _ => unreachable!("a tool has a catalog result"),
    };
    let bytes = match &given {
        Ok((text, _)) => text.as_bytes(),
        Err(Failure::Oversized(bytes)) => bytes.as_slice(),
        Err(_) => b"",
    };
    let exit = |code| Some(ExitStatus::from_raw(code << 8));
    let (end, note) = match &given {
        Ok((_, failed)) => ((Status::Exited, None, exit(i32::from(*failed))), None),
        Err(Failure::Timeout) => ((Status::Timeout, None, None), None),
        Err(Failure::Cancelled) => ((Status::Cancelled, None, None), None),
        Err(Failure::Oversized(_)) => (
            (Status::Limit, Some("OutputLimit"), None),
            Some(format!(
                "its answer was past the {} MiB lh keeps: the start is saved, and the rest was skipped; the server is still running",
                OUTPUT_LIMIT / (1024 * 1024)
            )),
        ),
        Err(Failure::Incompatible(kind)) => (
            (Status::Failed, Some(SERVER_FAILED), None),
            Some(format!("server {server:?}: {}", kind.message())),
        ),
        Err(Failure::Failed(why)) => (
            (Status::Failed, Some(SERVER_FAILED), None),
            Some(format!("server {server:?}: {why}")),
        ),
    };
    capture.finish(end, bytes, note.as_deref())
}
