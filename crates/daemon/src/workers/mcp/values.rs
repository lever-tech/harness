//! MCP values preserve the wire's JSON; model text is a separate bounded view.
use super::*;
use lh_core::media::{FILES_LIMIT, Media};
use lh_core::value::{Kind, PARTS_LIMIT, Part, Ref, VALUE_LIMIT};
use lh_host::{executor, media};
use serde_json::value::RawValue;
use std::collections::BTreeMap;

/// Publishes each retained block and the primary value before naming either.
pub(super) fn finish(
    settings: &Settings,
    objects: &Objects,
    call: &McpCall,
    number: usize,
    started: lh_core::time::Moment,
    raw: &RawValue,
) -> Result<Message> {
    let fields: BTreeMap<String, Box<RawValue>> = serde_json::from_str(raw.get())?;
    let blocks: Vec<Box<RawValue>> = fields
        .get("content")
        .map(|raw| serde_json::from_str(raw.get()))
        .transpose()?
        .unwrap_or_default();
    let structured = fields.get("structuredContent");
    let attach = call.arguments.store.is_none() && !settings.config.profile.media.is_empty();
    let Retained {
        parts,
        texts,
        mut notes,
        files,
    } = retain(settings, objects, &blocks, number, attach)?;
    let joined = texts.join("\n");
    let value = match structured {
        Some(raw) => Some(objects.put(raw.get().as_bytes(), VALUE_LIMIT, Kind::Json)?),
        None if !texts.is_empty() => {
            Some(objects.put(joined.as_bytes(), VALUE_LIMIT, Kind::Bytes)?)
        }
        None => None,
    };
    let failed = fields.get("isError").is_some_and(|raw| raw.get() == "true");
    let mut result = ToolResult {
        value,
        parts,
        exit_code: Some(i32::from(failed)),
        elapsed_ms: Some(settings.clock.since_moment(started)),
        started_ms: Some(
            settings
                .clock
                .wall_ms()
                .saturating_sub(settings.clock.since_moment(started)),
        ),
        ..ToolResult::new(Status::Exited)
    };
    result.output_bytes = result
        .value
        .as_ref()
        .map_or(0, |value| value.bytes as usize);
    let content = render(
        call,
        number,
        structured.map(|raw| &**raw),
        &texts,
        &mut notes,
        &result,
    );
    let mut message = Message::tool(call.tool_call_id.clone(), result, content);
    message.files = files;
    Ok(message)
}

struct Retained {
    parts: Vec<Part>,
    texts: Vec<String>,
    notes: Vec<String>,
    files: Vec<Media>,
}

fn retain(
    settings: &Settings,
    objects: &Objects,
    blocks: &[Box<RawValue>],
    number: usize,
    attach: bool,
) -> Result<Retained> {
    let mut texts = Vec::new();
    let mut parts = Vec::new();
    let mut notes = Vec::new();
    let mut files = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        let decoded: Value = serde_json::from_str(block.get())?;
        let text = text(&decoded);
        if let Some(text) = text {
            texts.push(text.to_owned());
        }
        if index >= PARTS_LIMIT {
            continue;
        }
        let can_attach = attach && files.len() < FILES_LIMIT;
        let (value, attached) = block_value(
            objects,
            block,
            &decoded,
            can_attach.then_some(settings.config.profile.media.as_slice()),
        )?;
        let was_attached = attached.is_some();
        if let Some(media) = attached {
            files.push(media);
        }
        if text.is_none() {
            let kind = decoded
                .get("type")
                .and_then(Value::as_str)
                .filter(|kind| lh_core::conversation::tool_named(kind))
                .unwrap_or("unknown");
            let media = value
                .media
                .as_ref()
                .map(|media| format!(", {media}"))
                .unwrap_or_default();
            let note = match was_attached {
                true => format!(
                    "[{index}: {kind}{media}, {} bytes; attached; load \"{number}/{index}\"]",
                    value.bytes
                ),
                false => format!(
                    "[{index}: {kind}{media}, {} bytes; load \"{number}/{index}\"]",
                    value.bytes
                ),
            };
            notes.push(note);
        }
        parts.push(Part {
            name: index.to_string(),
            value,
        });
    }
    if blocks.len() > PARTS_LIMIT {
        notes.push(format!(
            "[{} more blocks were not kept]",
            blocks.len() - PARTS_LIMIT
        ));
    }
    Ok(Retained {
        parts,
        texts,
        notes,
        files,
    })
}

fn render(
    call: &McpCall,
    number: usize,
    structured: Option<&RawValue>,
    texts: &[String],
    notes: &mut Vec<String>,
    result: &ToolResult,
) -> String {
    let joined = texts.join("\n");
    let mut content = result.headline();
    let keep = output::OUTPUT_BYTES;
    let shown = if let Some(store) = call
        .arguments
        .store
        .as_deref()
        .filter(|_| result.value.is_some())
    {
        let bytes = structured.map_or(joined.as_bytes(), |raw| raw.get().as_bytes());
        let run = executor::Run::of((Status::Exited, None, None), bytes, (OUTPUT_LIMIT, keep));
        content += "\n";
        content += &run.stored(store);
        String::new()
    } else {
        match structured {
            Some(structured) if texts.is_empty() => {
                let pretty = mcp::raw::pretty(structured);
                output::view(&pretty, keep, &number.to_string())
            }
            structured => {
                if structured.is_some() {
                    notes.insert(
                        0,
                        format!(
                            "[structured content: {} bytes; load \"{number}\"]",
                            result.output_bytes
                        ),
                    );
                }
                output::view(&joined, keep, &number.to_string())
            }
        }
    };
    if !shown.is_empty() {
        content += "\n\n";
        content += &shown;
    }
    if shown.is_empty() && !notes.is_empty() {
        content += "\n\n";
    }
    for note in notes.iter() {
        if !content.ends_with('\n') {
            content.push('\n');
        }
        content += note;
    }
    content
}

fn text(block: &Value) -> Option<&str> {
    (block.get("type")?.as_str()? == "text")
        .then(|| block.get("text")?.as_str())
        .flatten()
}

fn block_value(
    objects: &Objects,
    raw: &RawValue,
    block: &Value,
    allowed_media: Option<&[lh_core::media::Kind]>,
) -> Result<(Ref, Option<Media>)> {
    if let Some(text) = text(block) {
        return Ok((
            objects.put(text.as_bytes(), VALUE_LIMIT, Kind::Bytes)?,
            None,
        ));
    }
    let kind = block.get("type").and_then(Value::as_str);
    let fields = if kind == Some("resource") {
        block.get("resource").unwrap_or(block)
    } else {
        block
    };
    let media_type = fields
        .get("mimeType")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let (bytes, attachable) = match kind {
        Some("resource") if fields.get("text").and_then(Value::as_str).is_some() => (
            Some(fields["text"].as_str().unwrap().as_bytes().to_vec()),
            false,
        ),
        Some("resource") => (
            fields.get("blob").and_then(Value::as_str).and_then(decode),
            true,
        ),
        Some("image") => (
            fields.get("data").and_then(Value::as_str).and_then(decode),
            true,
        ),
        Some("audio") => (
            fields.get("data").and_then(Value::as_str).and_then(decode),
            false,
        ),
        _ => (None, false),
    };
    match bytes {
        Some(bytes) => {
            let mut writer = objects.writer(VALUE_LIMIT)?;
            use std::io::Write;
            writer.write_all(&bytes)?;
            // Invalid protocol media is omitted rather than publishing an invalid reference.
            let mut value = writer.finish(Kind::Bytes, media_type, false)?;
            if !value.valid() {
                value.media = None;
            }
            // MCP transports cap responses at `OUTPUT_LIMIT` (== `VALUE_LIMIT`),
            // so `value` already holds the unclipped object in `objects/`.
            let attached = if attachable
                && !value.partial
                && bytes.len() as u64 <= VALUE_LIMIT
                && let Some(allowed) = allowed_media
                && let Ok(detected) = media::detect(&bytes, allowed, kind.unwrap_or("block"))
            {
                if value.media.is_none() {
                    value.media = Some(detected.kind.mime().into());
                }
                Some(detected)
            } else {
                None
            };
            Ok((value, attached))
        }
        None => Ok((
            objects.put(raw.get().as_bytes(), VALUE_LIMIT, Kind::Json)?,
            None,
        )),
    }
}

/// Reuses the core decoder with the standard alphabet and validates padding canonically.
fn decode(encoded: &str) -> Option<Vec<u8>> {
    let text = encoded
        .trim_end_matches('=')
        .replace('+', "-")
        .replace('/', "_");
    let bytes = lh_core::base64::decode(&text)?;
    (lh_core::base64::standard(&bytes) == encoded).then_some(bytes)
}
