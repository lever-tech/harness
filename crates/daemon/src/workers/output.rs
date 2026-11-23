//! Resolved input files and the executor's common non-streaming result envelope.
use super::Settings;
use crate::registry::agents::{Answer, Body, Section};
use lh_core::{
    conversation::{Message, Status},
    error::Result,
    time::Moment,
    value::{Kind, Load, PARTS_LIMIT, Part, Ref, VALUE_LIMIT},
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

/// Bytes of an agent wait's answer the model reads at most before middle-cutting.
const AGENT_OUTPUT_BYTES: usize = MCP_OUTPUT_BYTES;

/// Formats an `agent` call's result: stores single-child answers as `value` and
/// newly-given multi-child answers as `parts`, honoring `store` and middle-cut bounds.
pub(super) fn agent(
    settings: &Settings,
    id: String,
    number: usize,
    store: Option<&str>,
    started: Moment,
    given: std::result::Result<Answer, String>,
) -> Result<Message> {
    let (code, text, value, parts) = match given {
        Err(error) => (1, error, None, Vec::new()),
        Ok(Answer::Plain(text)) => (0, text, None, Vec::new()),
        Ok(Answer::Wait { preface, sections }) => {
            let objects = Objects::open(&settings.directory)?;
            let (text, value, parts) =
                render_wait(&objects, number, store, preface.as_deref(), &sections)?;
            (0, text, value, parts)
        }
    };
    let elapsed = settings.clock.since_moment(started);
    let result = lh_core::conversation::ToolResult {
        output_bytes: value.as_ref().map_or(0, |value| value.bytes as usize),
        value,
        parts,
        exit_code: Some(code),
        elapsed_ms: Some(elapsed),
        started_ms: Some(settings.clock.wall_ms().saturating_sub(elapsed)),
        ..lh_core::conversation::ToolResult::new(Status::Exited)
    };
    Ok(Message::tool(id, result, text))
}

fn render_wait(
    objects: &Objects,
    number: usize,
    store: Option<&str>,
    preface: Option<&str>,
    sections: &[Section],
) -> Result<(String, Option<Ref>, Vec<Part>)> {
    let keep = AGENT_OUTPUT_BYTES;

    if let [section] = sections {
        return render_single_wait(objects, number, store, keep, section);
    }

    let mut text = String::new();
    if let Some(preface) = preface {
        text.push_str(preface);
    }

    let mut parts = Vec::new();
    for (index, section) in sections.iter().enumerate() {
        if index > 0 || preface.is_some() {
            text.push_str("\n\n");
        }
        text.push_str(&section.header);

        match &section.body {
            None => {}
            Some(Body::Note(note)) => {
                text.push('\n');
                text.push_str(note);
            }
            Some(Body::Answer(answer)) => {
                text.push('\n');
                let fresh = !parts.iter().any(|part: &Part| part.name == section.name);
                if fresh && parts.len() < PARTS_LIMIT {
                    let value = objects.put(answer.as_bytes(), VALUE_LIMIT, Kind::Bytes)?;
                    parts.push(Part {
                        name: section.name.clone(),
                        value,
                    });
                    let reference = format!("{number}/{}", section.name);
                    text.push_str(&view(answer, keep, &reference));
                } else if answer.len() <= keep {
                    text.push_str(answer);
                } else {
                    text.push_str(lh_core::text::prefix(answer, keep));
                    text.push_str(&format!(
                        "\n[truncated; {{\"wait\": [\"{}\"]}} gives the whole answer]",
                        section.name
                    ));
                }
            }
        }
    }

    text.push('\n');
    Ok((text, None, parts))
}

fn render_single_wait(
    objects: &Objects,
    number: usize,
    store: Option<&str>,
    keep: usize,
    section: &Section,
) -> Result<(String, Option<Ref>, Vec<Part>)> {
    let mut text = section.header.clone();
    let value = match &section.body {
        Some(Body::Answer(answer)) => {
            let value = objects.put(answer.as_bytes(), VALUE_LIMIT, Kind::Bytes)?;
            let run = executor::Run::of(
                (Status::Exited, None, None),
                answer.as_bytes(),
                (answer.len(), keep),
            );
            text.push('\n');
            match store {
                Some(name) => text.push_str(&run.stored(name)),
                None => text.push_str(&run.view(&number.to_string())),
            }
            Some(value)
        }
        Some(Body::Note(note)) => {
            text.push('\n');
            text.push_str(note);
            None
        }
        None => None,
    };

    text.push('\n');
    Ok((text, value, Vec::new()))
}

fn view(text: &str, keep: usize, reference: &str) -> String {
    executor::Run::of(
        (Status::Exited, None, None),
        text.as_bytes(),
        (text.len(), keep),
    )
    .view(reference)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn store_on_running_single_child_does_not_claim_stored() {
        let dir = lh_testkit::tempdir();
        let objects = Objects::open(dir.path()).unwrap();

        let (text, value, parts) = render_wait(
            &objects,
            1,
            Some("saved"),
            None,
            &[Section {
                name: "a".into(),
                header: "a (reviewer): running".into(),
                body: None,
            }],
        )
        .unwrap();
        assert!(value.is_none());
        assert!(parts.is_empty());
        assert_eq!(text, "a (reviewer): running\n");
    }

    #[test]
    fn multi_child_parts_are_capped_at_parts_limit() {
        let dir = lh_testkit::tempdir();
        let objects = Objects::open(dir.path()).unwrap();

        let big = "line of output\n".repeat(4000);
        assert!(big.len() > AGENT_OUTPUT_BYTES);

        let sections: Vec<Section> = (0..(PARTS_LIMIT + 2))
            .map(|i| {
                let name = format!("child_{i}");
                let body = if i == PARTS_LIMIT {
                    big.clone()
                } else {
                    format!("answer {i}")
                };
                Section {
                    header: format!("{name} (reviewer): done · 1 turn"),
                    name,
                    body: Some(Body::Answer(Arc::from(body))),
                }
            })
            .collect();

        let (text, value, parts) = render_wait(&objects, 7, None, None, &sections).unwrap();
        assert!(value.is_none());
        assert_eq!(parts.len(), PARTS_LIMIT);
        assert_eq!(parts[0].name, "child_0");
        assert_eq!(
            parts[PARTS_LIMIT - 1].name,
            format!("child_{}", PARTS_LIMIT - 1)
        );
        assert!(text.contains("[truncated; {\"wait\": [\"child_16\"]} gives the whole answer]"));
        assert!(!text.contains("\"7/child_16\""));
    }
}
