//! Provider authentication and backend-specific routing headers.
use crate::{auth, http};
use lh_core::model::{Dialect, Wire};
use std::collections::BTreeMap;

/// What a request of `wire` and `dialect` carries besides its body: the stream
/// it accepts, `key`, that dialect's own headers for `session` and the run's
/// routing token, and the provider's static headers.
pub fn headers(
    wire: Wire,
    dialect: Dialect,
    key: Option<&str>,
    session: &str,
    affinity: Option<&str>,
    extra: &BTreeMap<String, String>,
) -> Vec<(String, String)> {
    let mut headers = vec![("accept".into(), "text/event-stream".into())];
    if wire == Wire::AnthropicMessages {
        headers.push(("anthropic-version".into(), "2023-06-01".into()));
    }
    if let Some(key) = key {
        headers.push(match wire {
            Wire::AnthropicMessages => ("x-api-key".into(), key.to_string()),
            Wire::GeminiInteractions => ("x-goog-api-key".into(), key.to_string()),
            Wire::ChatCompletions | Wire::OpenaiResponses => {
                ("authorization".into(), format!("Bearer {key}"))
            }
        });
    }
    headers.extend(dialect_headers(dialect, key, session, affinity));
    headers.extend(
        extra
            .iter()
            .map(|(name, value)| (name.clone(), value.clone())),
    );
    headers
}

/// The headers a dialect wants beyond wire-level auth. OpenCode routes and
/// caches by a per-conversation ID and asks clients to send one in a header.
/// ChatGPT needs `session-id` as well as the Responses body cache key, and
/// takes the run's routing token back.
pub(crate) fn dialect_headers(
    dialect: Dialect,
    key: Option<&str>,
    session: &str,
    affinity: Option<&str>,
) -> Vec<(String, String)> {
    match dialect {
        Dialect::OpenCode => vec![("x-opencode-session".into(), session.into())],
        Dialect::ChatGpt => {
            let mut headers = auth::chatgpt::headers(key);
            headers.push(("session-id".into(), session.into()));
            headers.extend(affinity.map(|value| ("x-codex-turn-state".into(), value.into())));
            headers
        }
        Dialect::Standard | Dialect::Gemini => Vec::new(),
    }
}

/// The value of the response header `name`, whatever the wire makes of it:
/// what a provider's declared rate windows are read from, and nothing else of
/// a response is kept.
pub fn header<'a>(response: &'a http::Response<'_>, name: &str) -> Option<&'a [u8]> {
    header_from(response, name)
}

fn header_from<'a>(headers: &'a impl http::Headers, name: &str) -> Option<&'a [u8]> {
    headers.header(name)
}

/// `retry-after` in seconds; the date form is ignored. A number too large
/// for a `u64` saturates: it is still a long wait.
pub fn retry_after(response: &http::Response<'_>) -> Option<u64> {
    retry_after_from(response)
}

fn retry_after_from(headers: &impl http::Headers) -> Option<u64> {
    let digits = headers.header("retry-after")?;
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let text = std::str::from_utf8(digits).ok()?;
    Some(text.parse().unwrap_or(u64::MAX))
}

/// False when `content-type` names something other than an event stream, such
/// as a JSON error or a portal's HTML page.
pub fn event_stream(response: &http::Response<'_>) -> bool {
    event_stream_from(response)
}

fn event_stream_from(headers: &impl http::Headers) -> bool {
    headers.header("content-type").is_none_or(|value| {
        let value = String::from_utf8_lossy(value).to_ascii_lowercase();
        value.trim_start().starts_with("text/event-stream")
    })
}

/// `request-id`, the provider's name for the request, if it is a plain token
/// of at most 128 bytes.
pub fn request_id(response: &http::Response<'_>) -> Option<String> {
    request_id_from(response)
}

fn request_id_from(headers: &impl http::Headers) -> Option<String> {
    let value = headers
        .headers("request-id")
        .chain(headers.headers("x-request-id"))
        .next()?;
    let plain = |b: &u8| b.is_ascii_alphanumeric() || b"-_.:".contains(b);
    let valid = !value.is_empty() && value.len() <= 128 && value.iter().all(plain);
    valid.then(|| String::from_utf8_lossy(value).into_owned())
}

/// Private routing state, echoed only by the ChatGPT caller. Ignore ambiguous
/// duplicates, empty/non-ASCII values and anything over one line's byte budget;
/// never put an invalid value in an error.
pub fn codex_turn_state(response: &http::Response<'_>) -> Option<String> {
    codex_turn_state_from(response)
}

fn codex_turn_state_from(headers: &impl http::Headers) -> Option<String> {
    let mut values = headers.headers("x-codex-turn-state");
    let value = values.next()?;
    let text = |b: &u8| *b == b'\t' || (b' '..=b'~').contains(b);
    let valid = values.next().is_none()
        && !value.is_empty()
        && value.len() <= http::LINE_LIMIT
        && value.iter().all(text);
    valid.then(|| String::from_utf8_lossy(value).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(raw: &str) -> http::Fixture<std::io::Cursor<Vec<u8>>> {
        http::fixture(std::io::Cursor::new(raw.as_bytes().to_vec())).unwrap()
    }

    #[test]
    fn headers_match_every_wire_and_dialect() {
        let extra = BTreeMap::from([("x-cmd-zdr".to_string(), "1".to_string())]);
        let chat = headers(
            Wire::ChatCompletions,
            Dialect::Standard,
            Some("k"),
            "s",
            None,
            &extra,
        );
        assert!(chat.contains(&("accept".into(), "text/event-stream".into())));
        assert!(chat.contains(&("authorization".into(), "Bearer k".into())));
        assert!(chat.contains(&("x-cmd-zdr".into(), "1".into())));
        assert!(
            !chat
                .iter()
                .any(|(n, _)| n == "x-opencode-session" || n == "x-goog-api-key")
        );

        let opencode = headers(
            Wire::ChatCompletions,
            Dialect::OpenCode,
            Some("k"),
            "s",
            None,
            &BTreeMap::new(),
        );
        assert!(opencode.contains(&("x-opencode-session".into(), "s".into())));

        let claude = headers(
            Wire::AnthropicMessages,
            Dialect::Standard,
            Some("k"),
            "s",
            None,
            &BTreeMap::new(),
        );
        assert!(claude.contains(&("anthropic-version".into(), "2023-06-01".into())));
        assert!(claude.contains(&("x-api-key".into(), "k".into())));
        assert!(!claude.iter().any(|(n, _)| n == "authorization"));

        let gemini = headers(
            Wire::GeminiInteractions,
            Dialect::Standard,
            Some("k"),
            "s",
            None,
            &BTreeMap::new(),
        );
        assert!(gemini.contains(&("x-goog-api-key".into(), "k".into())));
        assert!(
            !gemini
                .iter()
                .any(|(n, _)| n == "authorization" || n == "x-api-key")
        );

        let chatgpt = headers(
            Wire::OpenaiResponses,
            Dialect::ChatGpt,
            Some("k"),
            "s",
            Some("turn-1"),
            &BTreeMap::new(),
        );
        assert!(chatgpt.contains(&("authorization".into(), "Bearer k".into())));
        assert!(chatgpt.contains(&("session-id".into(), "s".into())));
        assert!(chatgpt.contains(&("x-codex-turn-state".into(), "turn-1".into())));
    }

    #[test]
    fn retry_after_event_stream_and_request_id_are_parsed_from_headers() {
        let head = |lines: &str| fixture(&format!("HTTP/1.1 429 Slow\r\n{lines}\r\n\r\n"));

        assert_eq!(retry_after_from(&head("Retry-After: 30")), Some(30));
        assert_eq!(retry_after_from(&head("retry-after: 0")), Some(0));
        let huge = "Retry-After: 99999999999999999999999";
        assert_eq!(retry_after_from(&head(huge)), Some(u64::MAX));
        for value in ["-1", "1.5", "0x1", "", "Wed, 21 Oct 2026 07:28:00 GMT"] {
            let line = format!("retry-after: {value}");
            assert_eq!(retry_after_from(&head(&line)), None, "{value}");
        }
        // Multiple Retry-After headers: first value wins.
        assert_eq!(
            retry_after_from(&head("Retry-After: 12\r\nRetry-After: 99")),
            Some(12)
        );
        assert_eq!(
            retry_after_from(&head("Retry-After: invalid\r\nRetry-After: 12")),
            None
        );

        assert!(event_stream_from(&head(
            "Content-Type: Text/Event-Stream; charset=utf-8"
        )));
        assert!(
            event_stream_from(&head("x: y")),
            "no content-type may still stream"
        );
        assert!(!event_stream_from(&head("Content-Type: application/json")));
        // Multiple Content-Type headers: first value wins.
        assert!(event_stream_from(&head(
            "Content-Type: text/event-stream\r\nContent-Type: application/json"
        )));
        assert!(!event_stream_from(&head(
            "Content-Type: application/json\r\nContent-Type: text/event-stream"
        )));

        assert_eq!(
            request_id_from(&head("Request-Id: req_011CX-a.b:c")).as_deref(),
            Some("req_011CX-a.b:c")
        );
        assert_eq!(
            request_id_from(&head("X-Request-Id: req-fallback")).as_deref(),
            Some("req-fallback")
        );
        // Request-Id takes precedence over X-Request-Id regardless of wire order.
        assert_eq!(
            request_id_from(&head("Request-Id: primary\r\nX-Request-Id: secondary")).as_deref(),
            Some("primary")
        );
        assert_eq!(
            request_id_from(&head("X-Request-Id: secondary\r\nRequest-Id: primary")).as_deref(),
            Some("primary")
        );
        // Invalid Request-Id yields None rather than falling back to X-Request-Id.
        assert_eq!(
            request_id_from(&head("Request-Id: bad id\r\nX-Request-Id: fallback")),
            None
        );
        let long = format!("request-id: {}", "a".repeat(129));
        for line in ["request-id: a b", "request-id: a/b", &long] {
            assert_eq!(request_id_from(&head(line)), None, "{line}");
        }
        assert_eq!(request_id_from(&head("x: y")), None);
    }

    #[test]
    fn codex_state_is_one_bounded_forwardable_value_from_the_final_head() {
        let head = |lines: &str| fixture(&format!("HTTP/1.1 200 OK\r\n{lines}\r\n\r\n"));
        let value = "opaque+/= ;,\tstate";
        assert_eq!(
            codex_turn_state_from(&head(&format!("X-Codex-Turn-State: {value}"))).as_deref(),
            Some(value)
        );
        let maximum = "s".repeat(http::LINE_LIMIT);
        assert_eq!(
            codex_turn_state_from(&head(&format!("x-codex-turn-state: {maximum}"))),
            Some(maximum)
        );
        for lines in [
            "x: y".into(),
            "x-codex-turn-state: \t ".into(),
            "x-codex-turn-state: non-ASCII-\u{e9}".into(),
            format!("x-codex-turn-state: {}", "s".repeat(http::LINE_LIMIT + 1)),
            "x-codex-turn-state: first\r\nX-Codex-Turn-State: second".into(),
            "x-codex-turn-state: same\r\nx-codex-turn-state: same".into(),
        ] {
            assert_eq!(codex_turn_state_from(&head(&lines)), None);
        }
        let final_head = fixture(
            "HTTP/1.1 100 Continue\r\nx-codex-turn-state: interim\r\n\r\nHTTP/1.1 200 OK\r\n\r\n",
        );
        assert_eq!(codex_turn_state_from(&final_head), None);
        let error = http::fixture(
            "HTTP/1.1 200 OK\r\nx-codex-turn-state: private\u{1}value\r\n\r\n".as_bytes(),
        )
        .err()
        .unwrap();
        assert_eq!(error.name(), "TransportFailed");
        assert!(!error.to_string().contains("private"));
    }
}
