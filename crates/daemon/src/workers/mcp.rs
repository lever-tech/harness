//! MCP list, describe and call over the existing host transport and capture envelopes.
mod values;

use super::{Job, Settings, output};
use crate::actor::Handle;
use lh_config::layer::McpTransport;
use lh_core::{
    conversation::{
        McpAsk, McpInput, OUTPUT_LIMIT, SERVER_FAILED, Status, ToolMessage, ToolResult,
    },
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
use std::{os::unix::process::ExitStatusExt, process::ExitStatus, sync::Arc, time::Duration};

/// Starts one MCP effect and answers once, including panic or spawn failure.
pub(super) fn start(
    settings: Arc<Settings>,
    call: McpCall,
    number: usize,
    loads: Vec<Load>,
    grant: Arc<Grant>,
    meter: Option<super::meter::MeterSnapshot>,
    back: Handle,
) -> Option<Job<String>> {
    let key = call.tool_call_id.clone();
    super::spawn_job(
        "mcp",
        key,
        back,
        move |id, flag, _| {
            let ran = perform(&settings, &call, number, &loads, &grant, flag)
                .map(|mut message| {
                    super::meter::append(
                        &settings,
                        meter.as_ref(),
                        "mcp",
                        number,
                        None,
                        &mut message,
                        flag,
                    );
                    Box::new(message)
                })
                .map_err(|error| error.report(false));
            Input::Ran { call: id, ran }
        },
        |call, error| Input::Ran {
            call,
            ran: Err(error.report(false)),
        },
    )
}

/// What a server is asked, a call's arguments in hand.
enum Ask<'a> {
    List,
    Describe(&'a String),
    Call(&'a String, Map<String, Value>),
}

/// One clear model-facing refusal, without starting an unoffered server or tool.
fn refused(why: String) -> Error {
    Error::new("UnknownTool").with(Fact::Reason(why))
}

/// What a tool is called with: as the call gave it, or as the stored value
/// it names holds it, a bounded strict JSON object and not a second request
/// language.
fn arguments(settings: &Settings, input: &McpInput, loads: &[Load]) -> Result<Map<String, Value>> {
    let name = match input {
        McpInput::Given(given) => return Ok(given.clone()),
        McpInput::From(name) => name,
    };
    let input = output::input(settings, loads, "arguments")?.ok_or(Error::new("MissingLoad"))?;
    let bytes = lh_host::file::read_all(input, OUTPUT_LIMIT)?;
    match lh_core::json::strict(&bytes) {
        Ok(Value::Object(arguments)) => Ok(arguments),
        _ => Err(Error::new("InvalidArguments").with(Fact::Reason(format!(
            "{name:?} must hold the arguments as one JSON object"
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
) -> Result<ToolMessage> {
    cancel::check(flag)?;

    let config = &settings.config;
    let args = &call.arguments;
    let server = args.server.as_str();
    let unknown = || refused(format!("unknown server {server:?}"));

    if !grant.shows(server, args.tool()) {
        return Err(unknown());
    }
    let configured = config.profile.mcp_servers.get(server).ok_or_else(unknown)?;
    // What the server is asked, with a call's arguments read: a list, a
    // describe, or a call, and nothing here asks again which it is.
    let ask = match &args.ask {
        McpAsk::List => Ask::List,
        McpAsk::Describe { tool } => Ask::Describe(tool),
        McpAsk::Call { tool, arguments } => {
            Ask::Call(tool, self::arguments(settings, arguments, loads)?)
        }
    };

    // One time limit for all of it, finding the tools included.
    let timeout = args
        .timeout
        .or(configured.timeout_s.map(|seconds| seconds.get()))
        .unwrap_or(lh_config::settings::MCP_TIMEOUT_S);
    let started = settings.clock.moment();
    let deadline = settings.clock.now() + Duration::from_secs(u64::from(timeout));
    let until = (deadline, flag);

    let dir = Directory::open(&settings.directory)?;
    let launch;
    let (target, remote) = match &configured.transport {
        McpTransport::Stdio(command) => {
            launch = Launch {
                program: command.program(),
                args: command.args(),
                environment: config.variables.as_slice().to_vec(),
                directory: config.path.parent(),
                logs: Some(&dir),
            };

            (mcp::Target::Stdio(&launch), false)
        }
        McpTransport::Http(remote) => (mcp::Target::Http(remote), true),
    };
    let tools = |fresh| settings.servers.tools(server, target, fresh, until);

    // A tool the server is known not to have is not asked for.
    let catalog = args.tool().map(|_| tools(false));

    if let Some(tool) = args.tool()
        && let Some(Ok(catalog)) = &catalog
        && catalog.dropped == 0
        && !catalog.tools.iter().any(|listed| listed.name == *tool)
    {
        return Ok(absent(call, server, tool));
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

    // A local server whose `tools/list` failed while already initialized is
    // still called; startup, transport, timeout, cancellation, and
    // incompatibility failures propagate immediately, and a describe has
    // nothing to say without the list.
    let given = match (ask, catalog) {
        (Ask::List, _) => tools(true).map(|catalog| {
            let shown = visible(grant, server, &catalog);

            (mcp::listing(shown, catalog.dropped), false)
        }),
        (Ask::Describe(tool), Some(catalog)) => {
            catalog.map(|catalog| described(grant, server, &catalog, tool))
        }
        (Ask::Call(..), Some(Err(error)))
            if remote
                || matches!(
                    error,
                    Failure::Timeout | Failure::Cancelled | Failure::Incompatible(_)
                )
                || !settings.servers.is_healthy(server) =>
        {
            Err(error)
        }
        (Ask::Call(tool, arguments), _) => {
            let asked = (tool.as_str(), &arguments);

            match settings.servers.call_raw(server, target, asked, until) {
                Ok(raw) => return values::finish(settings, &objects, call, number, started, &raw),
                Err(error) => Err(error),
            }
        }
        (Ask::Describe(_), None) => unreachable!("a tool has a catalog result"),
    };

    let bytes = match &given {
        Ok((text, _)) => text.as_bytes(),
        Err(Failure::Oversized(bytes)) => bytes.as_slice(),
        Err(_) => b"",
    };
    let (end, note) = ended(server, &given);

    capture.finish(end, bytes, note.as_deref())
}

/// The answer to a call of a `tool` its server does not list: nothing ran.
fn absent(call: &McpCall, server: &str, tool: &str) -> ToolMessage {
    let result = ToolResult {
        error: Some("UnknownTool".into()),
        ..ToolResult::new(Status::Failed)
    };
    let text = format!("not run: server {server:?} has no tool {tool:?}");

    ToolMessage::new(call.tool_call_id.clone(), result, text)
}

/// What `tool` takes, and whether that could not be said.
fn described(grant: &Grant, server: &str, catalog: &mcp::Catalog, tool: &str) -> (String, bool) {
    let dropped = catalog.dropped;

    match visible(grant, server, catalog).find(|listed| listed.name == tool) {
        Some(tool) => (mcp::describe(tool), false),
        None if dropped == 0 => (
            format!("server {server:?} no longer lists tool {tool:?}\n"),
            true,
        ),
        None => (
            format!(
                "server {server:?} lists more tools than lh keeps ({dropped} left out), so tool {tool:?} has no description here; call it with arguments\n"
            ),
            true,
        ),
    }
}

/// How a call that gave text or failed ends for the capture, and what the
/// model is told beside it.
fn ended(
    server: &str,
    given: &std::result::Result<(String, bool), Failure>,
) -> (End, Option<String>) {
    let failed = |why: &dyn std::fmt::Display| {
        let end = (Status::Failed, Some(SERVER_FAILED), None);

        (end, Some(format!("server {server:?}: {why}")))
    };

    match given {
        Ok((_, failed)) => {
            let exit = ExitStatus::from_raw(i32::from(*failed) << 8);

            ((Status::Exited, None, Some(exit)), None)
        }
        Err(Failure::Timeout) => ((Status::Timeout, None, None), None),
        Err(Failure::Cancelled) => ((Status::Cancelled, None, None), None),
        Err(Failure::Oversized(_)) => {
            let note = format!(
                "its answer was past the {} MiB lh keeps: the start is saved, and the rest was skipped; the server is still running",
                OUTPUT_LIMIT / (1024 * 1024)
            );

            ((Status::Limit, Some("OutputLimit"), None), Some(note))
        }
        Err(Failure::Incompatible(kind)) => failed(&kind.message()),
        Err(Failure::Failed(why)) => failed(why),
    }
}

/// How a capture ends: the status, the error's name, the exit status.
type End = (Status, Option<&'static str>, Option<ExitStatus>);
