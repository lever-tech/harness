//! One shell call through the existing executor, with frozen stdin and an object sink.
use super::{Job, Settings};
use crate::actor::Handle;
use lh_core::{
    conversation::{self, Message, Status, ToolResult},
    error::{Error, Result},
    tool::ShellCall,
    value::{DIAGNOSTIC_LIMIT, Kind, Load, Part, VALUE_LIMIT},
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
    let objects = Objects::open(&settings.directory)?;
    let mut output = objects.writer(VALUE_LIMIT)?;
    let mut diagnostic = objects.writer(DIAGNOSTIC_LIMIT)?;
    let mut dropped = false;
    let started = settings.clock.moment();
    // Bytes of its output the model reads: its shell's, as the profile said.
    let keep = call.output_bytes;
    let mut viewed = Vec::new();
    let sink: &mut dyn std::io::Write = if call.view { &mut viewed } else { &mut output };
    let ran = match call.command {
        Some(_) => executor::separate::execute(
            (call, input.as_ref()),
            settings.config.variables.as_slice(),
            (sink, &mut diagnostic, &mut dropped),
            (
                if call.view {
                    lh_core::media::FILE_LIMIT
                } else {
                    conversation::OUTPUT_LIMIT
                },
                if call.view { 0 } else { keep },
                DIAGNOSTIC_LIMIT as usize,
            ),
            flag,
            &settings.clock,
        ),
        None => executor::read(
            input.as_ref().ok_or(Error::new("MissingLoad"))?,
            &mut output,
            &mut viewed,
            call.view,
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
    let partial = run.status != Status::Exited || run.escaped;
    let mut files = Vec::new();
    let (mut result, mut text) = if call.view {
        let (result, text, media) =
            super::media::attach(settings, call, run, &viewed, started, number)?;
        files.extend(media);
        (result, text)
    } else {
        super::output::report(
            settings,
            run,
            output,
            (started, number),
            (call.store.as_deref(), call.timeout),
            None,
        )?
    };
    let diagnostic = diagnostic.finish(Kind::Bytes, None, partial || dropped)?;
    if diagnostic.bytes > 0 {
        let bytes = std::fs::read(objects.path(&diagnostic.id))?;
        let shown = executor::Run::of(
            (Status::Exited, None, None),
            &bytes,
            (DIAGNOSTIC_LIMIT as usize, keep),
        );
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text += "[stderr]\n";
        text += &shown.view(&format!("{number}/stderr"));
        if dropped {
            if !text.ends_with('\n') {
                text.push('\n');
            }
            text += "[stderr past 64 KiB was dropped]";
        }
        result.parts.push(Part {
            name: "stderr".into(),
            value: diagnostic,
        });
    }
    let mut message = Message::tool(call.tool_call_id.clone(), result, text);
    message.files = files;
    Ok(message)
}
