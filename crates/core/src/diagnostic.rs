//! Bounded failure evidence. Provider payloads are never diagnostic fields.
use crate::{
    error::{Error, Fact},
    text,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) const MESSAGE_LIMIT: usize = 1024;
pub(crate) const TOKEN_LIMIT: usize = 128;
pub const RECORD_LIMIT: usize = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Recovery {
    Transient,
    Permanent,
    Cancelled,
    Uncertain,
}
impl Recovery {
    pub fn label(self) -> &'static str {
        match self {
            Self::Transient => "transient",
            Self::Permanent => "permanent",
            Self::Cancelled => "cancelled",
            Self::Uncertain => "uncertain",
        }
    }
}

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
    pub fn parse(value: &Value) -> Self {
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

    pub fn valid(&self) -> bool {
        [&self.error_type, &self.code, &self.request_id]
            .into_iter()
            .all(|field| field.as_deref().is_none_or(|v| text::valid(v, TOKEN_LIMIT)))
            && self
                .message
                .as_deref()
                .is_none_or(|v| text::valid(v, MESSAGE_LIMIT))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Diagnostic {
    pub at_unix_ms: u64,
    pub recovery: Recovery,
    pub error: String,
    pub message: String,
    pub provider: Option<Provider>,
    pub persistence_error: Option<String>,
}
impl Diagnostic {
    pub fn of(error: &Error, at_unix_ms: u64) -> Self {
        let provider = error.facts().iter().find_map(|fact| match fact {
            Fact::Provider(provider) => Some(provider.clone()),
            _ => None,
        });
        let status = provider
            .as_ref()
            .map(|p| p.status)
            .or_else(|| {
                error.facts().iter().find_map(|fact| match fact {
                    Fact::Status(status) => Some(*status),
                    _ => None,
                })
            })
            .unwrap_or(0);
        Self {
            at_unix_ms,
            recovery: recovery(error, status),
            error: error.name().into(),
            message: line(&error.to_string(), 2048),
            provider,
            persistence_error: None,
        }
    }

    pub fn valid(&self) -> bool {
        text::valid(&self.error, 64)
            && text::valid(&self.message, 2048)
            && self.provider.as_ref().is_none_or(Provider::valid)
            && self
                .persistence_error
                .as_deref()
                .is_none_or(|v| text::valid(v, 512))
    }

    pub fn summary(&self) -> String {
        format!("{}: {}", self.recovery.label(), self.message)
    }
}

pub fn line(value: &str, limit: usize) -> String {
    let value: String = value.chars().map(text::blank).collect();
    let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
    text::prefix(&value, limit).to_owned()
}

pub fn recovery(error: &Error, status: u16) -> Recovery {
    use Recovery::*;
    match error.name() {
        Error::CANCELLED => Cancelled,
        "LookupFailed"
        | "ConnectFailed"
        | "TransportFailed"
        | "RequestTimeout"
        | "IncompleteStream"
        | Error::EMPTY_RESPONSE => Transient,
        "HttpStatus" if matches!(status, 408 | 425 | 429 | 500..=599) => Transient,
        "ProviderError" => {
            let overload =
                error.facts().iter().any(|fact| match fact {
                    Fact::Provider(provider) => provider
                        .error_type
                        .iter()
                        .chain(&provider.code)
                        .any(|code| {
                            matches!(
                                code.as_str(),
                                "overloaded_error"
                                    | "server_error"
                                    | "rate_limit_error"
                                    | "rate_limit_exceeded"
                                    | "overloaded"
                            )
                        }),
                    _ => false,
                });
            if overload { Transient } else { Permanent }
        }
        _ if error.class() == crate::error::Class::Uncertain => Uncertain,
        _ => Permanent,
    }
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
        let error = Error::new("ProviderError").with(Fact::Provider(provider));
        let record = Diagnostic::of(&error, 7);
        assert_eq!(record.recovery, Recovery::Transient);
        let encoded = serde_json::to_string(&record).unwrap();
        assert!(!encoded.contains("private"));
        assert!(!encoded.contains("credential"));
        assert!(record.valid());
        let provider = Provider {
            message: Some("é".repeat(4000)),
            ..Default::default()
        }
        .sanitized(&[]);
        assert!(provider.message.unwrap().len() <= MESSAGE_LIMIT);
    }
}
