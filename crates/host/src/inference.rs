//! Provider authentication and backend-specific routing headers.
use crate::auth;
use lh_core::model::Wire;

/// What a request of `wire` to the backend at HTTPS host `backend` carries besides its
/// body: the stream it accepts, `key`, and that backend's own headers for `session` and the
/// run's routing token.
pub fn headers(
    wire: Wire,
    backend: Option<&str>,
    key: Option<&str>,
    session: &str,
    affinity: Option<&str>,
) -> Vec<(String, String)> {
    let mut headers = vec![("accept".into(), "text/event-stream".into())];
    let claude = wire == Wire::AnthropicMessages;
    if claude {
        headers.push(("anthropic-version".into(), "2023-06-01".into()));
    }
    if let Some(key) = key {
        headers.push(match claude {
            true => ("x-api-key".into(), key.to_string()),
            false => ("authorization".into(), format!("Bearer {key}")),
        });
    }
    headers.extend(backend_headers(backend, key, session, affinity));
    headers
}

/// The headers a known backend wants, by its HTTPS host. OpenCode routes and caches by a
/// per-conversation ID and asks clients to send one in a header, and no other origin
/// receives that header. ChatGPT needs `session-id` as well as the Responses body cache key,
/// and takes the run's routing token back.
pub(crate) fn backend_headers(
    backend: Option<&str>,
    key: Option<&str>,
    session: &str,
    affinity: Option<&str>,
) -> Vec<(String, String)> {
    match backend {
        Some("opencode.ai") => vec![("x-opencode-session".into(), session.into())],
        Some("chatgpt.com") => {
            let mut headers = auth::chatgpt::headers(key);
            headers.push(("session-id".into(), session.into()));
            headers.extend(affinity.map(|value| ("x-codex-turn-state".into(), value.into())));
            headers
        }
        _ => Vec::new(),
    }
}
