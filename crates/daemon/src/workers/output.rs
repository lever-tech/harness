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
use std::process::ExitStatus;

/// Bytes of an MCP call's answer the model reads at most. `output_bytes`
/// is each shell's, so no field of the profile speaks for a server: this is
/// what a shell that names none reads.
pub(super) const MCP_OUTPUT_BYTES: usize = lh_core::argv::SHELL_OUTPUT_BYTES as usize;

/// Keeps the registry's wording verbatim and publishes only an actual child answer.
pub(super) fn agent(
    settings: &Settings,
    id: String,
    started: Moment,
    given: std::result::Result<crate::registry::agents::Answer, String>,
) -> Result<Message> {
    let (code, text, answer) = match given {
        Ok(answer) => (0, answer.text, answer.value),
        Err(error) => (1, error, None),
    };
    let objects = Objects::open(&settings.directory)?;
    let value = answer
        .map(|answer| objects.put(answer.as_bytes(), VALUE_LIMIT, Kind::Bytes))
        .transpose()?;
    let elapsed = settings.clock.since_moment(started);
    let result = lh_core::conversation::ToolResult {
        output_bytes: value.as_ref().map_or(0, |value| value.bytes as usize),
        value,
        exit_code: Some(code),
        elapsed_ms: Some(elapsed),
        started_ms: Some(settings.clock.wall_ms().saturating_sub(elapsed)),
        ..lh_core::conversation::ToolResult::new(Status::Exited)
    };
    Ok(Message::tool(id, result, text))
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
        let keep = MCP_OUTPUT_BYTES;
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
