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
/// Maximum schema nodes visited when building one signature.
const NODE_LIMIT: usize = 64;
/// Maximum rendered bytes for a one-line signature; larger schemas fall back to JSON.
const SIGNATURE_LIMIT: usize = 4096;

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
    let mut budget = NODE_LIMIT;
    let out = object_fields(schema, 0, 0, &mut budget)?;
    (out.len() <= SIGNATURE_LIMIT).then_some(out)
}
/// Formats an object schema's `properties` as `{a: string, b?: number}` (plus
/// ` closed` when `additionalProperties` is `false`).
fn object_fields(
    schema: &Map<String, Value>,
    object_depth: usize,
    depth: usize,
    budget: &mut usize,
) -> Option<String> {
    if *budget == 0 {
        return None;
    }
    *budget -= 1;
    let required: BTreeSet<&str> = (schema.get("required").and_then(Value::as_array))
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut fields = Vec::new();
    let mut bytes = 2usize;
    for (name, field) in (schema.get("properties").and_then(Value::as_object))
        .into_iter()
        .flatten()
    {
        let mark = match required.contains(name.as_str()) {
            true => "",
            false => "?",
        };
        let (rendered, _) = kind(field, object_depth, depth + 1, budget)?;
        let entry = format!("{name}{mark}: {rendered}");
        bytes = bytes.saturating_add(entry.len() + 2);
        if bytes > SIGNATURE_LIMIT {
            return None;
        }
        fields.push(entry);
    }
    let mut out = format!("{{{}}}", fields.join(", "));
    if schema.get("additionalProperties") == Some(&Value::Bool(false)) {
        out.push_str(" closed");
    }
    (out.len() <= SIGNATURE_LIMIT).then_some(out)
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
/// The type of one field, as one line, plus whether its top-level form needs
/// parentheses when placed inside `[]`; `None` when one line cannot say it.
fn kind(
    schema: &Value,
    object_depth: usize,
    depth: usize,
    budget: &mut usize,
) -> Option<(String, bool)> {
    if depth > MAX_DEPTH || *budget == 0 {
        return None;
    }
    *budget -= 1;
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
        const SIBLINGS: [&str; 8] = [
            "type",
            "enum",
            "const",
            "properties",
            "items",
            "required",
            "additionalProperties",
            "format",
        ];
        if SIBLINGS.iter().any(|key| schema.contains_key(*key)) {
            return None;
        }
        let branches = branches.as_array()?;
        if branches.is_empty() || branches.len() > UNION_LIMIT {
            return None;
        }
        let mut parts = Vec::with_capacity(branches.len());
        let mut single_group = false;
        let mut bytes = 0usize;
        for branch in branches {
            let (part, group) = kind(branch, object_depth, depth + 1, budget)?;
            bytes = bytes.saturating_add(part.len() + 3);
            if bytes > SIGNATURE_LIMIT {
                return None;
            }
            single_group = group;
            parts.push(part);
        }
        let group = parts.len() > 1 || single_group;
        let out = parts.join(" | ");
        return (out.len() <= SIGNATURE_LIMIT).then_some((out, group));
    }
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        let shown = (values.iter())
            .take(UNION_LIMIT)
            .map(|value| serde_json::to_string(value).ok())
            .collect::<Option<Vec<_>>>()?;
        let out = match values.len() > UNION_LIMIT {
            true => format!("{} | …", shown.join(" | ")),
            false => shown.join(" | "),
        };
        let group = values.len() > 1;
        return (out.len() <= SIGNATURE_LIMIT).then_some((out, group));
    }
    if let Some(value) = schema.get("const") {
        let out = serde_json::to_string(value).ok()?;
        return (out.len() <= SIGNATURE_LIMIT).then_some((out, false));
    }
    let types = match schema.get("type")? {
        Value::String(one) => vec![one.as_str()],
        Value::Array(many) => (many.iter())
            .map(Value::as_str)
            .collect::<Option<Vec<_>>>()?,
        _ => return None,
    };
    let (shown, group) = match types.as_slice() {
        ["array"] => {
            let (item, group) = kind(schema.get("items")?, object_depth, depth + 1, budget)?;
            let out = match group {
                true => format!("({item})[]"),
                false => format!("{item}[]"),
            };
            (out, false)
        }
        ["object"] => {
            let closed = schema.get("additionalProperties") == Some(&Value::Bool(false));
            let props = schema.get("properties").and_then(Value::as_object);
            let inline = object_depth < INLINE_OBJECT_DEPTH
                && match props {
                    Some(props) => {
                        props.len() <= INLINE_OBJECT_FIELDS && (!props.is_empty() || closed)
                    }
                    None => closed,
                };
            if inline {
                (
                    object_fields(schema, object_depth + 1, depth, budget)?,
                    closed,
                )
            } else {
                ("{ … }".into(), false)
            }
        }
        types => (
            (types.iter())
                .map(|name| name.to_string())
                .collect::<Vec<_>>()
                .join(" | "),
            types.len() > 1,
        ),
    };
    // A format narrows a scalar further, as `string(date-time)`. An array or
    // an object has its shape already: a format there is no one-line fact.
    let format = schema.get("format").and_then(Value::as_str);
    let plain = !types.iter().any(|name| matches!(*name, "array" | "object"));
    let out = match (format, plain) {
        (Some(format), true) => format!("{shown}({format})"),
        _ => shown,
    };
    (out.len() <= SIGNATURE_LIMIT).then_some((out, group))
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
