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
use std::{path::Path, process::ExitStatus};

/// Bytes of a non-shell tool's answer (MCP or `agent` wait) the model reads at
/// most before middle-cutting: what a shell that names no `output_bytes` reads.
pub(super) const OUTPUT_BYTES: usize = lh_core::argv::SHELL_OUTPUT_BYTES as usize;

/// Smallest inline slice worth showing per child in a multi-child wait; below
/// this threshold, emit only a `load` / `wait` pointer.
const MIN_INLINE_SHARE: usize = 256;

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
            let (text, value, parts) = render_wait(
                &settings.directory,
                number,
                store,
                preface.as_deref(),
                &sections,
            )?;
            (0, text, value, parts)
        }
    };
    let output_bytes = match &value {
        Some(value) => value.bytes as usize,
        None => parts.iter().fold(0usize, |sum, part| {
            sum.saturating_add(part.value.bytes as usize)
        }),
    };
    let elapsed = settings.clock.since_moment(started);
    let result = lh_core::conversation::ToolResult {
        output_bytes,
        value,
        parts,
        exit_code: Some(code),
        elapsed_ms: Some(elapsed),
        started_ms: Some(settings.clock.wall_ms().saturating_sub(elapsed)),
        ..lh_core::conversation::ToolResult::new(Status::Exited)
    };
    Ok(Message::tool(id, result, text))
}

fn put_answer(objects: &mut Option<Objects>, directory: &Path, answer: &str) -> Result<Ref> {
    let store = match objects {
        Some(store) => store,
        None => objects.insert(Objects::open(directory)?),
    };
    store.put(answer.as_bytes(), VALUE_LIMIT, Kind::Bytes)
}

fn render_wait(
    directory: &Path,
    number: usize,
    store: Option<&str>,
    preface: Option<&str>,
    sections: &[Section],
) -> Result<(String, Option<Ref>, Vec<Part>)> {
    let mut objects = None;

    if let [section] = sections {
        debug_assert!(preface.is_none(), "single-child wait cannot have a preface");
        return render_single_wait(
            &mut objects,
            directory,
            number,
            store,
            OUTPUT_BYTES,
            section,
        );
    }

    debug_assert!(
        store.is_none(),
        "store is only valid for a single-child wait"
    );

    let mut text = String::new();
    if let Some(preface) = preface {
        text.push_str(preface);
    }

    let mut parts = Vec::new();
    let mut remaining = OUTPUT_BYTES;
    let mut left = sections
        .iter()
        .filter(|section| matches!(section.body, Some(Body::Answer(_))))
        .count();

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
                let share = remaining / left;
                left -= 1;
                text.push('\n');

                if parts.len() < PARTS_LIMIT {
                    debug_assert!(!parts.iter().any(|part: &Part| part.name == section.name));
                    let value = put_answer(&mut objects, directory, answer)?;
                    parts.push(Part {
                        name: section.name.clone(),
                        value,
                    });
                    let reference = format!("{number}/{}", section.name);
                    if answer.len() <= share {
                        text.push_str(answer);
                        remaining -= answer.len();
                    } else if share < MIN_INLINE_SHARE {
                        text.push_str(&view(answer, 0, &reference));
                    } else {
                        remaining = remaining.saturating_sub(share);
                        text.push_str(&view(answer, share, &reference));
                    }
                } else if answer.len() <= share {
                    text.push_str(answer);
                    remaining -= answer.len();
                } else if share < MIN_INLINE_SHARE {
                    text.push_str(&format!(
                        "[{} bytes omitted; {{\"wait\": [\"{}\"]}} gives the whole answer]",
                        answer.len(),
                        section.name
                    ));
                } else {
                    remaining = remaining.saturating_sub(share);
                    text.push_str(&middle_cut_wait(answer, share, &section.name));
                }
            }
        }
    }

    text.push('\n');
    Ok((text, None, parts))
}

fn render_single_wait(
    objects: &mut Option<Objects>,
    directory: &Path,
    number: usize,
    store: Option<&str>,
    keep: usize,
    section: &Section,
) -> Result<(String, Option<Ref>, Vec<Part>)> {
    let mut text = section.header.clone();
    let value = match &section.body {
        Some(Body::Answer(answer)) => {
            let value = put_answer(objects, directory, answer)?;
            let run = run(answer, keep);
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

fn run(text: &str, keep: usize) -> executor::Run {
    executor::Run::of(
        (Status::Exited, None, None),
        text.as_bytes(),
        (text.len(), keep),
    )
}

/// Renders a bounded middle-cut view of `text` referencing `reference`.
pub(super) fn view(text: &str, keep: usize, reference: &str) -> String {
    run(text, keep).view(reference)
}

/// Middle-cuts an oversized answer that was not stored as a `Part` (past `PARTS_LIMIT`),
/// keeping both start and end on valid UTF-8 boundaries with no stray blank line.
fn middle_cut_wait(answer: &str, keep: usize, name: &str) -> String {
    let head_budget = keep / 4;
    let tail_budget = keep - head_budget;

    let mut end = head_budget.min(answer.len());
    while end > 0 && !answer.is_char_boundary(end) {
        end -= 1;
    }
    if let Some(at) = answer[..end].rfind('\n') {
        end = at + 1;
    }

    let mut start = answer.len().saturating_sub(tail_budget);
    while start < answer.len() && !answer.is_char_boundary(start) {
        start += 1;
    }
    if let Some(at) = answer[start..].find('\n') {
        start += at + 1;
    }
    if start < end {
        start = end;
    }

    let head = &answer[..end];
    let tail = &answer[start..];
    let omitted = start.saturating_sub(end);
    let newline = if head.is_empty() || head.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let tail_newline = if tail.is_empty() { "" } else { "\n" };

    format!(
        "{head}{newline}[{omitted} bytes omitted; {{\"wait\": [\"{name}\"]}} gives the whole answer]{tail_newline}{tail}"
    )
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
        let keep = OUTPUT_BYTES;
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
    if load.value.bytes > VALUE_LIMIT {
        return Err(lh_core::error::Error::new("ValueLimit"));
    }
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
    result.value = Some(value);
    result.started_ms = Some(started_ms);

    Ok((result, text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn store_on_running_single_child_does_not_claim_stored_or_touch_objects() {
        let dir = lh_testkit::tempdir();

        let (text, value, parts) = render_wait(
            dir.path(),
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
        assert!(!dir.path().join("objects").exists());
    }

    #[test]
    fn multi_child_parts_are_capped_and_total_inline_output_is_bounded_with_utf8() {
        let dir = lh_testkit::tempdir();

        // Multi-byte UTF-8 lines (é = 2 bytes, 🚀 = 4 bytes) exceeding OUTPUT_BYTES per child.
        let mut big = String::from("HEAD_🚀_MARKER\n");
        for i in 0..1000 {
            big.push_str(&format!("café 🚀 line {i:04}: résumé naïve über\n"));
        }
        big.push_str("TAIL_🚀_MARKER\n");
        assert!(big.len() > OUTPUT_BYTES);

        let sections: Vec<Section> = (0..(PARTS_LIMIT + 2))
            .map(|i| {
                let name = format!("child_{i}");
                Section {
                    header: format!("{name} (reviewer): done · 1 turn"),
                    name,
                    body: Some(Body::Answer(Arc::from(big.clone()))),
                }
            })
            .collect();

        let (text, value, parts) = render_wait(dir.path(), 7, None, None, &sections).unwrap();
        assert!(value.is_none());
        assert_eq!(parts.len(), PARTS_LIMIT);
        assert_eq!(parts[0].name, "child_0");
        assert_eq!(
            parts[PARTS_LIMIT - 1].name,
            format!("child_{}", PARTS_LIMIT - 1)
        );
        // Total inline output is bounded near OUTPUT_BYTES (headers + notices add small overhead),
        // nowhere near 18 * OUTPUT_BYTES (576 KiB).
        assert!(
            text.len() < OUTPUT_BYTES + 8192,
            "multi-child inline text was {} bytes, expected bounded near {}",
            text.len(),
            OUTPUT_BYTES
        );
        // No replacement characters from broken UTF-8 cuts.
        assert!(!text.contains('\u{FFFD}'));
        // Beyond PARTS_LIMIT: middle-cut preserves both head and tail, no broken part ref,
        // and no stray blank line before the omission notice.
        assert!(text.contains("omitted; {\"wait\": [\"child_16\"]} gives the whole answer]"));
        assert!(!text.contains("\n\n["));
        assert!(!text.contains("\"7/child_16\""));
        assert!(text.contains("HEAD_🚀_MARKER"));
        assert!(text.contains("TAIL_🚀_MARKER"));
    }

    #[test]
    fn input_rejects_load_over_value_limit() {
        let dir = lh_testkit::tempdir();
        let config_path = dir.path().join("config");
        lh_testkit::write(
            &config_path,
            lh_testkit::config(serde_json::json!({
                "endpoint": "https://fixture.invalid/model",
                "model": "fixture",
            })),
        );
        let config = lh_host::config::Config::load(&config_path, None).unwrap();
        let clock = lh_host::clock::Clock::test(None);
        let settings = Settings {
            servers: std::sync::Arc::new(lh_host::mcp::Servers::configured(clock.clone(), &config)),
            config,
            clock,
            directory: dir.path().into(),
            key: String::new(),
            affinity: std::sync::Mutex::new(None),
        };
        let oversized = Load {
            slot: "stdin".into(),
            name: "huge.png".into(),
            value: Ref {
                id: lh_core::value::Id::of(&[0xaa; 32]),
                kind: Kind::Bytes,
                bytes: VALUE_LIMIT + 1,
                media: Some("image/png".into()),
                partial: false,
                lines: None,
            },
        };
        let err = input(&settings, &[oversized], "stdin").unwrap_err();
        assert_eq!(err.name(), "ValueLimit");
    }
}
