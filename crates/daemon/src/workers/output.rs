//! Resolved input files and the executor's common non-streaming result envelope.
use super::Settings;
use lh_core::{
    conversation::{Message, Status},
    error::Result,
    time::Moment,
    value::{Kind, Load, VALUE_LIMIT},
};
use lh_host::{
    executor,
    objects::{Objects, Writer},
};
use std::{os::unix::process::ExitStatusExt, process::ExitStatus};

/// Saves an asynchronous tool's answer with the shell's limits, store and truncation path.
pub(super) fn text(
    settings: &Settings,
    number: usize,
    id: String,
    store: Option<&str>,
    started: Moment,
    given: std::result::Result<String, String>,
) -> Result<Message> {
    let objects = Objects::open(&settings.directory)?;
    let capture = Capture::new(
        settings,
        &objects,
        number,
        id,
        store,
        settings.config.file.command_timeout_s.0,
        started,
    )?;
    let (code, text) = match given {
        Ok(text) => (0, text),
        Err(error) => (1, error),
    };
    let end = (Status::Exited, None, Some(ExitStatus::from_raw(code << 8)));
    capture.finish(end, text.as_bytes(), None)
}

/// A non-streaming effect's output, opened before the effect and synced before publication.
pub(super) struct Capture<'a> {
    settings: &'a Settings,
    writer: Writer<'a>,
    number: usize,
    id: String,
    store: Option<String>,
    timeout: u32,
    started: Moment,
}

impl<'a> Capture<'a> {
    /// Reserves this call's one object before issuing its effect.
    pub(super) fn new(
        settings: &'a Settings,
        objects: &'a Objects,
        number: usize,
        id: String,
        store: Option<&str>,
        timeout: u32,
        started: Moment,
    ) -> Result<Self> {
        let writer = objects.writer(VALUE_LIMIT)?;
        Ok(Self {
            settings,
            writer,
            number,
            id,
            store: store.map(str::to_owned),
            timeout,
            started,
        })
    }

    /// Uses exactly the executor's capture limit, envelope, truncation and store rendering.
    pub(super) fn finish(
        mut self,
        end: (Status, Option<&'static str>, Option<ExitStatus>),
        bytes: &[u8],
        note: Option<&str>,
    ) -> Result<Message> {
        let keep = self.settings.config.profile.command_output_bytes.0 as usize;
        let run = executor::capture(&mut self.writer, end, bytes, keep)?;
        let (result, text) = report(
            self.settings,
            run,
            self.writer,
            (self.started, self.number),
            (self.store.as_deref(), self.timeout),
            note,
        )?;
        Ok(Message::tool(self.id, result, text))
    }
}

/// Opens only the immutable values the machine gave this job.
pub(super) fn input(
    settings: &Settings,
    loads: &[Load],
    slot: &str,
) -> Result<Option<std::fs::File>> {
    let Some(load) = loads.iter().find(|load| load.slot == slot) else {
        return Ok(None);
    };
    let objects = Objects::open(&settings.directory)?;
    objects.verify(&load.value)?;
    objects.read(&load.value).map(Some)
}

/// Publishes the object before returning any result that names it.
pub(super) fn report(
    settings: &Settings,
    mut run: executor::Run,
    writer: Writer<'_>,
    (started, number): (Moment, usize),
    store: (Option<&str>, u32),
    note: Option<&str>,
) -> Result<(lh_core::conversation::ToolResult, String)> {
    run.elapsed_ms = settings.clock.since_moment(started);
    let partial = matches!(
        run.status,
        Status::Limit | Status::Timeout | Status::Cancelled | Status::Signaled | Status::Failed
    ) || run.escaped;
    let started_ms = settings.clock.wall_ms().saturating_sub(run.elapsed_ms);
    let value = writer.finish(Kind::Bytes, None, partial)?;
    let (mut result, text) = run.report(store, number, note);
    result.artifact = None;
    result.value = Some(value);
    result.started_ms = Some(started_ms);

    Ok((result, text))
}
