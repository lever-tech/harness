//! Shared request encoding and backend identity, independent of either spine.
use crate::{
    Reasoning, base64,
    conversation::{Message, Role},
    digest::{Digest, hex},
    error::{Error, Result},
    json,
    media::Urls,
    model::{Dialect, Effort, Wire},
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
    urls: &mut Urls,
    cache_key: &str,
    digest: Digest,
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
        reasoning: reasoning(frame.dialect),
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

/// The name a backend reads a replayed reply's reasoning under, by its
/// `Dialect`. OpenCode's gateway runs thinking-mode models behind Chat
/// Completions and checks each assistant message for `reasoning_content`, so
/// there the field is sent even empty, which keeps a reply that streamed no
/// thinking from failing the next request. Google's OpenAI shim takes thinking
/// in `thinking_config`, streams it as `<thought>` text and takes none back.
/// Every other endpoint takes `reasoning` unless the reply recorded the field
/// its own server streamed its reasoning in, which then names the field it goes
/// back under (`chat::key`): servers differ, and one that streams
/// `reasoning_content` reads only that back.
pub fn reasoning(dialect: Dialect) -> Reasoning {
    match dialect {
        Dialect::OpenCode => Reasoning::Content,
        Dialect::Gemini => Reasoning::Gemini,
        Dialect::Standard | Dialect::ChatGpt => Reasoning::Text,
    }
}
