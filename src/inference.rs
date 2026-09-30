//! Preparation failures are distinct from attempts with provisional response data.
use crate::{
    auth,
    cancel::{self, Flag},
    chat,
    config::{self, Config, Wire},
    conversation::{self, Message, ModelResult},
    credentials,
    error::{Error, Result},
    http::{Client, Exchange, Request},
    responses, tui_config,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};
use std::{os::unix::ffi::OsStrExt, path::Path};

pub struct Attempt {
    pub result: Result<ModelResult>,
    pub content: String,
    pub status: u16,
}
/// Which stream a partial token belongs to. Reasoning is display-only: it is
/// never recorded in the session or replayed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    Content,
    Reasoning,
}
enum Decoder {
    Chat(chat::Decoder),
    Responses(responses::Decoder),
}
impl Decoder {
    fn content(&self) -> &str {
        match self {
            Self::Chat(d) => d.content(),
            Self::Responses(d) => d.content(),
        }
    }
    fn reasoning(&self) -> &str {
        match self {
            Self::Chat(d) => d.reasoning(),
            Self::Responses(d) => d.reasoning(),
        }
    }
    fn feed(&mut self, bytes: &[u8]) -> Result<()> {
        match self {
            Self::Chat(d) => d.feed(bytes),
            Self::Responses(d) => d.feed(bytes),
        }
    }
    fn result(&self) -> Result<ModelResult> {
        match self {
            Self::Chat(d) => d.result(),
            Self::Responses(d) => d.result(),
        }
    }
}
pub fn perform(
    cfg: &Config,
    client: &Client,
    messages: &[Message],
    tools: bool,
    session: Option<&Path>,
    flag: &Flag,
    emit: &mut dyn FnMut(Channel, &str) -> Result<()>,
) -> Result<Attempt> {
    conversation::validate(messages)?;
    let body = match cfg.wire {
        Wire::ChatCompletions => chat::request(
            &cfg.model,
            messages,
            tools,
            cfg.max_tokens.unwrap_or(4096),
            cfg.extra_body.as_ref(),
            cfg.reasoning_effort,
        )?,
        Wire::OpenaiResponses => responses::request(
            &cfg.model,
            messages,
            tools,
            cfg.max_tokens,
            cfg.extra_body.as_ref(),
            cfg.reasoning_effort,
        )?,
    };
    let mut headers = if let Some(path) = &cfg.auth_dir {
        auth::credential(client, path, flag)?.headers("text/event-stream")
    } else {
        let mut headers = vec![("accept".into(), "text/event-stream".into())];
        if let Some(name) = &cfg.credential {
            let store =
                credentials::Store::open(&tui_config::Paths::discover()?.credentials, false, flag)
                    .map_err(|error| {
                        if error.name() == "FileNotFound" {
                            Error::new("MissingCredential")
                        } else {
                            error
                        }
                    })?;
            let key = store.key(name)?;
            let origin = store.endpoint(name)?;
            if !config::same_origin(&origin, &cfg.endpoint)? {
                return Err(Error::new("CredentialEndpointMismatch"));
            }
            headers.push(("authorization".into(), format!("Bearer {key}")));
        } else if let Some(name) = &cfg.api_key_env {
            let key = std::env::var(name).map_err(|_| Error::new("MissingCredential"))?;
            auth::token(&key)?;
            headers.push(("authorization".into(), format!("Bearer {key}")));
        }
        headers
    };
    if let Some(value) = session.and_then(|path| session_header(&cfg.endpoint, path)) {
        headers.push(("x-opencode-session".into(), value));
    }
    // A retry re-sends the whole request. It is only safe before any token has
    // reached the caller: once a delta is emitted, a second attempt would
    // duplicate output, so retries stop there. Attempts share one prepared body
    // and header set; only the response state is rebuilt.
    let mut attempt = 0u32;
    loop {
        let mut decoder = match cfg.wire {
            Wire::ChatCompletions => Decoder::Chat(chat::Decoder::default()),
            Wire::OpenaiResponses => Decoder::Responses(responses::Decoder::default()),
        };
        let mut exchange = Exchange::default();
        let result = client
            .transfer(
                &cfg.endpoint,
                Request {
                    body: body.clone(),
                    headers: &headers,
                    timeout_ms: cfg.request_timeout_ms,
                    ..Request::default()
                },
                flag,
                &mut exchange,
                &mut |bytes| {
                    cancel::check(flag)?;
                    let content = decoder.content().len();
                    let reasoning = decoder.reasoning().len();
                    decoder.feed(bytes)?;
                    if decoder.reasoning().len() > reasoning {
                        emit(Channel::Reasoning, &decoder.reasoning()[reasoning..])?;
                    }
                    if decoder.content().len() > content {
                        emit(Channel::Content, &decoder.content()[content..])?;
                    }
                    Ok(())
                },
            )
            .and_then(|()| decoder.result())
            .and_then(|result| {
                if !tools && !result.message.tool_calls.is_empty() {
                    Err(Error::new("UnexpectedToolCall"))
                } else {
                    Ok(result)
                }
            });
        let result = if cancel::check(flag).is_err() {
            Err(Error::new("Canceled"))
        } else {
            result
        };
        let retryable = result.is_err()
            && attempt < cfg.retry_max
            && decoder.content().is_empty()
            && decoder.reasoning().is_empty()
            && retryable_error(result.as_ref().err().unwrap(), exchange.status);
        if !retryable {
            let content = if result.is_err() {
                decoder.content().into()
            } else {
                String::new()
            };
            return Ok(Attempt {
                result,
                content,
                status: exchange.status,
            });
        }
        // Back off with a growing delay, bounded per step and interruptible.
        cancel::sleep(flag, backoff(cfg.retry_base_ms, cfg.retry_max_ms, attempt))?;
        attempt += 1;
    }
}

/// OpenCode routes and caches by a per-conversation ID and asks clients to send
/// one. The value hashes the session path: stable across turns, it does not
/// contain the path, and no other origin receives it.
fn session_header(endpoint: &str, session: &Path) -> Option<String> {
    let url = url::Url::parse(endpoint).ok()?;
    (url.scheme() == "https" && url.host_str() == Some("opencode.ai"))
        .then(|| URL_SAFE_NO_PAD.encode(Sha256::digest(session.as_os_str().as_bytes())))
}

/// Only transport faults, truncated streams, and explicitly retryable HTTP
/// statuses are repeated. Protocol, validation, semantic incompleteness, and
/// authorization failures are never retried.
fn retryable_error(error: &Error, status: u16) -> bool {
    match error.name() {
        "TransportFailed" | "RequestTimeout" | "IncompleteStream" => true,
        "HttpStatus" => crate::http::retryable_status(status),
        _ => false,
    }
}

/// Exponential backoff for the given zero-based attempt: `base * 2^attempt`,
/// saturating at `ceiling`.
fn backoff(base_ms: u32, ceiling_ms: u32, attempt: u32) -> std::time::Duration {
    let shift = attempt.min(16);
    let delay = (base_ms as u64).saturating_mul(1u64 << shift);
    std::time::Duration::from_millis(delay.min(ceiling_ms as u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn session_header_goes_only_to_opencode() {
        let path = Path::new("/home/user/private-project/session-001");
        let go = "https://opencode.ai/zen/go/v1/chat/completions";
        let value = session_header(go, path).unwrap();
        assert_eq!(value.len(), 43);
        assert!(!value.contains("private-project"));
        assert_eq!(session_header(go, path), Some(value.clone()));
        assert_ne!(session_header(go, Path::new("/other")), Some(value));
        for other in [
            "http://opencode.ai/zen/go/v1/chat/completions",
            "https://api.opencode.ai/v1/chat/completions",
            "https://opencode.ai.example.com/v1/chat/completions",
            "https://openrouter.ai/api/v1/chat/completions",
            "http://127.0.0.1:8080/v1/chat/completions",
        ] {
            assert_eq!(session_header(other, path), None, "{other}");
        }
    }
    #[test]
    fn backoff_grows_exponentially_and_saturates() {
        assert_eq!(
            backoff(500, 8_000, 0),
            std::time::Duration::from_millis(500)
        );
        assert_eq!(
            backoff(500, 8_000, 1),
            std::time::Duration::from_millis(1_000)
        );
        assert_eq!(
            backoff(500, 8_000, 2),
            std::time::Duration::from_millis(2_000)
        );
        assert_eq!(
            backoff(500, 8_000, 3),
            std::time::Duration::from_millis(4_000)
        );
        // The fifth step would be 16s; the ceiling clamps it.
        assert_eq!(
            backoff(500, 8_000, 4),
            std::time::Duration::from_millis(8_000)
        );
        assert_eq!(
            backoff(500, 8_000, 32),
            std::time::Duration::from_millis(8_000)
        );
        // A huge base still cannot overflow.
        assert_eq!(
            backoff(u32::MAX, 600_000, 16),
            std::time::Duration::from_millis(600_000)
        );
    }
    #[test]
    fn only_transient_faults_repeat() {
        for (name, status, expected) in [
            ("TransportFailed", 0, true),
            ("RequestTimeout", 0, true),
            ("IncompleteStream", 0, true),
            ("IncompleteResponse", 0, false),
            ("HttpStatus", 503, true),
            ("HttpStatus", 429, true),
            ("HttpStatus", 408, true),
            ("HttpStatus", 400, false),
            ("HttpStatus", 401, false),
            ("HttpStatus", 404, false),
            ("HttpStatus", 200, false),
            ("ProviderError", 0, false),
            ("InvalidStream", 0, false),
            ("Canceled", 0, false),
            ("UnexpectedToolCall", 0, false),
        ] {
            assert_eq!(
                retryable_error(&Error::new(name), status),
                expected,
                "{name}/{status}"
            );
        }
    }
}
