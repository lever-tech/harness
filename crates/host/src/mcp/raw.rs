//! Exact tool results alongside the existing decoded protocol and catalog.
use super::*;
use serde_json::value::RawValue;

impl Servers {
    /// Calls a tool without reserializing any bytes of its result.
    pub fn call_raw(
        &self,
        name: &str,
        launch: &Launch,
        (tool, arguments): (&str, &Map<String, Value>),
        until: (Instant, &Flag),
    ) -> Result<Box<RawValue>, Failure> {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        let server = self.ready(&mut running, name, launch, until)?;
        server.request(
            "tools/call",
            json!({"name":tool,"arguments":arguments}),
            until,
        )?;
        server
            .raw_reply
            .take()
            .ok_or_else(|| Failure::Failed("it sent no result".into()))
    }
}

pub(super) fn replies(bytes: &[u8]) -> Vec<(Value, Box<RawValue>)> {
    let messages: Vec<Box<RawValue>> = if bytes.trim_ascii_start().starts_with(b"[") {
        serde_json::from_slice(bytes).unwrap_or_default()
    } else {
        serde_json::from_slice(bytes).into_iter().collect()
    };
    messages
        .into_iter()
        .filter_map(|message| {
            let mut fields: BTreeMap<String, Box<RawValue>> =
                serde_json::from_str(message.get()).ok()?;
            let id = serde_json::from_str(fields.get("id")?.get()).ok()?;
            Some((id, fields.remove("result")?))
        })
        .collect()
}

/// A bounded pretty view that never converts JSON numbers to machine numbers.
pub fn pretty(raw: &RawValue) -> String {
    let mut out = Render::default();
    pretty_into(&mut out, raw, 0);
    out.finish()
}

fn pretty_into(out: &mut Render, raw: &RawValue, depth: usize) {
    if out.full() {
        return;
    }
    let object = raw.get().starts_with('{');
    let entries: Vec<_> = if object {
        let fields: BTreeMap<String, &RawValue> =
            serde_json::from_str(raw.get()).expect("validated object");
        fields
            .into_iter()
            .map(|(key, value)| (Some(key), value))
            .collect()
    } else if raw.get().starts_with('[') {
        let values: Vec<&RawValue> = serde_json::from_str(raw.get()).expect("validated array");
        values.into_iter().map(|value| (None, value)).collect()
    } else {
        out.text(raw.get());
        return;
    };
    out.text(if object { "{" } else { "[" });
    for (index, (key, value)) in entries.iter().enumerate() {
        if out.full() {
            break;
        }
        out.text(if index == 0 { "\n" } else { ",\n" });
        out.text(&"  ".repeat(depth + 1));
        if let Some(key) = key {
            out.text(&serde_json::to_string(key).expect("JSON key"));
            out.text(": ");
        }
        pretty_into(out, value, depth + 1);
    }
    if !entries.is_empty() {
        out.text("\n");
        out.text(&"  ".repeat(depth));
    }
    out.text(if object { "}" } else { "]" });
}
