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
/// The header annotations of a tool's input schema, each with the path of
/// the argument it stands on.
pub(super) fn annotations(schema: &Value) -> Result<Vec<Annotation>, Failure> {
    let mut walk = Walk {
        path: Vec::new(),
        names: BTreeSet::new(),
        found: Vec::new(),
        visits: 65536,
        bytes: super::catalog::CATALOG_LIMIT,
    };
    walk.schema(schema, true, 0)?;

    Ok(walk.found)
}

/// One reading of a schema for its annotations, within bounds.
struct Walk {
    /// The property names from the root to the schema being read.
    path: Vec<String>,
    /// The header names found, in lowercase: each may stand once.
    names: BTreeSet<String>,
    found: Vec<Annotation>,
    /// How many schemas may still be read, and how many bytes kept.
    visits: usize,
    bytes: usize,
}

impl Walk {
    /// Reads one schema and those inside it. It is `reachable` when only
    /// `properties` lead to it from the root: then `path` names an
    /// argument a call can hold.
    fn schema(&mut self, schema: &Value, reachable: bool, depth: usize) -> Result<(), Failure> {
        if self.visits == 0 || depth >= 128 {
            return Err(protocol("schema traversal limit"));
        }
        self.visits -= 1;

        let object = match schema {
            Value::Object(object) => object,
            Value::Bool(_) => return Ok(()),
            _ => return Err(protocol("invalid schema location")),
        };
        if let Some(name) = object.get("x-mcp-header") {
            self.annotate(object, name, reachable)?;
        }

        // Only schema-valued keywords are traversed. Defaults, examples,
        // constants, enum values and unknown/vendor keywords are instance data,
        // even when they contain objects that look like routing annotations.
        let inside = depth + 1;
        for (key, value) in object {
            match key.as_str() {
                "properties" | "patternProperties" | "$defs" | "definitions"
                | "dependentSchemas" | "dependencies" => {
                    self.named(key, value, reachable, inside)?;
                }
                "allOf" | "anyOf" | "oneOf" | "prefixItems" => {
                    let schemas = value.as_array();
                    let schemas = schemas.ok_or_else(|| protocol("invalid schema location"))?;

                    self.each(schemas, inside)?;
                }
                "items" => match value {
                    Value::Array(schemas) => self.each(schemas, inside)?,
                    one => self.schema(one, false, inside)?,
                },
                "additionalItems"
                | "additionalProperties"
                | "contains"
                | "unevaluatedItems"
                | "unevaluatedProperties"
                | "propertyNames"
                | "not"
                | "if"
                | "then"
                | "else"
                | "contentSchema" => self.schema(value, false, inside)?,
                _ => {}
            }
        }

        Ok(())
    }

    /// Reads schemas that no argument path leads to.
    fn each(&mut self, schemas: &[Value], depth: usize) -> Result<(), Failure> {
        for schema in schemas {
            self.schema(schema, false, depth)?;
        }

        Ok(())
    }

    /// Reads the schemas the keyword `key` holds by name. Those of
    /// `properties` are one step further along the path.
    fn named(
        &mut self,
        key: &str,
        value: &Value,
        reachable: bool,
        depth: usize,
    ) -> Result<(), Failure> {
        let schemas = value.as_object();
        let schemas = schemas.ok_or_else(|| protocol("invalid schema location"))?;
        let reachable = reachable && key == "properties";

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

            if reachable {
                self.path.push(name.clone());
            }
            self.schema(schema, reachable, depth)?;
            if reachable {
                self.path.pop();
            }
        }

        Ok(())
    }

    /// Keeps the annotation `name` of the schema `object`, which must
    /// stand on an argument of a plain type, under a name not used before.
    fn annotate(
        &mut self,
        object: &Map<String, Value>,
        name: &Value,
        reachable: bool,
    ) -> Result<(), Failure> {
        let invalid = || protocol("invalid header annotation");
        let name = name.as_str().ok_or_else(invalid)?;
        let kind = object.get("type").and_then(Value::as_str).unwrap_or("");

        let valid = reachable
            && !self.path.is_empty()
            && mcp_header_name(name)
            && matches!(kind, "string" | "integer" | "boolean")
            && self.names.insert(name.to_ascii_lowercase());
        if !valid {
            return Err(invalid());
        }

        let bytes = self.path.iter().map(String::len).sum::<usize>() + name.len() + kind.len();
        if bytes > self.bytes {
            return Err(protocol("routing allocation limit"));
        }
        self.bytes -= bytes;

        self.found.push(Annotation {
            path: self.path.clone(),
            name: name.into(),
            kind: kind.into(),
        });

        Ok(())
    }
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
