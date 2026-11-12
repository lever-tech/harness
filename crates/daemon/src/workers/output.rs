//! Artifact addressing and the executor's common non-streaming result envelope.
use super::Settings;
use crate::actor::{Handle, Mail};
use lh_core::{
    conversation::{self, Message, Role, Status},
    error::{Error, Result},
    time::Moment,
};
use lh_host::{
    cancel::{self, Flag},
    executor,
    file::{self, Directory, Open},
};
use lh_session::record::Record;
use std::{os::unix::process::ExitStatusExt, process::ExitStatus, sync::mpsc, time::Duration};

/// Resolves the call ordinal and a prior saved output from authoritative records.
pub(super) fn addresses(
    back: &Handle,
    id: &str,
    name: Option<&str>,
    flag: &Flag,
) -> Result<(usize, Option<String>)> {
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
                    if declared.id == id {
                        target = Some(number);
                    }
                    if let Some(name) = name.filter(|_| target.is_none()) {
                        let store = declared.store();
                        if name == number.to_string() || store.as_deref() == Some(name) {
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
            let mounted = name.is_some_and(|name| conversation::mounted(name).is_some());
            if name.is_none() || mounted || candidate.is_none() || load.is_some() {
                return Ok((number, load));
            }
        }
    }
}

/// Saves an asynchronous tool's answer with the shell's limits, store and truncation path.
pub(super) fn text(
    settings: &Settings,
    number: usize,
    id: String,
    store: Option<&str>,
    started: Moment,
    given: std::result::Result<String, String>,
) -> Result<Message> {
    let dir = Directory::open(&settings.directory)?;
    let artifact = conversation::artifact(number);
    let mut output = dir.file(&artifact, Open::New)?;
    let (code, text) = match given {
        Ok(text) => (0, text),
        Err(error) => (1, error),
    };
    let end = (Status::Exited, None, Some(ExitStatus::from_raw(code << 8)));
    let keep = settings.config.profile.command_output_bytes.0 as usize;
    let mut run = executor::capture(&mut output, end, text.as_bytes(), keep)?;
    run.elapsed_ms = settings.clock.since_moment(started);
    file::sync(&output)?;
    dir.sync()?;
    let (result, text) = run.report(
        (store, settings.config.file.command_timeout_s.0),
        number,
        None,
    );
    Ok(Message::tool(id, result, text))
}
