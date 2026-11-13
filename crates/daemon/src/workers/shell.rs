//! One shell call through the existing executor, with frozen stdin and an object sink.
use super::{Job, Settings};
use crate::actor::Handle;
use lh_core::{
    conversation::{self, Message, Status, ToolResult},
    error::{Error, Result},
    tool::ShellCall,
    value::{Load, VALUE_LIMIT},
};
use lh_host::{cancel::Flag, executor, objects::Objects};
use lh_session::machine::Input;
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

/// Starts a supervised shell and sends one result after publishing its object.
pub(super) fn start(
    settings: Arc<Settings>,
    call: ShellCall,
    number: usize,
    loads: Vec<Load>,
    back: Handle,
) -> Option<Job<String>> {
    let cancel = Arc::new(Flag::new(false));
    let flag = cancel.clone();
    let completed = Arc::new(AtomicBool::new(false));
    let done = completed.clone();
    let id = call.tool_call_id.clone();
    let key = id.clone();
    let reply = back.clone();
    let spawned = thread::Builder::new().name("shell".into()).spawn(move || {
        let ran = catch_unwind(AssertUnwindSafe(|| {
            perform(&settings, &call, number, &loads, &flag)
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
                ran: Err(Error::from(error).name().into()),
            });
            None
        }
    }
}

/// Uses exactly the old executor's capture, reporting, timeout and cancellation semantics.
fn perform(
    settings: &Settings,
    call: &ShellCall,
    number: usize,
    loads: &[Load],
    flag: &Flag,
) -> Result<Message> {
    let input = super::output::input(settings, loads, "stdin")?;
    if call.load.is_some() && input.is_none() {
        return Err(Error::new("MissingLoad"));
    }
    if call.view {
        return Err(Error::new("Unsupported"));
    }
    let objects = Objects::open(&settings.directory)?;
    let mut output = objects.writer(VALUE_LIMIT)?;
    let started = settings.clock.moment();
    let keep = settings.config.profile.command_output_bytes.0 as usize;
    let mut viewed = Vec::new();
    let ran = match call.command {
        Some(_) => executor::execute(
            (call, input.as_ref()),
            settings.config.variables.as_slice(),
            &mut output,
            &mut viewed,
            (conversation::OUTPUT_LIMIT, keep),
            flag,
            &settings.clock,
        ),
        None => executor::read(
            input.as_ref().ok_or(Error::new("MissingLoad"))?,
            &mut output,
            &mut viewed,
            false,
            keep,
            flag,
        ),
    };
    let run = match ran {
        Ok(run) => run,
        Err(error) => {
            let result = ToolResult {
                error: Some(error.name().into()),
                started_ms: Some(
                    settings
                        .clock
                        .wall_ms()
                        .saturating_sub(settings.clock.since_moment(started)),
                ),
                elapsed_ms: Some(settings.clock.since_moment(started)),
                ..ToolResult::new(Status::Failed)
            };
            let text = result.headline();
            return Ok(Message::tool(call.tool_call_id.clone(), result, text));
        }
    };
    let (result, text) = super::output::report(
        settings,
        run,
        output,
        (started, number),
        (call.store.as_deref(), call.timeout),
        None,
    )?;
    Ok(Message::tool(call.tool_call_id.clone(), result, text))
}
