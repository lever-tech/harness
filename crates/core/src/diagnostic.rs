//! Bounded failure evidence. Provider payloads are never diagnostic fields.
use crate::text;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) const MESSAGE_LIMIT: usize = 1024;
pub(crate) const TOKEN_LIMIT: usize = 128;

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    pub status: u16,
    pub error_type: Option<String>,
    pub code: Option<String>,
    pub request_id: Option<String>,
    pub message: Option<String>,
}
impl Provider {
    pub(crate) fn parse(value: &Value) -> Self {
        let error = value.get("error").filter(|v| !v.is_null()).unwrap_or(value);
        let string = |name| error.get(name).and_then(Value::as_str).map(str::to_owned);
        Self {
            error_type: string("type"),
            code: string("code"),
            request_id: value
                .get("request_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            message: error
                .as_str()
                .map(str::to_owned)
                .or_else(|| string("message")),
            ..Self::default()
        }
    }

    /// Redact before clipping: clipping first could expose a credential's prefix.
    pub fn sanitized(mut self, secrets: &[&str]) -> Self {
        for (field, limit) in [
            (&mut self.message, MESSAGE_LIMIT),
            (&mut self.error_type, TOKEN_LIMIT),
            (&mut self.code, TOKEN_LIMIT),
            (&mut self.request_id, TOKEN_LIMIT),
        ] {
            if let Some(value) = field {
                for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
                    *value = value.replace(secret, "[redacted]");
                }
                *value = line(value, limit);
            }
        }
        self
    }

    pub(crate) fn valid(&self) -> bool {
        [&self.error_type, &self.code, &self.request_id]
            .into_iter()
            .all(|field| field.as_deref().is_none_or(|v| text::valid(v, TOKEN_LIMIT)))
            && self
                .message
                .as_deref()
                .is_none_or(|v| text::valid(v, MESSAGE_LIMIT))
    }
}

pub(crate) fn line(value: &str, limit: usize) -> String {
    let value: String = value.chars().map(text::blank).collect();
    let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
    text::prefix(&value, limit).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn provider_evidence_is_allowlisted_redacted_before_clipping_and_bounded() {
        let secret = "credential".repeat(200);
        let provider = Provider::parse(&json!({"error":{"type":"overloaded_error",
            "code":"busy", "message":format!("{secret}\ntry later"), "payload":"private"},
            "request_id":"req-7", "input":"private"}))
        .sanitized(&[&secret]);
        assert_eq!(provider.message.as_deref(), Some("[redacted] try later"));
        assert_eq!(provider.code.as_deref(), Some("busy"));
        let encoded = serde_json::to_string(&provider).unwrap();
        assert!(!encoded.contains("private"));
        assert!(!encoded.contains("credential"));
        let provider = Provider {
            message: Some("é".repeat(4000)),
            ..Default::default()
        }
        .sanitized(&[]);
        assert!(provider.message.unwrap().len() <= MESSAGE_LIMIT);
    }
}
