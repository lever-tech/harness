//! Serde owns YAML syntax, for the files a user writes: the configuration and
//! a policy. Bounded and strict — duplicate keys, depth, no tags — where logs,
//! wire bodies and runtime frames stay JSON (`json`).
use lh_core::error::{Error, Fact, Result};
use serde::de::DeserializeOwned;
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use serde_yaml::Value;

/// Nesting lh reads: deeper than any setting, shallow enough to refuse.
const DEPTH: usize = 64;
/// A merge key: what `<<: *base` says, which the parser leaves in place.
const MERGE: &str = "<<";
/// Bytes of a parser's reason: room for the fields it expected.
const REASON: usize = 512;

/// A file the user writes: strict YAML, then the typed value with its
/// positions. Its error keeps the parser's reason, which may quote the file:
/// the user's own, without secrets.
pub fn document<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    let (value, merged) = strict(bytes)?;
    // The decoder marks where a field went wrong; a merge key is gone by the
    // time the value holds it, so such a document keeps no positions.
    let parsed = match merged {
        true => serde_yaml::from_value(value),
        false => serde_yaml::from_slice(bytes),
    };
    parsed.map_err(reason)
}

/// The document as a value, merges applied: what `lh config show` reads to
/// say where each setting comes from.
pub fn value(bytes: &[u8]) -> Result<Value> {
    strict(bytes).map(|(value, _)| value)
}

/// A value already read, as `T`: a document lh edited before typing it, so
/// its error carries no position.
pub fn typed<T: DeserializeOwned>(value: Value) -> Result<T> {
    serde_yaml::from_value(value).map_err(reason)
}

/// The parse behind both: the value, and whether it merged anything.
fn strict(bytes: &[u8]) -> Result<(Value, bool)> {
    let mut value: Value = serde_yaml::from_slice(bytes).map_err(reason)?;
    let mut merged = false;
    walk(&value, 1, &mut merged)?;
    if merged {
        value.apply_merge().map_err(reason)?;
    }
    Ok((value, merged))
}

/// Refuse nesting and tags: the settings lh reads are maps, lists and
/// scalars, and a document is not a program. Note what merged anything.
fn walk(value: &Value, depth: usize, merged: &mut bool) -> Result<()> {
    match value {
        Value::Sequence(items) => {
            for item in items {
                walk(item, depth + 1, merged)?;
            }
        }
        Value::Mapping(pairs) => {
            for (key, item) in pairs {
                if key.as_str() == Some(MERGE) {
                    *merged = true;
                }
                walk(key, depth + 1, merged)?;
                walk(item, depth + 1, merged)?;
            }
        }
        Value::Tagged(_) => return Err(Error::new("InvalidYaml").field("tag")),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
    match depth > DEPTH {
        true => Err(Error::new("InvalidYaml").with(Fact::Detail("depth", DEPTH.to_string()))),
        false => Ok(()),
    }
}

/// The parser's position: the name and where it failed, never its message,
/// which can quote the values it read.
fn named(error: &serde_yaml::Error) -> Error {
    let yaml = Error::new("InvalidYaml");
    match error.location() {
        Some(at) => yaml.with(Fact::Line {
            line: at.line(),
            column: at.column(),
        }),
        None => yaml,
    }
}

/// The parser's reason without the position the `Error` carries, cut to
/// what a report shows.
fn reason(error: serde_yaml::Error) -> Error {
    let text = error.to_string();
    let position = match error.location() {
        Some(at) => format!(" at line {} column {}", at.line(), at.column()),
        None => String::new(),
    };
    let text = text.strip_suffix(&position).unwrap_or(&text).to_owned();
    let named = named(&error);
    match text.is_empty() {
        true => named,
        false => {
            let mut cut = text.chars().take(REASON).collect::<String>();
            if text.chars().count() > REASON {
                cut.push('…');
            }
            named.with(Fact::Reason(cut))
        }
    }
}

/// `value` on one line, for `lh config show`: a setting as the file writes
/// it, quoted so an empty string and a `#` stay visible.
pub fn flow(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => match serde_json::to_string(text) {
            Ok(quoted) => quoted,
            Err(_) => format!("{text:?}"),
        },
        Value::Sequence(items) => {
            let items: Vec<String> = items.iter().map(flow).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Mapping(pairs) => {
            let pairs: Vec<String> = (pairs.iter())
                .map(|(key, item)| format!("{}: {}", flow(key), flow(item)))
                .collect();
            format!("{{{}}}", pairs.join(", "))
        }
        Value::Tagged(tagged) => flow(&tagged.value),
    }
}
