//! The model call: the request body, its attempts, retry and renewal, and
//! what a broken stream keeps.
use crate::{
    Engine, Run,
    host::{Boundary, Host, Renewal},
};
use lh_core::{
    base64,
    conversation::{Message, Role},
    digest::{Digest, hex},
    error::{Error, Fact, Result},
    event::Event,
    json,
    media::Urls,
    record::{Attempt, Failure, Frame, Record},
    text,
    url::Url,
    usage::{Speed, Usage},
    warming::Mode,
    wire::{self, ModelResult, Reasoning, Wire},
};
use std::{sync::Arc, time::Duration};

/// The first retry's delay, which each further one doubles up to the
/// ceiling. A provider's longer wait than the ceiling fails at once.
pub const RETRY_BASE: Duration = Duration::from_millis(500);
pub const RETRY_CEILING: Duration = Duration::from_secs(8);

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

/// One attempt as the engine asks for it. Credentials never cross: the host
/// attaches its current key and the backend's headers.
pub struct ModelRequest<'a> {
    pub endpoint: &'a str,
    pub wire: Wire,
    pub body: &'a Body,
    /// The run's routing token, which the host sends where it belongs.
    pub affinity: Option<&'a str>,
    /// The session's prompt-cache key, for the backends that route by it.
    pub cache_key: &'a str,
}

/// `output_ms` and `answer_ms` give when all output, and the answer alone, first
/// and last grew, in ms since the call began.
pub struct Exchange {
    pub result: Result<ModelResult>,
    /// Completely framed accounting survives semantic reply errors. The same
    /// fact feeds warming and the durable attempt, never guessed from output.
    pub usage: Option<Usage>,
    pub content: String,
    pub reasoning: String,
    pub status: u16,
    /// How long the provider asked to wait, after a 429 or 5xx.
    pub retry_after: Option<Duration>,
    pub bytes: usize,
    pub output_ms: Option<[u64; 2]>,
    pub answer_ms: Option<[u64; 2]>,
    /// The provider's name for the request, for its support.
    pub request_id: Option<String>,
    /// A routing token the response head carried, if its backend has one.
    pub affinity: Option<String>,
}

impl Engine {
    /// One model call: up to `retry_max + 1` attempts, plus one after a 401
    /// with the credential renewed. After a broken stream the text so far is
    /// recorded as an assistant message, so the next attempt continues from
    /// what the user saw; otherwise every attempt sends the same body. Claude
    /// takes no reply to continue, so there a retry drops that text. A failure
    /// of the request itself marks the run's `request_failed`.
    pub fn call(&self, host: &mut dyn Host, run: &mut Run) -> Result<ModelResult> {
        self.call_context(host, run, None)
    }

    /// Summary input is transient: it is never installed as active context,
    /// and a broken summary stream never writes an assistant prefix.
    pub(crate) fn call_context(
        &self,
        host: &mut dyn Host,
        run: &mut Run,
        context: Option<&[Message]>,
    ) -> Result<ModelResult> {
        host.credential(false)?;
        let mut frame = frame(host).clone();
        if context.is_some()
            && let Some(model) = &self.settings.profile.compaction.summary_model
        {
            frame.model.clone_from(model);
        }
        let mut body = self
            .request(host, &frame, context)
            .inspect_err(|_| run.request_failed = true)?;
        let (mut attempt, mut retries, mut renewed) = (0, 0, false);
        loop {
            run.boundary(host, Boundary::Step)?;
            host.observe(Event::Requested)?;
            let started = host.now();
            let exchange = crate::stream::attempt(
                host,
                ModelRequest {
                    endpoint: &frame.endpoint,
                    wire: frame.wire,
                    body: &body,
                    affinity: run.affinity.as_deref(),
                    cache_key: &self.cache_key,
                },
            );
            // A response head may supply routing state even when its body
            // failed. Every later attempt sees the first value.
            if run.affinity.is_none() {
                run.affinity = exchange.affinity;
            }
            let Exchange {
                result,
                usage,
                content,
                reasoning,
                status,
                retry_after,
                bytes,
                output_ms,
                answer_ms,
                request_id,
                ..
            } = exchange;
            // Framing-valid accounting is independent of semantic reply
            // failure, transcript rejection or late cancellation: it was spent.
            // A reply that reuses an earlier call ID cannot be answered.
            let transcript = &host.history().transcript;
            let result = result.and_then(|r| {
                if context.is_some() {
                    Ok(r)
                } else {
                    transcript.check(&r.message).map(|()| r)
                }
            });
            let result = run.boundary(host, Boundary::Step).and(result);
            // Every failure after the reply began names the request.
            let result = match &request_id {
                Some(id) => result.map_err(|e| e.with(Fact::Detail("request id", id.clone()))),
                None => result,
            };
            // A short-lived key may have expired since the run began.
            let renew =
                status == 401 && !renewed && self.settings.profile.api_key_command.is_some();
            // The provider's wait counts, unless it is longer than the
            // longest retry delay: then the request fails now, with the wait
            // in its error.
            let wait = retry_after.unwrap_or_default();
            let retryable =
                (result.as_ref()).is_err_and(|e| retryable(e, status)) && wait <= RETRY_CEILING;
            let delay = match renew {
                true => Some(Duration::ZERO),
                false => (retryable && retries < self.settings.file.retry_max)
                    .then(|| backoff(retries).max(wait)),
            };
            let Failure { error, detail, at } = Failure::of(&result);
            let timings = (result.as_ref().ok())
                .map(|r| r.speed)
                .filter(|s| *s != Speed::default());
            // The profile's price for the model the request went to, when
            // the provider sends none, or sends a zero against real tokens.
            let estimate = (usage.filter(|u| !u.reports_cost()))
                .zip(self.settings.profile.rates(&frame.model))
                .and_then(|(usage, cost)| usage.estimate(&cost, frame.cache_ttl));
            let ms = host.now().since(started);
            log(
                host,
                Record::Attempt(Attempt {
                    summary: context.is_some(),
                    attempt: attempt + 1,
                    http_status: status,
                    error,
                    detail,
                    at,
                    bytes,
                    ms,
                    retry_ms: delay.map(|d| d.as_millis() as u64),
                    output_ms,
                    answer_ms,
                    usage,
                    cost_usd_estimate: estimate,
                    timings,
                    body_sha256: body.sha256.clone(),
                    unsent_thinking: body.unsent,
                }),
            )?;
            let error = match result {
                Ok(mut result) => {
                    // Where the reply came from and what came before it, so
                    // its state goes back only while that holds.
                    if let Some(state) = &mut result.message.provider_state {
                        state.endpoint.clone_from(&frame.endpoint);
                        state.model.clone_from(&frame.model);
                        state.prefix.clone_from(&body.prefix);
                    }
                    return Ok(result);
                }
                Err(error) => error,
            };
            // Text still trusted: a fault that left a stream which framed
            // correctly, or a cancellation mid-stream. A semantic finish
            // keeps nothing: it carries no reply. The next attempt then
            // sends the conversation with that text.
            let cancelled = error.name() == Error::CANCELLED;
            // A completed empty answer is retried unchanged, even if it
            // streamed thinking. Only a broken stream or a cancel keeps a
            // prefix.
            let empty = error.name() == Error::EMPTY_RESPONSE;
            let dropped = (empty && (!content.is_empty() || !reasoning.is_empty()))
                || (frame.wire == Wire::AnthropicMessages && !cancelled && !content.is_empty());
            let keep = context.is_none()
                && (retryable || cancelled)
                && !empty
                && record_shown(host, frame.wire, content, reasoning, cancelled)?;
            if keep && delay.is_some() {
                body = self
                    .request(host, &frame, context)
                    .inspect_err(|_| run.request_failed = true)?;
            }
            let Some(delay) = delay else {
                run.request_failed = !cancelled;
                return Err(error);
            };
            if dropped {
                host.observe(Event::Dropped)?;
            }
            let until = host.now().after(delay.as_millis() as u64);
            run.boundary(host, Boundary::Until(until))?;
            if renew {
                renew_credential(host, run).inspect_err(|_| run.request_failed = true)?;
                renewed = true;
            } else {
                retries += 1;
            }
            attempt += 1;
        }
    }
    /// The request body for the conversation so far, its files read back,
    /// with the shell tool naming the session's shell.
    fn request(
        &self,
        host: &mut dyn Host,
        frame: &Frame,
        context: Option<&[Message]>,
    ) -> Result<Body> {
        let mut urls = host.media(&self.settings.profile.media)?;
        let placed = Frame {
            tools: lh_core::conversation::placed(&frame.tools, host.shell()),
            ..frame.clone()
        };
        let messages = context.unwrap_or(&host.history().messages);
        let warm = self.settings.file.cache_warming != Mode::Off;
        body(
            &placed,
            messages,
            &mut urls,
            &self.cache_key,
            self.digest,
            warm,
        )
    }
}

/// The newest frame, which a started session always has: where requests
/// go, how, and what they carry.
pub(crate) fn frame(host: &dyn Host) -> &Frame {
    (host.history().frame.as_ref()).expect("a session starts with a frame")
}

pub(crate) fn log(host: &mut dyn Host, record: Record) -> Result<()> {
    host.append(record.clone())?;
    host.observe(Event::Record(record))
}

/// Renews the refused credential. An opaque key cannot prove it still names
/// the same auth owner, so any successful renewal drops the run's routing
/// state (RV02); the refused key again fails at once (TRN02).
fn renew_credential(host: &mut dyn Host, run: &mut Run) -> Result<()> {
    let renewal = host.credential(true)?;
    run.affinity = None;
    match renewal {
        Renewal::Renewed => Ok(()),
        Renewal::Same => {
            let error = Error::new("KeyRejected")
                .with(Fact::Status(401))
                .with(Fact::Reason(
                    "the key command printed the refused key again".into(),
                ));
            Err(host.credential_failure(error))
        }
    }
}

/// Record the text a broken stream showed, if any. Its tool calls are never
/// kept, run, or sent back. Claude refuses a request that ends in its own
/// reply, so there the text is kept only when cancelled: the user's next
/// prompt follows it. A retry drops it, and says so.
fn record_shown(
    host: &mut dyn Host,
    wire: Wire,
    content: String,
    reasoning: String,
    cancelled: bool,
) -> Result<bool> {
    if wire == Wire::AnthropicMessages && !cancelled {
        return Ok(false);
    }
    let chat = wire == Wire::ChatCompletions;
    let reasoning = (chat && !reasoning.is_empty()).then_some(reasoning);
    if content.trim().is_empty() && reasoning.is_none() {
        return Ok(false);
    }
    let mut message = Message::text(Role::Assistant, content);
    message.reasoning = reasoning;
    log(
        host,
        Record::Message {
            input: None,
            message,
        },
    )?;
    Ok(true)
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
        .filter(|m| m.role != lh_core::conversation::Role::System);
    let invalid = || {
        Error::new(match frame.wire {
            Wire::ChatCompletions => "UnrepresentableChatTranscript",
            Wire::OpenaiResponses => "UnrepresentableResponsesTranscript",
            Wire::AnthropicMessages => "UnrepresentableMessagesTranscript",
        })
    };
    // A trailing call without a result is equally unrepresentable here.
    lh_core::conversation::Transcript::sendable(context).map_err(|_| invalid())?;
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
        .any(|message| message.prompt == Some(lh_core::conversation::Prompt::Checkpoint))
    {
        let mut messages = messages.to_vec();
        for message in &mut messages {
            if message.role == Role::Assistant
                && message.prompt == Some(lh_core::conversation::Prompt::Checkpoint)
            {
                message.content = Some(format!(
                    "{}\n\n{}",
                    lh_core::compaction::CHECKPOINT,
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

/// Faults that left no reply and may leave one on a repeat: drops, timeouts,
/// a stream cut before its end, an empty reply, provider errors, retryable
/// HTTP statuses, and tool calls that cannot be answered (no usable or a
/// reused ID, too many). Malformed data, authorization, and a reply the
/// provider ended itself — a cap, a filter, a refusal — are final: the same
/// request gets the same bytes.
pub fn retryable(error: &Error, status: u16) -> bool {
    match error.name() {
        "LookupFailed"
        | "ConnectFailed"
        | "TransportFailed"
        | "RequestTimeout"
        | "IncompleteStream"
        | Error::EMPTY_RESPONSE
        | "ProviderError"
        | "InvalidToolCall"
        | "DuplicateToolCall"
        | "ToolLimit" => true,
        // Request timeout, too-early, rate limit, or any server error.
        "HttpStatus" => matches!(status, 408 | 425 | 429 | 500..=599),
        _ => false,
    }
}

/// A provider's own words on one line, with a mark when they were cut.
/// Control and bidi characters become spaces, and empty is `None`.
pub fn provider_line(message: &str) -> Option<String> {
    const SHOWN: usize = 200;
    let clipped: String = message.chars().take(SHOWN).map(text::blank).collect();
    let text = clipped.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        return None;
    }
    let cut = if message.chars().count() > SHOWN {
        " …"
    } else {
        ""
    };
    Some(format!("{text}{cut}"))
}

/// `base * 2^attempt` for the zero-based attempt, saturating at the ceiling.
pub fn backoff(attempt: u32) -> Duration {
    (RETRY_BASE * (1 << attempt.min(16))).min(RETRY_CEILING)
}
