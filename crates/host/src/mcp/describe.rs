//! Catalog descriptions and the legacy text view.
use super::*;

/// One bounded rendering buffer for result text and pretty-printed schemas.
/// Keep at most four bytes past capture's limit: enough to retain
/// its exact byte prefix and let capture report OutputLimit, without building
/// the rest of a pretty-printed value or a second joined output string.
#[derive(Default)]
pub(super) struct Render {
    bytes: Vec<u8>,
}
impl Render {
    pub(super) fn text(&mut self, text: &str) {
        let _ = self.write_all(text.as_bytes());
    }
    pub(super) fn pretty(&mut self, value: &Value) {
        let _ = serde_json::to_writer_pretty(self, value);
    }
    pub(super) fn full(&self) -> bool {
        self.bytes.len() > OUTPUT_LIMIT
    }
    pub(super) fn finish(mut self) -> String {
        // Every source is UTF-8; only clipping the last write can split it.
        // Four extra bytes ensure a whole overflow character remains even
        // when a later character was split at the buffer's end.
        if let Err(error) = std::str::from_utf8(&self.bytes) {
            self.bytes.truncate(error.valid_up_to());
        }
        String::from_utf8(self.bytes).expect("rendered UTF-8")
    }
}
impl Write for Render {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let room = (OUTPUT_LIMIT + 4) - self.bytes.len();
        let count = bytes.len().min(room);
        if count == 0 && !bytes.is_empty() {
            return Err(io::Error::other("MCP output limit"));
        }
        self.bytes.extend_from_slice(&bytes[..count]);
        Ok(count)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
fn text_part(part: &Value) -> Option<&str> {
    match (part.get("type").and_then(Value::as_str), part.get("text")) {
        (Some("text"), Some(Value::String(text))) => Some(text),
        _ => None,
    }
}

/// The text a `tools/call` result reads as, and whether it is an error: its
/// text parts, else its structured content as JSON, then one line naming
/// each other part. Only capture's prefix and up to four extra bytes are owned.
pub(super) fn content(result: &Value) -> (String, bool) {
    let error = result.get("isError") == Some(&Value::Bool(true));
    let parts = result.get("content").and_then(Value::as_array);
    let mut out = Render::default();
    let mut first = true;
    for text in parts.into_iter().flatten().filter_map(text_part) {
        if !first {
            out.text("\n");
        }
        first = false;
        out.text(text);
        if out.full() {
            return (out.finish(), error);
        }
    }
    if first && let Some(structured) = result.get("structuredContent") {
        out.pretty(structured);
        first = false;
    }
    for part in parts
        .into_iter()
        .flatten()
        .filter(|part| text_part(part).is_none())
    {
        if out.full() {
            break;
        }
        if !first {
            out.text("\n");
        }
        first = false;
        out.text(&named(part));
    }
    (out.finish(), error)
}
/// One line naming a part lh does not pass on: its kind, URI, type, size.
fn named(part: &Value) -> String {
    let kind = part.get("type").and_then(Value::as_str);
    let kind = kind.filter(|kind| tool_named(kind)).unwrap_or("unknown");
    // An embedded resource holds its fields one level down.
    let fields = part.get("resource").unwrap_or(part);
    let field = |name| fields.get(name).and_then(Value::as_str);
    let mut facts = Vec::new();
    if let Some(uri) = field("uri") {
        facts.push(text::prefix(uri, 256).to_owned());
    }
    if let Some(mime) = field("mimeType") {
        facts.push(text::prefix(mime, 128).to_owned());
    }
    let size = match (field("data").or(field("blob")), field("text")) {
        (Some(base64), _) => Some(base64.trim_end_matches('=').len() * 3 / 4),
        (None, Some(text)) => Some(text.len()),
        _ => fields
            .get("size")
            .and_then(Value::as_u64)
            .map(|s| s as usize),
    };
    if let Some(size) = size {
        facts.push(format!("{size} bytes"));
    }
    match facts.is_empty() {
        true => format!("[{kind}, not shown]"),
        false => format!("[{kind}, not shown: {}]", facts.join(", ")),
    }
}
/// A tool list as the model reads it: each name and its description's
/// first line, then how many its size limits left out.
pub(super) fn listing<'a>(tools: impl IntoIterator<Item = &'a Tool>, dropped: usize) -> String {
    let line = |tool: &Tool| match tool.description.lines().next().map(str::trim) {
        Some(first) if !first.is_empty() => {
            format!("{}: {}\n", tool.name, text::prefix(first, 512))
        }
        _ => format!("{}\n", tool.name),
    };
    let mut text: String = tools.into_iter().map(line).collect();
    if dropped > 0 {
        let (word, verb) = match dropped {
            1 => ("tool", "was"),
            _ => ("tools", "were"),
        };
        text += &format!("… {dropped} more {word} {verb} too large to keep\n");
    }
    match text.is_empty() {
        true => "the server lists no tools\n".into(),
        false => text,
    }
}
/// One tool as the model reads it: its description, its input as one line,
/// and its output's type name when the schema names one.
pub(super) fn describe(tool: &Tool) -> String {
    let mut out = Render::default();
    out.text(&tool.name);
    out.text("\n");
    if !tool.description.is_empty() {
        out.text(tool.description.trim_end());
        out.text("\n");
    }
    out.text("\ninput: ");
    match (tool.schema_dropped, signature(&tool.input_schema)) {
        (true, _) => out.text("too large to show: give the arguments as the server expects"),
        (false, Some(line)) => out.text(&line),
        // A schema one line cannot show is written out whole and minified,
        // never prettified: the model reads the shortest true form.
        (false, None) => {
            let _ = serde_json::to_writer(&mut out, &tool.input_schema);
        }
    }
    out.text("\n");
    if !out.full()
        && let Some(kind) = tool.output_schema.as_ref().and_then(|schema| match schema {
            Value::Object(schema) if !uses(schema) => schema.get("type")?.as_str(),
            _ => None,
        })
    {
        out.text(&format!("\noutput: {kind}\n"));
    }
    out.finish()
}
/// A schema as one line: `{ query: string, limit?: number } closed`. `None`
/// when it is not a plain object, or uses what one line cannot show.
pub(super) fn signature(schema: &Value) -> Option<String> {
    let Value::Object(schema) = schema else {
        return None;
    };
    if uses(schema) || !object(schema) {
        return None;
    }
    let required: BTreeSet<&str> = (schema.get("required").and_then(Value::as_array))
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut fields = Vec::new();
    for (name, field) in (schema.get("properties").and_then(Value::as_object))
        .into_iter()
        .flatten()
    {
        let mark = match required.contains(name.as_str()) {
            true => "",
            false => "?",
        };
        fields.push(format!("{name}{mark}: {}", kind(field)?));
    }
    let mut out = format!("{{{}}}", fields.join(", "));
    if schema.get("additionalProperties") == Some(&Value::Bool(false)) {
        out.push_str(" closed");
    }
    Some(out)
}
/// Whether `schema` could describe an object: its `type` is absent, `object`,
/// or `object` with `null`. Another type beside `object` is not: its form
/// would be a lie about the one a signature cannot show.
fn object(schema: &Map<String, Value>) -> bool {
    let names = match schema.get("type") {
        None => return true,
        Some(Value::String(kind)) => return kind == "object",
        Some(Value::Array(kinds)) => (kinds.iter())
            .map(Value::as_str)
            .collect::<Option<Vec<_>>>(),
        Some(_) => None,
    };
    (names).is_some_and(|names| {
        names.contains(&"object") && (names.iter()).all(|name| matches!(*name, "object" | "null"))
    })
}
/// The type of one field, as one line; `None` when one line cannot say it.
fn kind(schema: &Value) -> Option<String> {
    let Value::Object(schema) = schema else {
        return None;
    };
    if uses(schema) {
        return None;
    }
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        let shown = (values.iter())
            .take(6)
            .map(|value| serde_json::to_string(value).ok())
            .collect::<Option<Vec<_>>>()?;
        return Some(match values.len() > 6 {
            true => format!("{} | …", shown.join(" | ")),
            false => shown.join(" | "),
        });
    }
    if let Some(value) = schema.get("const") {
        return serde_json::to_string(value).ok();
    }
    let types = match schema.get("type")? {
        Value::String(one) => vec![one.as_str()],
        Value::Array(many) => (many.iter())
            .map(Value::as_str)
            .collect::<Option<Vec<_>>>()?,
        _ => return None,
    };
    let shown = match types.as_slice() {
        ["array"] => format!("{}[]", kind(schema.get("items")?)?),
        ["object"] => "{ … }".into(),
        types => (types.iter())
            .map(|name| name.to_string())
            .collect::<Vec<_>>()
            .join(" | "),
    };
    // A format narrows a scalar further, as `string(date-time)`. An array or
    // an object has its shape already: a format there is no one-line fact.
    let format = schema.get("format").and_then(Value::as_str);
    let plain = !types.iter().any(|name| matches!(*name, "array" | "object"));
    Some(match (format, plain) {
        (Some(format), true) => format!("{shown}({format})"),
        _ => shown,
    })
}
/// Whether `schema` uses a construct one line cannot show.
fn uses(schema: &Map<String, Value>) -> bool {
    const UNSPOKEN: [&str; 10] = [
        "$ref",
        "anyOf",
        "oneOf",
        "allOf",
        "if",
        "then",
        "else",
        "not",
        "patternProperties",
        "$defs",
    ];
    (schema.keys()).any(|key| UNSPOKEN.contains(&key.as_str()))
}
