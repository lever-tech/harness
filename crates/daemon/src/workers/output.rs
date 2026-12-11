//! Resolved input files and the executor's common non-streaming result envelope.
use super::Settings;
use crate::registry::agents::{self, Answer, Body, Section};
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
) -> Result<(Message, Vec<String>)> {
    let (code, text, value, parts, undelivered) = match given {
        Err(error) => (1, error, None, Vec::new(), Vec::new()),
        Ok(Answer::Plain(text)) => (0, text, None, Vec::new(), Vec::new()),
        Ok(Answer::Wait { sections }) => {
            let rendered = render_wait(&settings.directory, number, store, &sections)?;
            (
                0,
                rendered.text,
                rendered.value,
                rendered.parts,
                rendered.undelivered,
            )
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
    Ok((Message::tool(id, result, text), undelivered))
}

/// Stores `bytes` in the session's `objects/`, opened on first use.
pub(super) fn put(
    objects: &mut Option<Objects>,
    directory: &Path,
    bytes: &[u8],
    limit: u64,
) -> Result<Ref> {
    let store = match objects {
        Some(store) => store,
        None => objects.insert(Objects::open(directory)?),
    };
    store.put(bytes, limit, Kind::Bytes)
}

struct RenderedWait {
    text: String,
    value: Option<Ref>,
    parts: Vec<Part>,
    undelivered: Vec<String>,
}

fn render_wait(
    directory: &Path,
    number: usize,
    store: Option<&str>,
    sections: &[Section],
) -> Result<RenderedWait> {
    if let [section] = sections {
        let (text, value, parts) =
            render_single_wait(directory, number, store, OUTPUT_BYTES, section)?;
        return Ok(RenderedWait {
            text,
            value,
            parts,
            undelivered: Vec::new(),
        });
    }

    debug_assert!(
        store.is_none(),
        "store is only valid for a single-child wait"
    );

    let mut objects = None;
    let mut parts = Vec::new();
    let mut undelivered = Vec::new();
    let mut remaining = OUTPUT_BYTES;
    let mut left = sections
        .iter()
        .filter(|section| matches!(section.body, Some(Body::Answer(_))))
        .count();

    let text = agents::format_wait(sections, |section, answer| -> Result<String> {
        let share = remaining / left;
        left -= 1;

        // Past `PARTS_LIMIT` an answer is not stored: only a single-child `wait` gives it.
        let stored = parts.len() < PARTS_LIMIT;
        if stored {
            let value = put(&mut objects, directory, answer.as_bytes(), VALUE_LIMIT)?;
            parts.push(Part {
                name: section.name.clone(),
                value,
            });
        }

        if answer.len() <= share {
            remaining -= answer.len();
            Ok(answer.to_owned())
        } else if !stored {
            undelivered.push(section.name.clone());
            Ok(format!(
                "[{} bytes omitted; wait alone for full answer]",
                answer.len()
            ))
        } else {
            let reference = format!("{number}/{}", section.name);
            let keep = if share < MIN_INLINE_SHARE { 0 } else { share };
            remaining -= keep;
            Ok(view(answer, keep, &reference))
        }
    })?;

    Ok(RenderedWait {
        text,
        value: None,
        parts,
        undelivered,
    })
}

fn render_single_wait(
    directory: &Path,
    number: usize,
    store: Option<&str>,
    keep: usize,
    section: &Section,
) -> Result<(String, Option<Ref>, Vec<Part>)> {
    debug_assert!(
        !matches!(section.body, Some(Body::AlreadyGiven)),
        "single-child wait never suppresses its answer as already given"
    );
    let mut text = section.header.clone();
    let value = match &section.body {
        Some(Body::Answer(answer)) => {
            let value = put(&mut None, directory, answer.as_bytes(), VALUE_LIMIT)?;
            let run = run(answer, keep);
            text.push('\n');
            match store {
                Some(name) => text.push_str(&run.stored(name)),
                None => text.push_str(&run.view(&number.to_string())),
            }
            Some(value)
        }
        Some(Body::AlreadyGiven) | None => None,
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

        let rendered = render_wait(
            dir.path(),
            1,
            Some("saved"),
            &[Section {
                name: "a".into(),
                header: "a (reviewer): running".into(),
                body: None,
            }],
        )
        .unwrap();
        assert!(rendered.value.is_none());
        assert!(rendered.parts.is_empty());
        assert!(rendered.undelivered.is_empty());
        assert_eq!(rendered.text, "a (reviewer): running\n");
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

        let RenderedWait {
            text,
            value,
            parts,
            undelivered,
        } = render_wait(dir.path(), 7, None, &sections).unwrap();
        assert!(value.is_none());
        assert_eq!(parts.len(), PARTS_LIMIT);
        assert_eq!(
            undelivered,
            vec![
                format!("child_{PARTS_LIMIT}"),
                format!("child_{}", PARTS_LIMIT + 1),
            ]
        );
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
        // Beyond PARTS_LIMIT an answer is only a pointer to `wait`.
        let child_16 = format!(
            "\n\nchild_16 (reviewer): done · 1 turn\n\
             [{} bytes omitted; wait alone for full answer]\n\n",
            big.len()
        );
        assert!(text.contains(&child_16), "{text}");
    }

    #[test]
    fn input_rejects_load_over_value_limit() {
        let dir = lh_testkit::tempdir();
        let config_path = dir.path().join("config");
        lh_testkit::write(
            &config_path,
            lh_testkit::single(lh_testkit::profile(
                "fixture",
                "https://fixture.invalid/model",
            )),
        );
        let config = lh_host::config::Config::load(&config_path, None, None).unwrap();
        let clock = lh_host::clock::Clock::test(None);
        let settings = Settings {
            servers: std::sync::Arc::new(lh_host::mcp::Servers::configured(clock.clone(), &config)),
            config,
            clock,
            directory: dir.path().into(),
            key: String::new(),
            affinity: std::sync::Mutex::new(None),
            limits: crate::workers::limits::Runs::default(),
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

    #[test]
    fn multi_child_wait_groups_already_given_and_keeps_header_only_lines_compact() {
        let dir = lh_testkit::tempdir();
        let sections = vec![
            Section {
                name: "old1".into(),
                header: "old1 (reviewer): done · 1 turn".into(),
                body: Some(Body::AlreadyGiven),
            },
            Section {
                name: "run1".into(),
                header: "run1 (reviewer): running · thinking · 0 turns".into(),
                body: None,
            },
            Section {
                name: "run2".into(),
                header: "run2 (reviewer): running · thinking · 0 turns".into(),
                body: None,
            },
            Section {
                name: "fresh".into(),
                header: "fresh (reviewer): done · 1 turn".into(),
                body: Some(Body::Answer(Arc::from("done now"))),
            },
            Section {
                name: "old2".into(),
                header: "old2 (reviewer): done · 1 turn".into(),
                body: Some(Body::AlreadyGiven),
            },
        ];

        let RenderedWait {
            text,
            value,
            parts,
            undelivered,
        } = render_wait(dir.path(), 3, None, &sections).unwrap();
        assert!(undelivered.is_empty());
        assert!(value.is_none());
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].name, "fresh");
        assert_eq!(
            text,
            concat!(
                "run1 (reviewer): running · thinking · 0 turns\n",
                "run2 (reviewer): running · thinking · 0 turns\n\n",
                "fresh (reviewer): done · 1 turn\ndone now\n\n",
                "already given: old1, old2\n",
            )
        );
    }
}
