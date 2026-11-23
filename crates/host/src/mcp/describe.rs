//! Catalog descriptions and bounded one-line input signatures.
use super::*;

/// Maximum nesting depth for recursive schema rendering.
const MAX_DEPTH: usize = 8;
/// Maximum depth for inline object expansion (depth 1 and depth 2).
const INLINE_OBJECT_DEPTH: usize = 2;
/// Maximum properties an inline object expands before collapsing to `{ … }`.
const INLINE_OBJECT_FIELDS: usize = 6;
/// Maximum branches in `anyOf`/`oneOf` or values in `enum`.
const UNION_LIMIT: usize = 6;

/// One bounded rendering buffer for pretty-printed values and schemas.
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
            Value::Object(schema) if !uses_top(schema) => schema.get("type")?.as_str(),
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
    if uses_top(schema) || !object(schema) {
        return None;
    }
    object_fields(schema, 0, 0)
}
/// Formats an object schema's `properties` as `{a: string, b?: number}` (plus
/// ` closed` when `additionalProperties` is `false`).
fn object_fields(schema: &Map<String, Value>, object_depth: usize, depth: usize) -> Option<String> {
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
        fields.push(format!(
            "{name}{mark}: {}",
            kind(field, object_depth, depth + 1)?
        ));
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
fn kind(schema: &Value, object_depth: usize, depth: usize) -> Option<String> {
    if depth > MAX_DEPTH {
        return None;
    }
    let Value::Object(schema) = schema else {
        return None;
    };
    if uses(schema) {
        return None;
    }
    let union = match (schema.get("anyOf"), schema.get("oneOf")) {
        (Some(branches), None) | (None, Some(branches)) => Some(branches),
        (Some(_), Some(_)) => return None,
        (None, None) => None,
    };
    if let Some(branches) = union {
        if ["type", "enum", "const", "properties", "items"]
            .iter()
            .any(|key| schema.contains_key(*key))
        {
            return None;
        }
        let branches = branches.as_array()?;
        if branches.is_empty() || branches.len() > UNION_LIMIT {
            return None;
        }
        let parts = branches
            .iter()
            .map(|branch| kind(branch, object_depth, depth + 1))
            .collect::<Option<Vec<_>>>()?;
        return Some(parts.join(" | "));
    }
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        let shown = (values.iter())
            .take(UNION_LIMIT)
            .map(|value| serde_json::to_string(value).ok())
            .collect::<Option<Vec<_>>>()?;
        return Some(match values.len() > UNION_LIMIT {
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
        ["array"] => {
            let item = kind(schema.get("items")?, object_depth, depth + 1)?;
            if item.contains(" | ") {
                format!("({item})[]")
            } else {
                format!("{item}[]")
            }
        }
        ["object"] => {
            let inline = object_depth < INLINE_OBJECT_DEPTH
                && schema
                    .get("properties")
                    .and_then(Value::as_object)
                    .is_some_and(|props| !props.is_empty() && props.len() <= INLINE_OBJECT_FIELDS);
            if inline {
                object_fields(schema, object_depth + 1, depth)?
            } else {
                "{ … }".into()
            }
        }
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
/// Whether `schema` uses a construct one line can never show.
fn uses(schema: &Map<String, Value>) -> bool {
    const UNSPOKEN: [&str; 8] = [
        "$ref",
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
/// Top-level tool input/output schemas also cannot be `anyOf`/`oneOf`.
fn uses_top(schema: &Map<String, Value>) -> bool {
    uses(schema) || schema.contains_key("anyOf") || schema.contains_key("oneOf")
}
