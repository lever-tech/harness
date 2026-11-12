//! One shell call over the existing executor and artifact envelopes.
//! Artifact addresses are resolved from bounded pages of the actor's log, never
//! cached as a second session state. The machine does not yet supply them.
use super::{Job, Settings};
use crate::actor::{Handle, Mail};
use lh_core::{
    conversation::{self, Message, Role},
    error::{Error, Result},
    tool::ShellCall,
};
use lh_host::{
    cancel::{self, Flag},
    executor,
    file::{self, Directory, Open},
};
use lh_session::{machine::Input, record::Record};
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

/// Starts a supervised shell and sends one result after closing its artifacts.
pub(super) fn start(settings: Arc<Settings>, call: ShellCall, back: Handle) -> Option<Job<String>> {
    let cancel = Arc::new(Flag::new(false));
    let flag = cancel.clone();
    let completed = Arc::new(AtomicBool::new(false));
    let done = completed.clone();
    let id = call.tool_call_id.clone();
    let key = id.clone();
    let reply = back.clone();
    let spawned = thread::Builder::new().name("shell".into()).spawn(move || {
        let ran = catch_unwind(AssertUnwindSafe(|| {
            perform(&settings, &call, &flag, &reply)
        }))
        .unwrap_or_else(|_| Err(Error::new("WorkerPanicked")))
        .map(Box::new)
        .map_err(|error| error.name().into());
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

/// Resolves the call ordinal and a prior saved output from authoritative records.
fn addresses(back: &Handle, call: &ShellCall, flag: &Flag) -> Result<(usize, Option<String>)> {
    let mut from = 0;
    let mut number = 0;
    let mut target = None;
    let mut candidate = None;
    let mut load = None;
    loop {
        cancel::check(flag)?;
        let (reply, records) = mpsc::channel();
        let read = Mail::Read {
            from,
            limit: 4,
            reply: reply.into(),
        };
        if back.mail(read).is_err() {
            return Err(Error::new("SessionClosed"));
        }
        let records = records
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| Error::new("ActorTimeout"))??;
        if records.is_empty() {
            return target
                .map(|number| (number, load))
                .ok_or(Error::new("UnknownCall"));
        }
        from += records.len() as u64;
        for record in records {
            let Record::Message { message, .. } = record else {
                continue;
            };
            if message.role == Role::Assistant {
                for declared in &message.tool_calls {
                    if declared.id == call.tool_call_id {
                        target = Some(number);
                    }
                    if let Some(name) = call.load.as_ref().filter(|_| target.is_none()) {
                        let store = declared.store();
                        if name == &number.to_string() || store.as_ref() == Some(name) {
                            candidate = Some(declared.id.clone());
                            load = None;
                        }
                    }
                    number += 1;
                }
            }
            if message.role == Role::Tool && message.tool_call_id.as_ref() == candidate.as_ref() {
                load = message.result.and_then(|result| result.artifact);
            }
        }
        if let Some(number) = target {
            let mounted = call
                .load
                .as_deref()
                .is_some_and(|name| conversation::mounted(name).is_some());
            if call.load.is_none() || mounted || candidate.is_none() || load.is_some() {
                return Ok((number, load));
            }
        }
    }
}

/// Opens only a recorded artifact or a readable mount, never an arbitrary path.
fn input(
    settings: &Settings,
    dir: &Directory,
    call: &ShellCall,
    artifact: Option<String>,
) -> Result<Option<std::fs::File>> {
    let Some(name) = &call.load else {
        return Ok(None);
    };
    if let Some((mount, path)) = conversation::mounted(name) {
        let root = settings
            .config
            .file
            .mounts
            .get(mount)
            .filter(|mount| mount.model == lh_config::layer::ModelAccess::Read)
            .ok_or(Error::new("UnknownMount"))?;
        return file::regular(&root.dir.join(path)).map(Some);
    }
    let artifact = artifact.ok_or(Error::new("UnknownLoad"))?;
    dir.file(&artifact, Open::Read).map(Some)
}

/// Uses exactly the old executor's capture, reporting, timeout and cancellation semantics.
fn perform(settings: &Settings, call: &ShellCall, flag: &Flag, back: &Handle) -> Result<Message> {
    let (number, load) = addresses(back, call, flag)?;
    let dir = Directory::open(&settings.directory)?;
    let input = input(settings, &dir, call, load)?;
    if call.view {
        return Err(Error::new("Unsupported"));
    }
    let artifact = conversation::artifact(number);
    let mut output = dir.file(&artifact, Open::New)?;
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
    file::sync(&output)?;
    dir.sync()?;
    let run = match ran {
        Ok(run) => run,
        Err(error) => {
            return Ok(executor::output_failed(&dir, number, call.tool_call_id.clone(), error).0);
        }
    };
    let (result, text) = run.report((call.store.as_deref(), call.timeout), number, None);
    Ok(Message::tool(call.tool_call_id.clone(), result, text))
}
