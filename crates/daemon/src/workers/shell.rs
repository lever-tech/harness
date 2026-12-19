//! One shell call through the existing executor, with frozen stdin and an object sink.
use super::{Job, Settings};
use crate::actor::Handle;
use lh_core::{
    conversation::{self, End, ToolMessage, ToolResult},
    error::{Error, Result},
    tool::ShellCall,
    value::{DIAGNOSTIC_LIMIT, Kind, Load, Part, VALUE_LIMIT},
};
use lh_host::{cancel::Flag, executor, objects::Objects};
use lh_session::machine::Input;
use std::{io::Write, sync::Arc};

/// Starts a supervised shell and sends one result after publishing its object.
pub(super) fn start(
    settings: Arc<Settings>,
    call: ShellCall,
    number: usize,
    loads: Vec<Load>,
    meter: Option<super::meter::MeterSnapshot>,
    back: Handle,
) -> Option<Job<String>> {
    let key = call.tool_call_id.clone();
    super::spawn_job(
        "shell",
        key,
        back,
        move |id, flag, _| {
            let ran = perform(&settings, &call, number, &loads, flag)
                .map(|mut message| {
                    super::meter::append(
                        &settings,
                        meter.as_ref(),
                        &call.name,
                        number,
                        call.cwd.as_deref(),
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

/// Uses exactly the old executor's capture, reporting, timeout and cancellation semantics.
fn perform(
    settings: &Settings,
    call: &ShellCall,
    number: usize,
    loads: &[Load],
    flag: &Flag,
) -> Result<ToolMessage> {
    let input = super::output::shell_input(settings, loads)?;
    if !call.load.is_empty() && (input.is_none() || loads.len() != call.load.len()) {
        return Err(Error::new("MissingLoad"));
    }
    let objects = Objects::open(&settings.directory)?;
    let mut output = (!call.view)
        .then(|| objects.writer(VALUE_LIMIT))
        .transpose()?;
    let mut stderr = Vec::new();
    let mut dropped = false;
    let started = settings.clock.moment();
    // Bytes of its output the model reads: its shell's, as the profile said.
    let keep = call.output_bytes;
    let mut viewed = Vec::new();
    let mut discard = std::io::sink();
    let ran = match call.command {
        Some(_) => {
            let sink: &mut dyn std::io::Write = match output.as_mut() {
                Some(writer) => writer,
                None => &mut viewed,
            };
            executor::separate::execute(
                (call, input.as_ref()),
                settings.config.variables.as_slice(),
                (sink, &mut stderr, &mut dropped),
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
            )
        }
        None => {
            let sink: &mut dyn std::io::Write = match output.as_mut() {
                Some(writer) => writer,
                None => &mut discard,
            };
            executor::read(
                input.as_ref().ok_or(Error::new("MissingLoad"))?,
                sink,
                &mut viewed,
                call.view,
                keep,
                flag,
            )
        }
    };
    let run = match ran {
        Ok(run) => run,
        Err(error) => {
            let failed = End::Failed {
                error: error.name().into(),
                exit: None,
            };
            let result = ToolResult {
                started_ms: Some(
                    settings
                        .clock
                        .wall()
                        .before(settings.clock.since_moment(started)),
                ),
                elapsed_ms: Some(settings.clock.since_moment(started)),
                ..ToolResult::new(failed)
            };
            let text = result.headline();
            return Ok(ToolMessage::new(call.tool_call_id.clone(), result, text));
        }
    };
    let partial = !matches!(run.end, End::Exited { .. }) || run.escaped;
    let mut files = Vec::new();
    let (mut result, mut text) = if call.view {
        let (result, text, media) =
            super::media::attach(settings, &objects, call, run, &viewed, started, number)?;
        files.extend(media);
        (result, text)
    } else {
        super::output::report(
            settings,
            run,
            output.expect("writer opened when not viewing"),
            (started, number),
            (call.store.as_deref(), call.timeout),
            None,
        )?
    };
    if !stderr.is_empty() {
        let mut diagnostic = objects.writer(DIAGNOSTIC_LIMIT)?;
        diagnostic.write_all(&stderr)?;
        let diagnostic = diagnostic.finish(Kind::Bytes, None, partial || dropped)?;
        let shown = executor::Run::shown(&stderr, (DIAGNOSTIC_LIMIT as usize, keep));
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
    Ok(ToolMessage {
        tool_call_id: call.tool_call_id.clone(),
        result,
        content: text,
        files,
    })
}
