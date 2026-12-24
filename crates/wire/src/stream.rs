//! Shared stream reconciliation, accounting and visible output.
use crate::{
    Decode, ModelResult, anthropic, chat,
    conversation::ReasoningField,
    diagnostic::{self, ProviderKind},
    error::{Error, Fact, Result},
    event::Event,
    gemini, json,
    model::Wire,
    record::Frame,
    responses,
    time::{Moment, Stretch, Wall},
    usage::Usage,
};
use std::{
    io::{BufReader, Read},
    time::Duration,
};

/// HTTP metadata, with no credential or native connection.
#[derive(Clone, Default)]
pub struct Head {
    pub status: u16,
    pub event_stream: bool,
    pub retry_after: Option<u64>,
    pub request_id: Option<String>,
    pub affinity: Option<String>,
}
/// `output_ms` and `answer_ms` give when all output, and the answer alone, first
/// and last grew, in ms since the call began.
pub struct Exchange {
    pub result: Result<ModelResult>,
    /// Completely framed accounting survives semantic reply errors. The same
    /// fact feeds the durable attempt, never guessed from output.
    pub usage: Option<Usage>,
    pub content: String,
    pub reasoning: String,
    pub status: u16,
    /// How long the provider asked to wait, after a 429 or 5xx.
    pub retry_after: Option<Duration>,
    /// When a 429 says the limit resets, where its body says it and its head
    /// named no wait.
    pub resets: Option<Wall>,
    pub bytes: usize,
    pub output_ms: Option<Stretch>,
    pub answer_ms: Option<Stretch>,
    /// The field a server streamed the reasoning text in, where the wire keeps
    /// that name: what the text must go back under.
    pub reasoning_field: Option<ReasoningField>,
    /// The provider's name for the request, for its support.
    pub request_id: Option<String>,
    /// A routing token the response head carried, if its backend has one.
    pub affinity: Option<String>,
}

/// The engine-owned reader beneath the unchanged framing and decoder stack.
pub trait Reply: std::io::Read {
    /// Attaches only sanitized, allowlisted provider evidence.
    fn provider_error(&self, error: Error, provider: crate::diagnostic::Provider) -> Error;
    /// The received status and safe response headers.
    fn head(&self) -> Head;
    /// Bytes consumed from the transport body.
    fn bytes(&self) -> usize;
    /// The host clock at this point in decoding.
    fn now(&self) -> Moment;
    /// Publishes newly visible output.
    fn observe(&mut self, event: Event) -> Result<()>;
    /// Reports a streamed tool call by name as soon as it is decoded, or `None`
    /// if tool arguments arrive before any call name.
    fn calling(&mut self, _name: Option<&str>) -> Result<()> {
        Ok(())
    }
    /// The provider made progress (see `Decode::progress`) at `now`: what
    /// bounds a reply that is kept open without any.
    fn progressed(&mut self, _now: Moment) {}
    /// Whether the SSE framer is reading the rest of an arriving event (or
    /// draining trailing bytes after the end marker) rather than waiting
    /// between events.
    fn framing(&mut self, _active: bool) {}
}

/// Reconciles one framed provider response and returns its evidence.
/// `reply` decoded as `frame`'s wire and dialect read it.
pub fn exchange(frame: &Frame, reply: &mut dyn Reply, started: Moment) -> Exchange {
    match frame.wire {
        Wire::ChatCompletions => decode(chat::Decoder::new(frame.dialect), reply, started),
        Wire::OpenaiResponses => decode(responses::Decoder::default(), reply, started),
        Wire::AnthropicMessages => decode(anthropic::Decoder::default(), reply, started),
        Wire::GeminiInteractions => decode(gemini::Decoder::default(), reply, started),
    }
}
pub fn decode<D: Decode>(mut decoder: D, reply: &mut dyn Reply, started: Moment) -> Exchange {
    let head = reply.head();
    let mut retry_after = head
        .retry_after
        .filter(|_| diagnostic::honors_retry_after(head.status))
        .map(Duration::from_secs);
    let mut resets = None;
    let mut shown = (0, 0);
    let mut timed = Timed::default();
    let mut accounted = false;
    let mut calling = false;
    let mut seen_calls = 0;
    let mut progress = decoder.progress();
    let result = match (head.status, head.event_stream) {
        (200, true) => {
            // Reading and observing borrow one response, never the engine or owner.
            // The framing reader invokes the callback after releasing its read.
            let mut reader = BufReader::new(&mut *reply);
            let result = crate::decode_with(
                &mut decoder,
                &mut reader,
                &mut |reader, active| reader.get_mut().framing(active),
                &mut |decoder, reader| {
                    let reply = &mut **reader.get_mut();
                    let now = reply.now();
                    let first = timed.any.is_none();
                    timed.saw(decoder.streamed(), now);
                    if first && timed.any.is_some() {
                        reply.observe(Event::Generating)?;
                    }
                    if decoder.progress() != progress {
                        progress = decoder.progress();
                        reply.progressed(now);
                    }

                    let calls = &decoder.out().calls;
                    while seen_calls < calls.len() {
                        reply.calling(Some(&calls[seen_calls]))?;
                        seen_calls += 1;
                        calling = true;
                    }
                    if !calling && decoder.out().arguments > 0 {
                        reply.calling(None)?;
                        calling = true;
                    }

                    show(decoder, &mut shown, now.since(started), &mut |event| {
                        reply.observe(event)
                    })
                },
            );
            // Only protocol termination plus successful trailing framing
            // establishes billing. Rejection finality below is independent;
            // neither it nor the model layer owns a second usage fold.
            accounted = result.is_ok() && decoder.terminal();
            result
        }
        (status, _) => {
            let mut bytes = Vec::new();
            let read = reply.take(8 * 1024).read_to_end(&mut bytes);
            let provider = match read {
                Ok(_) => match json::value(&bytes) {
                    Ok(value) => {
                        resets = (status == 429 && retry_after.is_none())
                            .then(|| resets_at(&value))
                            .flatten();
                        diagnostic::Provider::parse(&value)
                    }
                    Err(_) => diagnostic::Provider {
                        message: plain_body(&bytes),
                        ..Default::default()
                    },
                },
                Err(_) => diagnostic::Provider::default(),
            };
            let provider = provider.within(status, head.request_id.clone());

            let error = if status == 200 {
                Error::new("NotEventStream")
            } else {
                match named(&provider) {
                    Some(error) => {
                        retry_after = None;
                        error.with(Fact::Status(status))
                    }
                    None => {
                        let error = Error::new(Error::HTTP_STATUS).with(Fact::Status(status));
                        match retry_after {
                            Some(wait) => error
                                .with(Fact::Detail("retry after", format!("{}s", wait.as_secs()))),
                            None => error,
                        }
                    }
                }
            };

            Err(reply.provider_error(error, provider))
        }
    };
    // A provider's observed semantic end stays final even if its terminator,
    // trailing framing or read fails. Only that explicit decoder fact may
    // override a framing error; successful replies still require full framing.
    let result = match decoder.rejection() {
        Some(error) => Err(error),
        None => result.and_then(|()| decoder.result()),
    };
    let result = result.map_err(|error| {
        if error
            .facts()
            .iter()
            .any(|fact| matches!(fact, Fact::Provider(_)))
        {
            return error;
        }
        let provider = decoder.provider().cloned().unwrap_or_default();
        let provider = provider.within(head.status, head.request_id.clone());
        let error = match error.name() == Error::PROVIDER_ERROR {
            true => named(&provider).unwrap_or(error),
            false => error,
        };
        reply.provider_error(error, provider)
    });
    let usage = accounted.then(|| decoder.usage()).flatten();
    let (text, thought) = decoder.shown();
    let ms = |span: Option<(Moment, Moment)>| {
        span.map(|(first, last)| Stretch::at(first.since(started)).through(last.since(started)))
    };
    Exchange {
        result,
        usage,
        content: text[..shown.0].into(),
        reasoning: thought[..shown.1].into(),
        reasoning_field: decoder.reasoning_field(),
        status: head.status,
        retry_after,
        resets,
        bytes: Reply::bytes(reply),
        output_ms: ms(timed.any),
        answer_ms: ms(timed.answer),
        request_id: head.request_id,
        affinity: head.affinity,
    }
}
/// When a refusal's body says the limit resets: ChatGPT writes it there, in
/// Unix seconds, and sends no `Retry-After`.
fn resets_at(body: &serde_json::Value) -> Option<Wall> {
    let seconds = body.get("error")?.get("resets_at")?.as_u64()?;

    seconds.checked_mul(1000).map(Wall::from_millis)
}
/// The final error the provider's own word names, where it names one.
fn named(provider: &diagnostic::Provider) -> Option<Error> {
    Some(Error::new(match provider.kind()? {
        ProviderKind::Overflow => Error::CONTEXT_TOO_LARGE,
        ProviderKind::Quota => Error::QUOTA_EXCEEDED,
        ProviderKind::Rejected => Error::PROVIDER_REJECTED,
        ProviderKind::Transient => return None,
    }))
}
#[derive(Default)]
struct Timed {
    seen: (usize, usize),
    any: Option<(Moment, Moment)>,
    answer: Option<(Moment, Moment)>,
}
impl Timed {
    /// Records the first and last growth of answer and reasoning.
    fn saw(&mut self, (answer, reasoning): (usize, usize), now: Moment) {
        let grow = |span: &mut Option<(Moment, Moment)>| span.get_or_insert((now, now)).1 = now;
        if answer > self.seen.0 {
            grow(&mut self.answer);
        }
        if (answer, reasoning) != self.seen {
            grow(&mut self.any);
        }
        self.seen = (answer, reasoning);
    }
}
/// Publishes only newly decoded visible text.
fn show(
    decoder: &impl Decode,
    (content, reasoning): &mut (usize, usize),
    elapsed_ms: u64,
    emit: &mut dyn FnMut(Event) -> Result<()>,
) -> Result<()> {
    let (text, thought) = decoder.shown();
    if thought.len() > *reasoning {
        emit(Event::Reasoning {
            content: thought[*reasoning..].into(),
            elapsed_ms,
        })?;
        *reasoning = thought.len();
    }
    if text.len() > *content {
        emit(Event::Text {
            content: text[*content..].into(),
        })?;
        *content = text.len();
    }
    Ok(())
}

/// Keeps a non-blank raw UTF-8 body so `Provider::sanitized` can redact secrets
/// before collapsing whitespace and clipping to `MESSAGE_LIMIT`.
fn plain_body(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    if text
        .chars()
        .all(|ch| ch.is_whitespace() || crate::text::moves(ch))
    {
        return None;
    }
    Some(text.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{diagnostic::Provider, model::Dialect};
    use serde_json::json;

    struct FakeReply<'a> {
        body: &'a [u8],
        pos: usize,
        head: Head,
        secret: Option<&'a str>,
        calls: Vec<Option<String>>,
        progressed: usize,
    }

    impl<'a> FakeReply<'a> {
        fn new(head: Head, body: &'a [u8]) -> Self {
            Self {
                body,
                pos: 0,
                head,
                secret: None,
                calls: Vec::new(),
                progressed: 0,
            }
        }
    }

    impl Read for FakeReply<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = buf.len().min(self.body.len() - self.pos);
            buf[..n].copy_from_slice(&self.body[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    impl Reply for FakeReply<'_> {
        fn provider_error(&self, error: Error, provider: Provider) -> Error {
            let secrets: Vec<_> = self.secret.into_iter().collect();
            error.with(Fact::Provider(provider.sanitized(&secrets)))
        }

        fn head(&self) -> Head {
            self.head.clone()
        }

        fn bytes(&self) -> usize {
            self.pos
        }

        fn now(&self) -> Moment {
            Moment::from_millis(10)
        }

        fn observe(&mut self, _event: Event) -> Result<()> {
            Ok(())
        }

        fn calling(&mut self, name: Option<&str>) -> Result<()> {
            self.calls.push(name.map(str::to_owned));
            Ok(())
        }

        fn progressed(&mut self, _now: Moment) {
            self.progressed += 1;
        }
    }

    fn provider_fact(error: &Error) -> &Provider {
        error
            .facts()
            .iter()
            .find_map(|fact| match fact {
                Fact::Provider(provider) => Some(provider),
                _ => None,
            })
            .expect("provider fact")
    }

    #[test]
    fn a_refusal_is_named_by_what_the_provider_said_and_clears_retry_after() {
        for (status, kind, message, name) in [
            (
                500,
                "invalid_request_error",
                "bad field",
                Error::PROVIDER_REJECTED,
            ),
            (
                400,
                "invalid_request_error",
                "prompt is too long",
                Error::CONTEXT_TOO_LARGE,
            ),
            (
                429,
                "insufficient_quota",
                "over your quota",
                Error::QUOTA_EXCEEDED,
            ),
        ] {
            let body = json!({"error":{"type":kind,"message":message}}).to_string();
            let head = Head {
                status,
                event_stream: false,
                retry_after: Some(30),
                request_id: Some("req-rej".into()),
                affinity: None,
            };
            let mut reply = FakeReply::new(head, body.as_bytes());

            let exchange = decode(chat::Decoder::default(), &mut reply, Moment::from_millis(0));
            let err = exchange.result.unwrap_err();

            assert_eq!(err.name(), name);
            assert!(err.facts().contains(&Fact::Status(status)));
            assert_eq!(exchange.retry_after, None);
            assert_eq!(provider_fact(&err).message.as_deref(), Some(message));
        }
    }

    #[test]
    fn a_429_whose_body_says_when_the_limit_resets_is_read_where_the_head_says_nothing() {
        let read = |status, retry_after, resets_at: serde_json::Value| {
            let body = json!({"error": {
                "type": "usage_limit_reached",
                "message": "The usage limit has been reached",
                "resets_at": resets_at,
            }});
            let body = body.to_string();
            let head = Head {
                status,
                retry_after,
                ..Head::default()
            };
            let mut reply = FakeReply::new(head, body.as_bytes());

            decode(chat::Decoder::default(), &mut reply, Moment::from_millis(0)).resets
        };
        let at = Some(Wall::from_millis(1_700_000_000_000));

        assert_eq!(read(429, None, json!(1_700_000_000)), at);
        assert_eq!(read(429, Some(5), json!(1_700_000_000)), None);
        assert_eq!(read(500, None, json!(1_700_000_000)), None);
        assert_eq!(read(429, None, json!("soon")), None);
        assert_eq!(read(429, None, json!(u64::MAX)), None);
    }

    #[test]
    fn non_json_http_error_populates_bounded_sanitized_plain_snippet() {
        let secret = "sk-super-secret-token";
        let html = format!(
            "<html>\n  <head><title>502 Bad Gateway</title></head>\r\n\t<body>\x1b[31mproxy failed for {secret}</body></html>"
        );
        let head = Head {
            status: 502,
            event_stream: false,
            retry_after: Some(5),
            request_id: None,
            affinity: None,
        };
        let mut reply = FakeReply::new(head, html.as_bytes());
        reply.secret = Some(secret);

        let exchange = decode(chat::Decoder::default(), &mut reply, Moment::from_millis(0));
        let err = exchange.result.unwrap_err();
        let message = provider_fact(&err).message.as_deref().unwrap();

        assert_eq!(err.name(), Error::HTTP_STATUS);
        assert_eq!(exchange.retry_after, Some(Duration::from_secs(5)));
        assert!(message.contains("502 Bad Gateway"));
        assert!(message.contains("[redacted]"));
        assert!(!message.contains(secret));
        assert!(!message.contains('\n'));
        assert!(!message.contains('\x1b'));

        // A secret straddling both 512 and 1024 bytes is redacted before clipping.
        let boundary_secret = "sk-straddle-boundary-secret-token";
        let long_body = format!(
            "{} {boundary_secret} {} {boundary_secret}",
            "x".repeat(500),
            "y".repeat(520)
        );
        let mut long_reply = FakeReply::new(
            Head {
                status: 504,
                ..Head::default()
            },
            long_body.as_bytes(),
        );
        long_reply.secret = Some(boundary_secret);
        let long_err = decode(
            chat::Decoder::default(),
            &mut long_reply,
            Moment::from_millis(0),
        )
        .result
        .unwrap_err();
        let long_message = provider_fact(&long_err).message.as_deref().unwrap();
        assert_eq!(long_message.len(), 1024);
        assert!(long_message.contains("[redacted]"));
        assert!(!long_message.contains("sk-straddle"));

        let mut blank_reply = FakeReply::new(
            Head {
                status: 503,
                ..Head::default()
            },
            b"   \r\n\t  ",
        );
        let blank_err = decode(
            chat::Decoder::default(),
            &mut blank_reply,
            Moment::from_millis(0),
        )
        .result
        .unwrap_err();
        assert_eq!(provider_fact(&blank_err).message, None);
    }

    #[test]
    fn decode_reports_tool_call_names_and_anonymous_fallback() {
        let sse_head = Head {
            status: 200,
            event_stream: true,
            ..Head::default()
        };

        // Named tool calls emit Some(name) in order without a spurious None.
        let anthropic_body = [
            json!({"type":"message_start","message":{"id":"m","type":"message","role":"assistant","content":[],"stop_reason":null,"usage":{"input_tokens":1,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t1","name":"shell","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\":\"ls\"}"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t2","name":"mcp","input":{}}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"server\":\"s\"}"}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}),
            json!({"type":"message_stop"}),
        ]
        .iter()
        .map(|v| format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap()))
        .collect::<String>();

        let mut reply = FakeReply::new(sse_head.clone(), anthropic_body.as_bytes());
        let exchange = decode(
            anthropic::Decoder::default(),
            &mut reply,
            Moment::from_millis(0),
        );
        exchange.result.unwrap();
        assert_eq!(reply.calls, [Some("shell".into()), Some("mcp".into())]);

        // Arguments before any name emit None first, then Some(name) when decoded.
        let responses_body = [
            json!({"type":"response.created","response":{"id":"r1"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"fc1","type":"function_call"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc1","delta":"{\"command\":\"id\"}"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"id":"fc1","type":"function_call","call_id":"c1","name":"shell","arguments":"{\"command\":\"id\"}","status":"completed"}}),
            json!({"type":"response.completed","response":{"id":"r1","status":"completed"}}),
        ]
        .iter()
        .map(|v| format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap()))
        .collect::<String>();

        let mut reply = FakeReply::new(sse_head, responses_body.as_bytes());
        let exchange = decode(
            responses::Decoder::default(),
            &mut reply,
            Moment::from_millis(0),
        );
        exchange.result.unwrap();
        assert_eq!(reply.calls, [None, Some("shell".into())]);
    }

    #[test]
    fn progress_is_the_prompt_read_reasoning_text_or_a_call_and_not_a_keepalive() {
        let chunk = |delta: serde_json::Value| json!({"choices":[{"index":0,"delta":delta}]});
        let read = |tokens: u64| {
            let mut chunk = chunk(json!({}));
            chunk["prompt_progress"] = json!({"total": 8192, "processed": tokens});
            chunk
        };
        let call = json!({"index": 0, "id": "c", "type": "function",
                          "function": {"name": "shell", "arguments": "{}"}});
        // Four are progress: the first report of the prompt read, a report
        // that it read more, reasoning and a call. A role, an empty delta, a
        // report that repeats the last, and the keepalive before each are not.
        let chunks = [
            chunk(json!({"role": "assistant"})),
            read(0),
            read(0),
            read(4096),
            chunk(json!({})),
            chunk(json!({"reasoning": "r"})),
            chunk(json!({"tool_calls": [call]})),
        ];
        let body: String = chunks
            .iter()
            .map(|chunk| format!(": keepalive\n\ndata: {chunk}\n\n"))
            .collect();
        let head = Head {
            status: 200,
            event_stream: true,
            ..Head::default()
        };

        let mut reply = FakeReply::new(head, body.as_bytes());
        decode(chat::Decoder::default(), &mut reply, Moment::from_millis(0));

        assert_eq!(reply.progressed, 4);
    }

    #[test]
    fn framing_is_active_only_mid_event_and_at_finish() {
        struct ChunkedReply {
            chunks: Vec<&'static [u8]>,
            index: usize,
            bytes: usize,
            active: bool,
            reads: Vec<bool>,
        }
        impl Read for ChunkedReply {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.reads.push(self.active);
                let Some(chunk) = self.chunks.get(self.index) else {
                    return Ok(0);
                };
                self.index += 1;
                buf[..chunk.len()].copy_from_slice(chunk);
                self.bytes += chunk.len();
                Ok(chunk.len())
            }
        }
        impl Reply for ChunkedReply {
            fn provider_error(&self, error: Error, _provider: Provider) -> Error {
                error
            }
            fn head(&self) -> Head {
                Head {
                    status: 200,
                    event_stream: true,
                    ..Head::default()
                }
            }
            fn bytes(&self) -> usize {
                self.bytes
            }
            fn now(&self) -> Moment {
                Moment::from_millis(10)
            }
            fn observe(&mut self, _event: Event) -> Result<()> {
                Ok(())
            }
            fn framing(&mut self, active: bool) {
                self.active = active;
            }
        }

        let mut reply = ChunkedReply {
            chunks: vec![
                // Standalone keepalive comments (blank-line and single-line) reset to idle.
                b": ping\n\n",
                b": ping\n",
                // A single event split mid-line, then trailing blank line in another read.
                b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":",
                b"\"ok\"},\"finish_reason\":\"stop\"}]}\n",
                b"\n",
                // Keepalive coalesced with the start of a split event.
                b": ping\n\ndata: [DO",
                b"NE]\n\n",
            ],
            index: 0,
            bytes: 0,
            active: false,
            reads: Vec::new(),
        };

        let exchange = decode(chat::Decoder::default(), &mut reply, Moment::from_millis(0));
        assert_eq!(
            exchange.result.unwrap().message.content.as_deref(),
            Some("ok")
        );
        assert!(!reply.active);
        assert_eq!(
            reply.reads,
            vec![
                false, // start of stream -> ": ping\n\n"
                false, // after ": ping\n\n" -> ": ping\n"
                false, // after ": ping\n" -> first half of data line
                true,  // mid-line -> rest of data line
                true,  // after data line, waiting for blank line -> "\n"
                false, // after completed event -> ": ping\n\ndata: [DO"
                true,  // mid-line after coalesced keepalive -> "NE]\n\n"
                true,  // Events::finish_with draining EOF after [DONE]
            ]
        );
    }

    #[test]
    fn protocol_milestones_count_as_progress_without_counting_pings_or_openers() {
        let head = Head {
            status: 200,
            event_stream: true,
            ..Head::default()
        };

        // Gemini chat shim: `</thought>` closing tag and `finish_reason` count,
        // while role-only and empty deltas do not.
        let gemini_chat = [
            json!({"choices":[{"index":0,"delta":{"role":"assistant"}}]}),
            json!({"choices":[{"index":0,"delta":{"content":"<thought>plan"}}]}),
            json!({"choices":[{"index":0,"delta":{}}]}),
            json!({"choices":[{"index":0,"delta":{"content":"</thought>"}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
        ]
        .iter()
        .map(|chunk| format!("data: {chunk}\n\n"))
        .collect::<String>()
            + "data: [DONE]\n\n";
        let mut reply = FakeReply::new(head.clone(), gemini_chat.as_bytes());
        decode(
            chat::Decoder::new(Dialect::Gemini),
            &mut reply,
            Moment::from_millis(0),
        );
        // 1: <thought>plan, 2: </thought>, 3: finish_reason: stop
        assert_eq!(reply.progressed, 3);

        // Anthropic: `message_start`, `ping`, and null `stop_reason` are not progress;
        // block start/stop, signature delta, and stop_reason are.
        let anthropic_sse = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"stop_reason\":null}}\n\n",
            "event: ping\n",
            "data: {\"type\":\"ping\"}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"plan\"}}\n\n",
            "event: ping\n",
            "data: {\"type\":\"ping\"}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_1\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":null}}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let mut reply = FakeReply::new(head.clone(), anthropic_sse.as_bytes());
        decode(
            anthropic::Decoder::default(),
            &mut reply,
            Moment::from_millis(0),
        )
        .result
        .unwrap();
        // 1: start(thinking), 2: thinking_delta, 3: signature_delta, 4: stop(0),
        // 5: start(text), 6: text_delta, 7: stop(1), 8: stop_reason(end_turn)
        assert_eq!(reply.progressed, 8);

        // OpenAI Responses: `response.created` and repeated `reasoning_summary_text.done`
        // do not count; item added/done and the first summary done per reasoning slot do.
        let responses_sse = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\"}}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\"}}\n\n",
            "event: response.reasoning_summary_text.delta\n",
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,\"item_id\":\"rs_1\",\"delta\":\"plan\"}\n\n",
            "event: response.reasoning_summary_text.done\n",
            "data: {\"type\":\"response.reasoning_summary_text.done\",\"output_index\":0,\"item_id\":\"rs_1\"}\n\n",
            "event: response.reasoning_summary_text.done\n",
            "data: {\"type\":\"response.reasoning_summary_text.done\",\"output_index\":0,\"item_id\":\"rs_1\"}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"status\":\"completed\",\"summary\":[]}}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"id\":\"m_1\",\"type\":\"message\"}}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":1,\"item_id\":\"m_1\",\"delta\":\"ok\"}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"id\":\"m_1\",\"type\":\"message\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"output\":[{\"id\":\"rs_1\",\"type\":\"reasoning\",\"status\":\"completed\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"plan\"}]},{\"id\":\"m_1\",\"type\":\"message\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n",
        );
        let mut reply = FakeReply::new(head.clone(), responses_sse.as_bytes());
        decode(
            responses::Decoder::default(),
            &mut reply,
            Moment::from_millis(0),
        )
        .result
        .unwrap();
        // 1: added(rs_1), 2: reasoning delta, 3: first summary done (second ignored),
        // 4: done(rs_1), 5: added(m_1), 6: text delta, 7: done(m_1), 8: completed
        assert_eq!(reply.progressed, 8);

        // Gemini Interactions: `interaction.created` and `interaction.status_update`
        // do not count; step start/stop, thought signature, and completion do.
        let gemini_sse = concat!(
            "event: interaction.created\n",
            "data: {\"interaction\":{\"object\":\"interaction\",\"model\":\"m\"},\"event_type\":\"interaction.created\"}\n\n",
            "event: interaction.status_update\n",
            "data: {\"status\":\"in_progress\",\"event_type\":\"interaction.status_update\"}\n\n",
            "event: step.start\n",
            "data: {\"index\":0,\"step\":{\"type\":\"thought\"},\"event_type\":\"step.start\"}\n\n",
            "event: step.delta\n",
            "data: {\"index\":0,\"delta\":{\"content\":{\"text\":\"plan\",\"type\":\"text\"},\"type\":\"thought_summary\"},\"event_type\":\"step.delta\"}\n\n",
            "event: step.delta\n",
            "data: {\"index\":0,\"delta\":{\"signature\":\"sig_1\",\"type\":\"thought_signature\"},\"event_type\":\"step.delta\"}\n\n",
            "event: step.stop\n",
            "data: {\"index\":0,\"event_type\":\"step.stop\"}\n\n",
            "event: step.start\n",
            "data: {\"index\":1,\"step\":{\"type\":\"model_output\"},\"event_type\":\"step.start\"}\n\n",
            "event: step.delta\n",
            "data: {\"index\":1,\"delta\":{\"text\":\"ok\",\"type\":\"text\"},\"event_type\":\"step.delta\"}\n\n",
            "event: step.stop\n",
            "data: {\"index\":1,\"event_type\":\"step.stop\"}\n\n",
            "event: interaction.completed\n",
            "data: {\"interaction\":{\"status\":\"completed\"},\"event_type\":\"interaction.completed\"}\n\n",
            "event: done\n",
            "data: [DONE]\n\n",
        );
        let mut reply = FakeReply::new(head, gemini_sse.as_bytes());
        decode(
            crate::gemini::Decoder::default(),
            &mut reply,
            Moment::from_millis(0),
        )
        .result
        .unwrap();
        // 1: start(thought), 2: summary, 3: signature, 4: stop(0),
        // 5: start(model_output), 6: text, 7: stop(1), 8: completed
        assert_eq!(reply.progressed, 8);
    }
}
