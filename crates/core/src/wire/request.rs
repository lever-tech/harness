//! Shared request encoding and backend identity, independent of either spine.
use crate::{
    base64,
    conversation::{Message, Role},
    digest::{Digest, hex},
    error::{Error, Result},
    json,
    media::Urls,
    record::Frame,
    url::Url,
    wire::{self, Reasoning, Wire},
};
use std::sync::Arc;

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
    /// The refresh that keeps its prompt cache warm, when warming is on:
    /// the same bytes but the output cap, or why it cannot be replayed.
    pub warm: Option<Result<Arc<[u8]>>>,
}

/// The request body `frame` makes for `messages`, with its extra fields.
pub fn body(
    frame: &Frame,
    messages: &[Message],
    urls: &mut Urls,
    cache_key: &str,
    digest: Digest,
    warm: bool,
) -> Result<Body> {
    // These wires require paired, ordered calls and results. Refuse an
    // unsupported authored structure locally; never rewrite or seal it.
    let context = messages
        .iter()
        .filter(|m| m.role != crate::conversation::Role::System);
    let invalid = || {
        Error::new(match frame.wire {
            Wire::ChatCompletions => "UnrepresentableChatTranscript",
            Wire::OpenaiResponses => "UnrepresentableResponsesTranscript",
            Wire::AnthropicMessages => "UnrepresentableMessagesTranscript",
        })
    };
    // A trailing call without a result is equally unrepresentable here.
    crate::conversation::Transcript::sendable(context).map_err(|_| invalid())?;
    let to = wire::Target {
        endpoint: &frame.endpoint,
        model: &frame.model,
        max_tokens: frame.max_tokens,
        effort: frame.effort,
        cache_key,
        cache_ttl: frame.cache_ttl.unwrap_or_default(),
        reasoning: reasoning(backend_host(&frame.endpoint).as_deref()),
    };
    let messages = if messages
        .iter()
        .any(|message| message.prompt == Some(crate::conversation::Prompt::Checkpoint))
    {
        let mut messages = messages.to_vec();
        for message in &mut messages {
            if message.role == Role::Assistant
                && message.prompt == Some(crate::conversation::Prompt::Checkpoint)
            {
                message.content = Some(format!(
                    "{}\n\n{}",
                    crate::compaction::CHECKPOINT,
                    message.content.as_deref().unwrap_or_default()
                ));
                message.provider_state = None;
            }
        }
        std::borrow::Cow::Owned(messages)
    } else {
        std::borrow::Cow::Borrowed(messages)
    };
    let tools = frame.tools.clone();
    let mut request = frame.wire.request(&to, tools, &messages, urls, digest)?;
    if let (Some(extra), Some(body)) = (&frame.extra_body, request.body.as_object_mut()) {
        body.extend(extra.clone());
    }
    let bytes = json::encode(&request.body, wire::BODY_LIMIT)?;
    let warm = warm.then(|| wire::warm_body(frame.wire, &mut request.body).map(Arc::from));
    Ok(Body {
        warm,
        sha256: hex(&digest(&bytes)[..8]),
        bytes,
        prefix: request.prefix,
        unsent: request.unsent,
    })
}

/// A per-session ID for prompt caches: a digest of what names the session,
/// stable across runs and restarts, that does not reveal it.
pub fn cache_key(digest: Digest, session: &[u8]) -> String {
    base64::encode(&digest(session))
}

/// The name a backend reads a replayed reply's reasoning under, by its HTTPS
/// host. OpenCode's gateway runs thinking-mode models behind Chat
/// Completions and checks each assistant message for `reasoning_content`, so
/// there the field is sent even empty, which keeps a reply that streamed no
/// thinking from failing the next request. Every other endpoint takes
/// `reasoning`, as OpenAI-compatible servers stream it.
pub fn reasoning(host: Option<&str>) -> Reasoning {
    match host {
        Some("opencode.ai") => Reasoning::Content,
        _ => Reasoning::Text,
    }
}

/// One HTTPS host policy for backend headers, reasoning and routing state.
pub fn backend_host(endpoint: &str) -> Option<String> {
    Url::parse(endpoint)
        .ok()
        .filter(|url| url.scheme == "https")
        .map(|url| url.host)
}
