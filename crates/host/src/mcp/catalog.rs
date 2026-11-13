//! Bounded catalogs shared by every transport.
use super::*;

/// Pages of one tool list, and tools in it.
pub(super) const PAGE_LIMIT: usize = 64;
pub(super) const TOOL_LIMIT: usize = 1024;
/// Bytes lh keeps of one tool's description, one tool's schema, and a whole
/// catalog: past them it cuts, drops and says so, instead of failing.
pub(super) const DESCRIPTION_LIMIT: usize = 8 * 1024;
pub(super) const SCHEMA_LIMIT: usize = 256 * 1024;
pub(super) const CATALOG_LIMIT: usize = 4 * 1024 * 1024;

impl Server {
    /// Every page of the tool list, without tools whose names lh cannot
    /// pass on, and within the bytes lh keeps: a description past its limit
    /// is cut, a schema past its limit is dropped, and a catalog past its
    /// limit stops growing. The catalog says how many it left out.
    pub(super) fn list(&mut self, until: Until<'_>) -> Result<Catalog, Failure> {
        self.changed = false;
        let (mut tools, mut cursor) = (Vec::new(), None);
        let (mut kept, mut listed, mut dropped) = (0usize, 0usize, 0usize);
        for _ in 0..PAGE_LIMIT {
            let params = match &cursor {
                Some(cursor) => json!({"cursor": cursor}),
                None => json!({}),
            };
            let mut reply = self.request("tools/list", params, until)?;
            let Some(page) = reply.get_mut("tools").and_then(Value::as_array_mut) else {
                return Err(Failure::Failed("its tool list has no tools array".into()));
            };
            for tool in std::mem::take(page) {
                let Value::Object(mut tool) = tool else {
                    continue;
                };
                let Some(Value::String(name)) = tool.remove("name") else {
                    continue;
                };
                if !tool_named(&name) {
                    continue;
                }
                listed += 1;
                let description = match tool.remove("description") {
                    Some(Value::String(description)) => cut(description, DESCRIPTION_LIMIT),
                    _ => String::new(),
                };
                let (input_schema, schema_dropped) =
                    match tool.remove("inputSchema").unwrap_or_else(|| json!({})) {
                        schema if size(&schema) <= SCHEMA_LIMIT => (schema, false),
                        _ => (json!({}), true),
                    };
                let output_schema =
                    (tool.remove("outputSchema")).filter(|schema| size(schema) <= SCHEMA_LIMIT);
                retain(
                    &mut tools,
                    (&mut kept, &mut dropped),
                    Tool {
                        name,
                        description,
                        input_schema,
                        output_schema,
                        schema_dropped,
                    },
                );
            }
            if listed > TOOL_LIMIT {
                return Err(Failure::Failed(format!(
                    "it lists more than {TOOL_LIMIT} tools"
                )));
            }
            cursor = reply
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if cursor.is_none() {
                return Ok(Catalog {
                    tools: tools.into(),
                    dropped,
                });
            }
        }
        Err(Failure::Failed(format!(
            "its tool list passed {PAGE_LIMIT} pages"
        )))
    }
}
pub(super) fn retain(
    catalog: &mut Vec<Tool>,
    (kept, dropped): (&mut usize, &mut usize),
    tool: Tool,
) {
    let bytes = tool.description.len()
        + size(&tool.input_schema)
        + tool.output_schema.as_ref().map_or(0, size);
    if *kept + bytes > CATALOG_LIMIT {
        *dropped += 1;
        return;
    }
    *kept += bytes;
    catalog.push(tool);
}
/// `text`, cut at a character boundary before `limit` bytes, with `…` saying
/// so: at most `limit` bytes and the three the mark takes.
pub(super) fn cut(mut text: String, limit: usize) -> String {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push('…');
    text
}
/// How many bytes `schema` takes written out, without writing it out.
pub(super) fn size(schema: &Value) -> usize {
    struct Count(usize);
    impl Write for Count {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    let _ = serde_json::to_writer(&mut count, schema);
    count.0
}
