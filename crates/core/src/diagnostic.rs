//! Bounded failure evidence. Provider payloads are never diagnostic fields.
use crate::text;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) const MESSAGE_LIMIT: usize = 1024;
pub(crate) const TOKEN_LIMIT: usize = 128;

/// Normalized failure class extracted from provider error envelopes, shared
/// across HTTP error bodies and streamed SSE error frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderKind {
    Overflow,
    Quota,
    Rejected,
    Transient,
}

/// HTTP statuses whose `Retry-After` header informs retry backoff.
pub fn honors_retry_after(status: u16) -> bool {
    matches!(status, 429 | 500..=599)
}

/// What a provider said of a failure, and the HTTP status of the response
/// it said it in: 0 until [`Provider::within`] names the response.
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
    /// What an error body or a streamed error frame says, of no response yet.
    pub fn parse(value: &Value) -> Self {
        // Google surfaces may wrap an error object in a 1-element array.
        let root = value
            .as_array()
            .and_then(|items| items.first())
            .unwrap_or(value);
        let error = root.get("error").filter(|v| !v.is_null()).unwrap_or(root);
        let string = |name| error.get(name).and_then(Value::as_str).map(str::to_owned);
        let code = error.get("code").and_then(|v| match v {
            Value::String(text) => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        });
        Self {
            error_type: string("type").or_else(|| string("status")),
            code,
            request_id: root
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

    /// The evidence as the response of `status` carried it, under the request
    /// id of its head where it has one. It is classified only from here on,
    /// so no class is read off a status the evidence does not hold.
    pub fn within(mut self, status: u16, request_id: Option<String>) -> Self {
        self.status = status;
        self.request_id = request_id.or(self.request_id);
        self
    }

    /// Classifies structured provider evidence uniformly across HTTP and SSE
    /// error paths so overflow, quota depletion, and final rejections are
    /// never retried blindly.
    pub fn kind(&self) -> Option<ProviderKind> {
        let status = self.status;
        if self.is_overflow() {
            return Some(ProviderKind::Overflow);
        }

        let code = self
            .code
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let kind = self
            .error_type
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let lower = self
            .message
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let tag_in =
            |names: &[&str]| names.contains(&code.as_str()) || names.contains(&kind.as_str());

        if status == 402
            || tag_in(&[
                "402",
                "billing_error",
                "billing_hard_limit_reached",
                "credit_balance_too_low",
                "insufficient_quota",
                "payment_required",
                "quota_exceeded",
            ])
            || (status == 429
                && [
                    "insufficient_quota",
                    "exceeded your current quota",
                    "credit balance is too low",
                    "monthly spend",
                    "spending limit",
                    "billing hard limit",
                ]
                .iter()
                .any(|cue| lower.contains(cue)))
        {
            return Some(ProviderKind::Quota);
        }

        if tag_in(&[
            "400",
            "401",
            "403",
            "404",
            "authentication",
            "authentication_error",
            "failed_precondition",
            "invalid_api_key",
            "invalid_argument",
            "invalid_request",
            "invalid_request_error",
            "missing_thought_signature",
            "model_not_found",
            "not_found",
            "not_found_error",
            "parameter_unknown",
            "permission_denied",
            "permission_error",
            "unauthenticated",
        ]) {
            return Some(ProviderKind::Rejected);
        }

        if tag_in(&[
            "500",
            "502",
            "503",
            "504",
            "529",
            "api_error",
            "deadline_exceeded",
            "gateway_timeout",
            "overloaded_error",
            "policy_capacity_unavailable",
            "rate_limit_error",
            "rate_limit_exceeded",
            "server_error",
            "server_is_overloaded",
            "service_unavailable",
            "slow_down",
            "too_many_requests",
            "unavailable",
        ]) {
            return Some(ProviderKind::Transient);
        }

        None
    }

    /// True when this provider diagnostic describes context-window overflow.
    pub fn is_overflow(&self) -> bool {
        let status = self.status;
        let code = self
            .code
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let kind = self
            .error_type
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if matches!(
            code.as_str(),
            "context_length_exceeded" | "model_context_window_exceeded"
        ) || matches!(
            kind.as_str(),
            "context_length_exceeded" | "model_context_window_exceeded"
        ) {
            return true;
        }

        let eligible = status == 0 || status == 200 || matches!(status, 400 | 413 | 422);
        if !eligible {
            return false;
        }

        let lower = self
            .message
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let context = lower.contains("context")
            && ["length", "window", "exceed", "too long"]
                .iter()
                .any(|word| lower.contains(word));
        let prompt = lower.contains("prompt is too long")
            || (lower.contains("token count") && lower.contains("exceeds the maximum"));

        context || prompt
    }

    /// Redact before clipping: clipping first could expose a credential's prefix.
    pub fn sanitized(mut self, secrets: &[&str]) -> Self {
        for (field, limit) in [
            (&mut self.message, MESSAGE_LIMIT),
            (&mut self.error_type, TOKEN_LIMIT),
            (&mut self.code, TOKEN_LIMIT),
            (&mut self.request_id, TOKEN_LIMIT),
        ] {
            // What is left with nothing to show was not said: an empty field
            // is one `valid` refuses, and the error it is a fact of with it.
            *field = field
                .take()
                .map(|mut value| {
                    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
                        value = value.replace(secret, "[redacted]");
                    }
                    line(&value, limit)
                })
                .filter(|value| !value.is_empty());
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

    #[test]
    fn a_field_with_nothing_to_show_is_left_out_and_the_rest_stays_valid() {
        let provider = Provider {
            status: 500,
            code: Some("\t".into()),
            message: Some(" \n ".into()),
            request_id: Some("req-7".into()),
            ..Default::default()
        }
        .sanitized(&[]);
        assert_eq!(
            (provider.code.as_deref(), provider.message.as_deref()),
            (None, None)
        );
        assert_eq!(provider.request_id.as_deref(), Some("req-7"));
        assert!(provider.valid());
    }

    #[test]
    fn array_wrapped_provider_errors_keep_their_status_and_message() {
        let google = json!([{
            "error": {
                "code": 400,
                "message": "Function call is missing a thought_signature.",
                "status": "INVALID_ARGUMENT"
            }
        }]);
        let provider = Provider::parse(&google);
        assert_eq!(provider.error_type.as_deref(), Some("INVALID_ARGUMENT"));
        assert_eq!(provider.code.as_deref(), Some("400"));
        assert_eq!(
            provider.message.as_deref(),
            Some("Function call is missing a thought_signature.")
        );
    }

    #[test]
    fn provider_kind_classifies_overflow_quota_rejected_and_transient_uniformly() {
        let quota_429 = Provider::parse(&json!({
            "error": {"type": "insufficient_quota", "code": "insufficient_quota", "message": "You exceeded your current quota"}
        }));
        assert_eq!(
            quota_429.clone().within(429, None).kind(),
            Some(ProviderKind::Quota)
        );

        let throttle_429 = Provider::parse(&json!({
            "error": {"type": "rate_limit_error", "message": "Too many requests"}
        }));
        assert_eq!(
            throttle_429.clone().within(429, None).kind(),
            Some(ProviderKind::Transient)
        );

        let openrouter_402 = Provider::parse(&json!({
            "error": {"code": 402, "message": "Insufficient credits"}
        }));
        assert_eq!(openrouter_402.code.as_deref(), Some("402"));
        assert_eq!(
            openrouter_402.clone().within(200, None).kind(),
            Some(ProviderKind::Quota)
        );

        let sse_overflow = Provider::parse(&json!({
            "error": {"type": "invalid_request_error", "message": "prompt is too long: 210000 tokens > 200000 maximum"}
        }));
        assert_eq!(
            sse_overflow.clone().within(200, None).kind(),
            Some(ProviderKind::Overflow)
        );
        assert!(sse_overflow.is_overflow());

        let sse_rejected = Provider::parse(&json!({
            "error": {"type": "authentication_error", "message": "invalid x-api-key"}
        }));
        assert_eq!(
            sse_rejected.clone().within(200, None).kind(),
            Some(ProviderKind::Rejected)
        );

        assert!(honors_retry_after(429));
        assert!(honors_retry_after(503));
        assert!(honors_retry_after(529));
        assert!(!honors_retry_after(400));
        assert!(!honors_retry_after(402));
    }
}
