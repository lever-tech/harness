//! Schema-directed request routing, never result shaping.
use super::http::protocol;
use super::{BTreeSet, Failure, Map, Value};
use lh_config::layer::mcp_header_name;
use lh_core::base64;

pub(super) fn header_value(value: &str) -> String {
    if value.trim() == value
        && value.bytes().all(|b| b == b'\t' || (32..127).contains(&b))
        && !(value.starts_with("=?base64?") && value.ends_with("?="))
    {
        value.into()
    } else {
        format!("=?base64?{}?=", base64::standard(value.as_bytes()))
    }
}
pub(super) struct Annotation {
    path: Vec<String>,
    name: String,
    kind: String,
}
pub(super) fn annotations(schema: &Value) -> Result<Vec<Annotation>, Failure> {
    fn walk(
        schema: &Value,
        path: &mut Vec<String>,
        reachable: bool,
        names: &mut BTreeSet<String>,
        out: &mut Vec<Annotation>,
        budget: &mut (usize, usize),
        depth: usize,
    ) -> Result<(), Failure> {
        if budget.0 == 0 || depth >= 128 {
            return Err(protocol("schema traversal limit"));
        }
        budget.0 -= 1;
        let object = match schema {
            Value::Object(object) => object,
            Value::Bool(_) => return Ok(()),
            _ => return Err(protocol("invalid schema location")),
        };
        if let Some(name) = object.get("x-mcp-header") {
            let name = name
                .as_str()
                .ok_or_else(|| protocol("invalid header annotation"))?;
            let kind = object.get("type").and_then(Value::as_str).unwrap_or("");
            if !reachable
                || path.is_empty()
                || !mcp_header_name(name)
                || !matches!(kind, "string" | "integer" | "boolean")
                || !names.insert(name.to_ascii_lowercase())
            {
                return Err(protocol("invalid header annotation"));
            }
            let bytes = path.iter().map(String::len).sum::<usize>() + name.len() + kind.len();
            if bytes > budget.1 {
                return Err(protocol("routing allocation limit"));
            }
            budget.1 -= bytes;
            out.push(Annotation {
                path: path.clone(),
                name: name.into(),
                kind: kind.into(),
            });
        }
        // Only schema-valued keywords are traversed. Defaults, examples,
        // constants, enum values and unknown/vendor keywords are instance data,
        // even when they contain objects that look like routing annotations.
        for (key, value) in object {
            match key.as_str() {
                "properties" | "patternProperties" | "$defs" | "definitions"
                | "dependentSchemas" | "dependencies" => {
                    let schemas = value
                        .as_object()
                        .ok_or_else(|| protocol("invalid schema location"))?;
                    for (name, schema) in schemas {
                        // Draft-07 property dependencies are names, not schemas.
                        if key == "dependencies"
                            && let Value::Array(names) = schema
                        {
                            if !names.iter().all(Value::is_string) {
                                return Err(protocol("invalid schema location"));
                            }
                            continue;
                        }
                        let reachable = reachable && key == "properties";
                        if reachable {
                            path.push(name.clone());
                        }
                        walk(schema, path, reachable, names, out, budget, depth + 1)?;
                        if reachable {
                            path.pop();
                        }
                    }
                }
                "allOf" | "anyOf" | "oneOf" | "prefixItems" => {
                    let schemas = value
                        .as_array()
                        .ok_or_else(|| protocol("invalid schema location"))?;
                    for schema in schemas {
                        walk(schema, path, false, names, out, budget, depth + 1)?;
                    }
                }
                "items" if value.is_array() => {
                    for schema in value.as_array().expect("array checked") {
                        walk(schema, path, false, names, out, budget, depth + 1)?;
                    }
                }
                "items"
                | "additionalItems"
                | "additionalProperties"
                | "contains"
                | "unevaluatedItems"
                | "unevaluatedProperties"
                | "propertyNames"
                | "not"
                | "if"
                | "then"
                | "else"
                | "contentSchema" => {
                    walk(value, path, false, names, out, budget, depth + 1)?;
                }
                _ => {}
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(
        schema,
        &mut Vec::new(),
        true,
        &mut BTreeSet::new(),
        &mut out,
        &mut (65536, super::catalog::CATALOG_LIMIT),
        0,
    )?;
    Ok(out)
}
/// Collisions fail even when an annotated optional argument is absent.
pub(super) fn validate(
    annotations: &[Annotation],
    headers: &[(String, String)],
) -> Result<(), Failure> {
    for annotation in annotations {
        let name = format!("mcp-param-{}", annotation.name);
        if headers
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case(&name))
        {
            return Err(protocol("static and parameter headers collide"));
        }
    }
    Ok(())
}

pub(super) fn parameter_headers(
    annotations: &[Annotation],
    arguments: &Map<String, Value>,
) -> Result<Vec<(String, String)>, Failure> {
    let root = Value::Object(arguments.clone());
    let mut headers = Vec::new();
    for annotation in annotations {
        let mut value = &root;
        for part in &annotation.path {
            value = value.get(part).unwrap_or(&Value::Null);
        }
        let text = match (annotation.kind.as_str(), value) {
            (_, Value::Null) => continue,
            ("string", Value::String(text)) => text.clone(),
            ("boolean", Value::Bool(value)) => value.to_string(),
            ("integer", Value::Number(n)) => {
                let n = n
                    .as_f64()
                    .filter(|n| {
                        n.is_finite() && n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0
                    })
                    .ok_or_else(|| protocol("unsafe routing integer"))?;
                (n as i64).to_string()
            }
            _ => return Err(protocol("routing argument type mismatch")),
        };
        headers.push((
            format!("mcp-param-{}", annotation.name),
            header_value(&text),
        ));
    }
    Ok(headers)
}

pub(super) fn bytes(annotations: &[Annotation]) -> usize {
    annotations
        .iter()
        .map(|a| a.path.iter().map(String::len).sum::<usize>() + a.name.len() + a.kind.len())
        .sum()
}

#[cfg(test)]
#[path = "tests/routing.rs"]
mod tests;
