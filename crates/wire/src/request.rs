//! Shared request encoding and backend identity, independent of either spine.
use crate::{
    base64,
    conversation::Message,
    digest::{Digest, hex},
    error::{Error, Result},
    json,
    media::Urls,
    model::{Effort, Wire},
    record::Frame,
};

/// A request body, built once for all attempts that send it.
pub struct Body {
    pub bytes: Vec<u8>,
    /// The first 8 bytes of its SHA-256, as 16 hex characters: a stable
    /// fingerprint that shows cache hits and prefix breaks without ever
    /// carrying request text into a log.
    pub sha256: String,
    /// The hash of all it sends, for the reply's `Replay::prefix`.
    pub prefix: Option<String>,
    /// Replies whose thinking it leaves out.
    pub unsent: usize,
}

/// The request body `frame` makes for `messages`, with its extra fields.
pub fn body(
    frame: &Frame,
    effort: Option<Effort>,
    messages: &[Message],
    urls: &Urls,
    cache_key: &str,
    digest: Digest,
) -> Result<Body> {
    // These wires require paired, ordered calls and results. Refuse an
    // unsupported authored structure locally; never rewrite or seal it.
    let context = messages
        .iter()
        .filter(|m| m.role() != crate::conversation::Role::System);
    let invalid = || {
        Error::new(match frame.wire {
            Wire::ChatCompletions => "UnrepresentableChatTranscript",
            Wire::OpenaiResponses => "UnrepresentableResponsesTranscript",
            Wire::AnthropicMessages => "UnrepresentableMessagesTranscript",
            Wire::GeminiInteractions => "UnrepresentableGeminiTranscript",
        })
    };
    // A trailing call without a result is equally unrepresentable here.
    crate::conversation::Transcript::sendable(context).map_err(|_| invalid())?;
    let to = crate::Target {
        endpoint: &frame.endpoint,
        model: &frame.model,
        max_tokens: frame.max_tokens,
        effort,
        cache_key,
        cache_ttl: frame.cache_ttl.unwrap_or_default(),
        dialect: frame.dialect,
    };
    let framed = |message: &Message| match message {
        Message::Checkpoint(summary) => {
            Message::Checkpoint(format!("{}\n\n{summary}", crate::compaction::CHECKPOINT))
        }
        other => other.clone(),
    };
    let checkpoint = |message: &Message| matches!(message, Message::Checkpoint(_));
    let messages = match messages.iter().any(checkpoint) {
        true => std::borrow::Cow::Owned(messages.iter().map(framed).collect()),
        false => std::borrow::Cow::Borrowed(messages),
    };
    let tools = frame.tools.clone();
    let mut request = crate::request(frame.wire, &to, tools, &messages, urls, digest)?;
    if let (Some(extra), Some(body)) = (&frame.extra_body, request.body.as_object_mut()) {
        body.extend(extra.clone());
    }
    let bytes = json::encode(&request.body, crate::BODY_LIMIT)?;
    Ok(Body {
        sha256: hex(&digest(&bytes)[..8]),
        bytes,
        prefix: request.prefix,
        unsent: request.unsent,
    })
}

/// A per-session ID for prompt caches: a digest of what names the session,
/// stable across runs and restarts, that does not reveal it. Sessions of
/// one name are one to a provider's cache.
pub fn cache_key(digest: Digest, session: &[u8]) -> String {
    base64::encode(&digest(session))
}
