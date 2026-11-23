//! Provider authentication and backend-specific routing headers.
use crate::{auth, http};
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

/// `retry-after` in seconds; the date form is ignored. A number too large
/// for a `u64` saturates: it is still a long wait.
pub fn retry_after(response: &http::Response<'_>) -> Option<u64> {
    parse_retry_after(response.header("retry-after")?)
}

fn parse_retry_after(digits: &[u8]) -> Option<u64> {
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let text = std::str::from_utf8(digits).ok()?;
    Some(text.parse().unwrap_or(u64::MAX))
}

/// False when `content-type` names something other than an event stream, such
/// as a JSON error or a portal's HTML page.
pub fn event_stream(response: &http::Response<'_>) -> bool {
    is_event_stream(response.header("content-type"))
}

fn is_event_stream(value: Option<&[u8]>) -> bool {
    value.is_none_or(|value| {
        let value = String::from_utf8_lossy(value).to_ascii_lowercase();
        value.trim_start().starts_with("text/event-stream")
    })
}

/// `request-id`, the provider's name for the request, if it is a plain token
/// of at most 128 bytes.
pub fn request_id(response: &http::Response<'_>) -> Option<String> {
    parse_request_id(
        response
            .headers("request-id")
            .chain(response.headers("x-request-id")),
    )
}

fn parse_request_id<'a>(mut values: impl Iterator<Item = &'a [u8]>) -> Option<String> {
    let value = values.next()?;
    let plain = |b: &u8| b.is_ascii_alphanumeric() || b"-_.:".contains(b);
    let valid = !value.is_empty() && value.len() <= 128 && value.iter().all(plain);
    valid.then(|| String::from_utf8_lossy(value).into_owned())
}

/// Private routing state, echoed only by the ChatGPT caller. Ignore ambiguous
/// duplicates, empty/non-ASCII values and anything over one line's byte budget;
/// never put an invalid value in an error.
pub fn codex_turn_state(response: &http::Response<'_>) -> Option<String> {
    parse_codex_turn_state(response.headers("x-codex-turn-state"))
}

fn parse_codex_turn_state<'a>(mut values: impl Iterator<Item = &'a [u8]>) -> Option<String> {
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
    fn retry_after_event_stream_and_request_id_are_parsed_from_headers() {
        let head = |line: &str| fixture(&format!("HTTP/1.1 429 Slow\r\n{line}\r\n\r\n"));

        assert_eq!(
            head("Retry-After: 30")
                .header("retry-after")
                .and_then(parse_retry_after),
            Some(30)
        );
        assert_eq!(
            head("retry-after: 0")
                .header("retry-after")
                .and_then(parse_retry_after),
            Some(0)
        );
        let huge = "Retry-After: 99999999999999999999999";
        assert_eq!(
            head(huge).header("retry-after").and_then(parse_retry_after),
            Some(u64::MAX)
        );
        for value in ["-1", "1.5", "0x1", "", "Wed, 21 Oct 2026 07:28:00 GMT"] {
            let line = format!("retry-after: {value}");
            assert_eq!(
                head(&line)
                    .header("retry-after")
                    .and_then(parse_retry_after),
                None,
                "{value}"
            );
        }

        assert!(is_event_stream(
            head("Content-Type: Text/Event-Stream; charset=utf-8").header("content-type")
        ));
        assert!(
            is_event_stream(head("x: y").header("content-type")),
            "no content-type may still stream"
        );
        assert!(!is_event_stream(
            head("Content-Type: application/json").header("content-type")
        ));

        let f = head("Request-Id: req_011CX-a.b:c");
        let id = parse_request_id(f.headers("request-id").chain(f.headers("x-request-id")));
        assert_eq!(id.as_deref(), Some("req_011CX-a.b:c"));

        let f = head("X-Request-Id: req-fallback");
        let id = parse_request_id(f.headers("request-id").chain(f.headers("x-request-id")));
        assert_eq!(id.as_deref(), Some("req-fallback"));

        let long = format!("request-id: {}", "a".repeat(129));
        for line in ["request-id: a b", "request-id: a/b", &long] {
            let f = head(line);
            assert_eq!(
                parse_request_id(f.headers("request-id").chain(f.headers("x-request-id"))),
                None,
                "{line}"
            );
        }
        let f = head("x: y");
        assert_eq!(
            parse_request_id(f.headers("request-id").chain(f.headers("x-request-id"))),
            None
        );
    }

    #[test]
    fn codex_state_is_one_bounded_forwardable_value_from_the_final_head() {
        let head = |lines: &str| fixture(&format!("HTTP/1.1 200 OK\r\n{lines}\r\n\r\n"));
        let value = "opaque+/= ;,\tstate";
        let f = head(&format!("X-Codex-Turn-State: {value}"));
        assert_eq!(
            parse_codex_turn_state(f.headers("x-codex-turn-state")).as_deref(),
            Some(value)
        );
        let maximum = "s".repeat(http::LINE_LIMIT);
        let f = head(&format!("x-codex-turn-state: {maximum}"));
        assert_eq!(
            parse_codex_turn_state(f.headers("x-codex-turn-state")),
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
            let f = head(&lines);
            assert_eq!(
                parse_codex_turn_state(f.headers("x-codex-turn-state")),
                None
            );
        }
        let final_head = fixture(
            "HTTP/1.1 100 Continue\r\nx-codex-turn-state: interim\r\n\r\nHTTP/1.1 200 OK\r\n\r\n",
        );
        assert_eq!(
            parse_codex_turn_state(final_head.headers("x-codex-turn-state")),
            None
        );
        let error = http::fixture(
            "HTTP/1.1 200 OK\r\nx-codex-turn-state: private\u{1}value\r\n\r\n".as_bytes(),
        )
        .err()
        .unwrap();
        assert_eq!(error.name(), "TransportFailed");
        assert!(!error.to_string().contains("private"));
    }
}
