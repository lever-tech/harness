//! The model call: the request, its attempts, and what a broken stream keeps.
use super::{Event, Failure, Turn};
use crate::session::{Attempt, Frame, History, Record};
use crate::{
    auth, base64, cancel,
    config::Config,
    conversation::{Message, Role},
    error::{Error, Fact, PathLabel, Result},
    file::{self, Directory, Open},
    http::{Request, Response, Url},
    json,
    media::{self, FILE_LIMIT, Urls},
    text,
    usage::Speed,
    wire::{self, Decode, ModelResult, Native, Reasoning, Wire, anthropic, chat, responses},
};
use std::{
    io::{BufReader, Read},
    os::unix::ffi::OsStrExt,
    path::Path,
    time::{Duration, Instant},
};

/// Bytes one model stream may carry. A stream spends about 200 bytes of
/// framing per token, so this fits a million tokens of output; what is kept
/// of it has its own, smaller limits.
const STREAM_LIMIT: usize = 256 * 1024 * 1024;
/// The first retry's delay, which each further one doubles up to the
/// ceiling. A provider's longer wait than the ceiling fails at once.
const RETRY_BASE: Duration = Duration::from_millis(500);
const RETRY_CEILING: Duration = Duration::from_secs(8);

impl Turn<'_, '_> {
    fn headers(&self) -> Result<Vec<(String, String)>> {
        let mut headers = vec![("accept".into(), "text/event-stream".into())];
        let claude = self.frame().wire == Wire::AnthropicMessages;
        if claude {
            headers.push(("anthropic-version".into(), "2023-06-01".into()));
        }
        if let Some(key) = &self.key {
            headers.push(match claude {
                true => ("x-api-key".into(), key.to_string()),
                false => ("authorization".into(), format!("Bearer {key}")),
            });
        }
        let endpoint = &self.frame().endpoint;
        headers.extend(backend(endpoint, self.key.as_deref(), &self.path));
        Ok(headers)
    }
    /// One model call: up to `retry_max + 1` attempts, plus one after a 401
    /// with the key command run again. After a broken stream the text so far
    /// is recorded as an assistant message, so the next attempt continues from
    /// exactly what the user saw; otherwise every attempt sends the same body.
    /// Claude takes no reply to continue, so there a retry drops that text.
    /// A failure of the request itself sets `request_failed`.
    pub(super) fn respond(&mut self) -> Result<ModelResult> {
        let request = self
            .headers()
            .and_then(|headers| Ok((headers, self.body()?)));
        let (mut headers, mut body) = request.inspect_err(|_| self.request_failed = true)?;
        let (mut attempt, mut retries, mut renewed) = (0, 0, false);
        loop {
            cancel::check(self.flag)?;
            self.emit(Event::Requested)?;
            let started = self.client.clock().moment();
            let Exchange {
                result,
                content,
                reasoning,
                status,
                retry_after,
                bytes,
                output_ms,
                answer_ms,
            } = match self.frame().wire {
                Wire::ChatCompletions => self.attempt::<chat::Decoder>(&headers, &body),
                Wire::OpenaiResponses => self.attempt::<responses::Decoder>(&headers, &body),
                Wire::AnthropicMessages => self.attempt::<anthropic::Decoder>(&headers, &body),
            };
            // A short-lived key may have expired since the turn began.
            let renew = status == 401 && !renewed && self.cfg.profile.api_key_command.is_some();
            // The provider's wait counts, unless it is longer than the
            // longest retry delay: then the request fails now, with the wait
            // in its error.
            let wait = retry_after.unwrap_or_default();
            let retryable =
                (result.as_ref()).is_err_and(|e| retryable(e, status)) && wait <= RETRY_CEILING;
            let delay = match renew {
                true => Some(Duration::ZERO),
                false => (retryable && retries < self.cfg.file.retry_max.0)
                    .then(|| backoff(retries).max(wait)),
            };
            let Failure { error, detail, at } = Failure::of(&result);
            let reply = result.as_ref().ok();
            let timings = reply.map(|r| r.speed).filter(|s| *s != Speed::default());
            let usage = reply.and_then(|r| r.usage);
            // The profile's price for the model the request went to, when
            // the provider sends none, or sends a zero against real tokens.
            let frame = self.frame();
            let estimate = (usage.filter(|u| !u.reports_cost()))
                .zip(super::rates(self.cfg, &frame.model))
                .and_then(|(usage, cost)| usage.estimate(&cost, frame.cache_ttl));
            self.log(Record::Attempt(Attempt {
                attempt: attempt + 1,
                http_status: status,
                error,
                detail,
                at,
                bytes,
                ms: self.client.clock().since_moment(started),
                retry_ms: delay.map(|d| d.as_millis() as u64),
                output_ms,
                answer_ms,
                usage,
                cost_usd_estimate: estimate,
                timings,
                body_sha256: body.sha256.clone(),
                unsent_thinking: body.unsent,
            }))?;
            let error = match result {
                Ok(mut result) => {
                    // Where the reply came from and what came before it, so
                    // its state goes back only while that holds.
                    if let Some(state) = &mut result.message.provider_state {
                        state.endpoint.clone_from(&self.frame().endpoint);
                        state.model.clone_from(&self.frame().model);
                        state.prefix.clone_from(&body.prefix);
                    }
                    return Ok(result);
                }
                Err(error) => error,
            };
            // Text still trusted: a fault that left a stream which framed
            // correctly, or a cancellation mid-stream. A semantic finish
            // keeps nothing: it carries no reply.
            // The next attempt then sends the conversation with that text.
            let cancelled = error.name() == "Cancelled";
            // A completed empty answer is retried unchanged, even if it
            // streamed thinking. Only a broken stream/cancel keeps a prefix.
            let empty = error.name() == "EmptyResponse";
            let dropped = (empty && (!content.is_empty() || !reasoning.is_empty()))
                || (self.frame().wire == Wire::AnthropicMessages
                    && !cancelled
                    && !content.is_empty());
            if (retryable || cancelled)
                && !empty
                && self.keep_shown(content, reasoning, cancelled)?
            {
                body = self.body().inspect_err(|_| self.request_failed = true)?;
            }
            let Some(delay) = delay else {
                self.request_failed = error.name() != "Cancelled";
                return Err(error);
            };
            if dropped {
                self.emit(Event::Dropped)?;
            }
            self.client.clock().sleep(self.flag, delay)?;
            if renew {
                self.renew_key()
                    .inspect_err(|_| self.request_failed = true)?;
                headers = self.headers()?;
                renewed = true;
            } else {
                retries += 1;
            }
            attempt += 1;
        }
    }
    /// Runs the key command again, for a key that expired during the turn.
    /// Commands lose any variable that holds either key: both were fetched.
    fn renew_key(&mut self) -> Result<()> {
        let command = self
            .cfg
            .profile
            .api_key_command
            .as_deref()
            .unwrap_or_default();
        let key = super::api_key(self.cfg, command, self.flag, self.client.clock())?;
        self.key = Some(key);
        Ok(())
    }
    /// Record the text a broken stream showed, if any. Its tool calls are
    /// never kept, run, or sent back. Claude refuses a request that ends in
    /// its own reply, so there the text is kept only when cancelled: the
    /// user's next prompt follows it. A retry drops it, and says so.
    fn keep_shown(&mut self, content: String, reasoning: String, cancelled: bool) -> Result<bool> {
        let wire = self.frame().wire;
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
        self.record(message)?;
        Ok(true)
    }
    /// The newest frame, which a started session always has: where requests
    /// go, how, and what they carry.
    pub(super) fn frame(&self) -> &Frame {
        self.session
            .history
            .frame
            .as_ref()
            .expect("a session starts with a frame")
    }
    /// The request body for the conversation so far, its files read back.
    fn body(&self) -> Result<Body> {
        let (cfg, messages) = (self.cfg, &self.session.history.messages);
        let mut urls = urls(&cfg.profile.media, messages, &self.session.dir)?;
        body(self.frame(), messages, &mut urls, &self.path)
    }
    fn attempt<D: Decode + Default>(
        &mut self,
        headers: &[(String, String)],
        body: &Body,
    ) -> Exchange {
        let cfg = self.cfg;
        let request = Request {
            body: &body.bytes,
            headers,
            timeout_ms: cfg.file.idle_timeout_s.0 * 1000,
            response_limit: STREAM_LIMIT,
            ..Request::default()
        };
        let mut decoder = D::default();
        let endpoint = self.frame().endpoint.clone();
        let flag = self.flag;
        // No record is written while an attempt streams, so one mark before
        // it holds for every line the attempt reports.
        self.mark();
        // Streamed text is a live line too: report it the way the turn
        // reports everything else.
        let mut emit = |event: Event| self.sink.report(event);
        let (mut shown, mut status, mut bytes) = ((0, 0), 0, 0);
        let mut retry_after = None;
        let mut request_id = None;
        let mut timed = Timed::default();
        let clock = self.client.clock();
        let started = clock.now();
        let result = (self.client.post(&endpoint, request, flag))
            .and_then(|mut response| {
                status = response.status;
                request_id = response.request_id.take();
                // Only a wait for a fault that may pass counts.
                retry_after = (response.retry_after)
                    .filter(|_| matches!(status, 429 | 500..=599))
                    .map(Duration::from_secs);
                let result = match status {
                    200 if response.event_stream => {
                        let result =
                            wire::decode(&mut decoder, BufReader::new(&mut response), &mut |d| {
                                let now = clock.now();
                                let first = timed.any.is_none();
                                timed.saw(d.streamed(), now);
                                if first && timed.any.is_some() {
                                    (emit)(Event::Generating)?;
                                }
                                show(d, &mut shown, now - started, &mut emit)
                            });
                        if let Some(line) = decoder.failure().and_then(provider_line) {
                            (emit)(Event::Warning {
                                content: format!("provider: {line}"),
                            })?;
                        }
                        result
                    }
                    _ => {
                        // Shown, never recorded: a body may echo request
                        // text, and the debug log keeps only names.
                        if let Some(line) = provider_message(&mut response) {
                            (emit)(Event::Warning {
                                content: format!("provider {status}: {line}"),
                            })?;
                        }
                        // A 200 that is not a stream gets the same body on
                        // a repeat: final, not a broken stream.
                        if status == 200 {
                            return Err(Error::new("NotEventStream"));
                        }
                        let error = Error::new("HttpStatus").with(Fact::Status(status));
                        Err(match retry_after {
                            Some(wait) => error
                                .with(Fact::Detail("retry after", format!("{}s", wait.as_secs()))),
                            None => error,
                        })
                    }
                };
                bytes = response.bytes;
                result
            })
            .and_then(|()| decoder.result());
        // A reply that reuses an earlier call ID cannot be answered.
        let transcript = &self.session.history.transcript;
        let result = result.and_then(|r| transcript.check(&r.message).map(|()| r));
        let result = cancel::check(flag).and(result);
        // The provider's name for the request, for its support: every
        // failure after its reply began names it.
        let result = match &request_id {
            Some(id) => result.map_err(|e| e.with(Fact::Detail("request id", id.clone()))),
            None => result,
        };
        let (text, thought) = decoder.shown();
        let ms = |span: Option<(Instant, Instant)>| {
            span.map(|(first, last)| [first, last].map(|at| (at - started).as_millis() as u64))
        };
        Exchange {
            result,
            content: text[..shown.0].into(),
            reasoning: thought[..shown.1].into(),
            status,
            retry_after,
            bytes,
            output_ms: ms(timed.any),
            answer_ms: ms(timed.answer),
        }
    }
}

/// A request body, built once for all attempts that send it.
struct Body {
    bytes: Vec<u8>,
    /// The first 8 bytes of its SHA-256, as 16 hex characters: a stable
    /// fingerprint that shows cache hits and prefix breaks without ever
    /// carrying request text into a log.
    sha256: String,
    /// The hash of all it sends, for the reply's `Replay::prefix`.
    prefix: Option<String>,
    /// Replies whose thinking it leaves out.
    unsent: usize,
}
/// One model request: its result, the text and reasoning shown before it,
/// its HTTP status, the wait it asked for, its body size, and when its output
/// and its answer alone first and last grew, in ms since it began.
struct Exchange {
    result: Result<ModelResult>,
    content: String,
    reasoning: String,
    status: u16,
    /// How long the provider asked to wait, after a 429 or 5xx.
    retry_after: Option<Duration>,
    bytes: usize,
    output_ms: Option<[u64; 2]>,
    answer_ms: Option<[u64; 2]>,
}
/// When a stream's output first and last grew: all of it, and the answer
/// alone.
#[derive(Default)]
struct Timed {
    seen: (usize, usize),
    any: Option<(Instant, Instant)>,
    answer: Option<(Instant, Instant)>,
}
impl Timed {
    fn saw(&mut self, (answer, reasoning): (usize, usize), now: Instant) {
        let grow = |span: &mut Option<(Instant, Instant)>| span.get_or_insert((now, now)).1 = now;
        if answer > self.seen.0 {
            grow(&mut self.answer);
        }
        if (answer, reasoning) != self.seen {
            grow(&mut self.any);
        }
        self.seen = (answer, reasoning);
    }
}
/// Emit the text and reasoning added since `shown`, then advance it. Each
/// reasoning event carries how far into the attempt it arrived, so the UI can
/// say how long the thinking took.
fn show(
    decoder: &impl Decode,
    (content, reasoning): &mut (usize, usize),
    elapsed: Duration,
    emit: &mut dyn FnMut(Event) -> Result<()>,
) -> Result<()> {
    let (text, thought) = decoder.shown();
    if thought.len() > *reasoning {
        emit(Event::Reasoning {
            content: thought[*reasoning..].to_owned(),
            elapsed_ms: elapsed.as_millis() as u64,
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

/// The conversation's files as data URLs, each read back and checked: still
/// there, unchanged, and of a type in `taken`.
fn urls(taken: &[media::Kind], messages: &[Message], dir: &Directory) -> Result<Urls> {
    let mut urls = Urls::default();
    for media in messages.iter().flat_map(|m| &m.files) {
        let name = media.file();
        let path = dir.path().join(&name);
        let fail = |error: &'static str| Error::new(error).path(&path);
        if !taken.contains(&media.kind) {
            return Err(fail("UnsupportedMedia"));
        }
        if urls.again(&media.sha256) {
            continue;
        }
        let file =
            file::missing(dir.file(&name, Open::Read))?.ok_or_else(|| fail("MissingMedia"))?;
        let bytes = file::read_all(file, FILE_LIMIT).map_err(|error| error.path(&path))?;
        if media::sha256(&bytes) != media.sha256 {
            return Err(fail("MediaChanged"));
        }
        urls.insert(media.sha256.clone(), media.url(&bytes));
    }
    Ok(urls)
}

/// The request body `frame` makes, with its extra fields.
fn body(frame: &Frame, messages: &[Message], urls: &mut Urls, session: &Path) -> Result<Body> {
    let cache_key = session_id(session);
    let ttl = frame.cache_ttl.unwrap_or_default();
    let tools = frame.tools.clone();
    let to = wire::Target {
        endpoint: &frame.endpoint,
        model: &frame.model,
        max_tokens: frame.max_tokens,
        effort: frame.effort,
        cache_key: &cache_key,
        cache_ttl: ttl,
        reasoning: reasoning(&frame.endpoint),
    };
    let mut request = frame.wire.request(&to, tools, messages, urls)?;
    if let (Some(extra), Some(body)) = (&frame.extra_body, request.body.as_object_mut()) {
        body.extend(extra.clone());
    }
    let bytes = json::encode(&request.body, crate::http::BODY_LIMIT)?;
    Ok(Body {
        sha256: fingerprint(&bytes),
        bytes,
        prefix: request.prefix,
        unsent: request.unsent,
    })
}
/// Replies whose thinking the next request of the session at `path` would
/// leave out, as history before them changed or another model wrote it.
pub fn unsent(cfg: &Config, history: &History, dir: &Directory, path: &Path) -> Result<usize> {
    let Some(frame) = &history.frame else {
        return Ok(0);
    };
    let messages = &history.messages;
    let mut urls = urls(&cfg.profile.media, messages, dir)?;
    Ok(body(frame, messages, &mut urls, path)?.unsent)
}
/// Replies whose thinking a request with `frame` would leave out, in the
/// session at `path`: seals that do not go, and reasoning a changed prefix
/// drops. The target profile's media policy and files are checked too.
pub fn dropped(
    frame: &Frame,
    messages: &[Message],
    path: &Path,
    taken: &[media::Kind],
) -> Result<usize> {
    let dir = Directory::open(path)?;
    // The frame's instructions are the system message, as recording it makes.
    let mut messages = messages.to_vec();
    match messages.first_mut() {
        Some(system) => *system = frame.system(),
        None => messages.push(frame.system()),
    }
    let mut urls = urls(taken, &messages, &dir)?;
    Ok(body(frame, &messages, &mut urls, path)?.unsent)
}

/// The first 8 bytes of a request body's SHA-256, as 16 lowercase hex
/// characters. Enough to tell one body from another in a log without being
/// reversible, so a prefix that broke the cache is visible and no request
/// text is ever recorded.
fn fingerprint(body: &[u8]) -> String {
    let digest = crate::file::sha256(body);
    let hex = |byte: u8| format!("{byte:02x}");
    (digest[..8].iter()).map(|byte| hex(*byte)).collect()
}

/// A per-session ID for prompt caches: a hash of the session path, stable
/// across turns and restarts, that does not reveal the path.
fn session_id(session: &Path) -> String {
    base64::encode(&crate::file::sha256(session.as_os_str().as_bytes()))
}
/// The name a backend reads a replayed reply's reasoning under. OpenCode's
/// gateway runs thinking-mode models behind Chat Completions and checks each
/// assistant message for `reasoning_content`, so there the field is sent even
/// empty, which keeps a reply that streamed no thinking from failing the next
/// request. Every other endpoint takes `reasoning`, as OpenAI-compatible
/// servers stream it.
fn reasoning(endpoint: &str) -> Reasoning {
    let host = Url::parse(endpoint)
        .ok()
        .filter(|url| url.scheme == "https")
        .map(|url| url.host);
    match host.as_deref() {
        Some("opencode.ai") => Reasoning::Content,
        _ => Reasoning::Text,
    }
}
/// OpenCode routes and caches by a per-conversation ID and asks clients to
/// send one in a header. No other origin receives that header.
/// The headers a known backend wants, by its HTTPS host.
fn backend(endpoint: &str, key: Option<&str>, path: &Path) -> Vec<(String, String)> {
    let url = Url::parse(endpoint)
        .ok()
        .filter(|url| url.scheme == "https");
    match url.as_ref().map(|url| url.host.as_str()) {
        Some("opencode.ai") => vec![("x-opencode-session".into(), session_id(path))],
        Some("chatgpt.com") => auth::chatgpt::headers(key),
        _ => Vec::new(),
    }
}

/// Faults that left no reply and may leave one on a repeat: drops, timeouts,
/// a stream cut before its end, an empty reply, provider errors, retryable HTTP
/// statuses, and tool calls that cannot be answered (no usable or a reused ID,
/// too many). Malformed data, authorization, and a reply the provider ended
/// itself — a cap, a filter, a refusal — are final: the same request gets the
/// same bytes.
fn retryable(error: &Error, status: u16) -> bool {
    match error.name() {
        "LookupFailed" | "ConnectFailed" | "TransportFailed" | "RequestTimeout"
        | "IncompleteStream" | "EmptyResponse" | "ProviderError" | "InvalidToolCall"
        | "DuplicateToolCall" | "ToolLimit" => true,
        // Request timeout, too-early, rate limit, or any server error.
        "HttpStatus" => matches!(status, 408 | 425 | 429 | 500..=599),
        _ => false,
    }
}

/// The message a failed request's JSON body names, if any. Bounded, so a body
/// cannot flood the terminal or the caller.
fn provider_message(response: &mut Response<'_>) -> Option<String> {
    const BODY: u64 = 8 * 1024;
    let mut bytes = Vec::new();
    let mut reader = (&mut *response).take(BODY);
    reader.read_to_end(&mut bytes).ok()?;
    let value = json::value(&bytes).ok()?;
    let message = json::text(json::field(&value, "error").ok()?, "message").ok()?;
    provider_line(message)
}
/// A provider's own words on one line, with a mark when they were cut.
/// Control and bidi characters become spaces, and empty is `None`.
fn provider_line(message: &str) -> Option<String> {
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
/// `base * 2^attempt` for the zero-based attempt, saturating at `ceiling`.
fn backoff(attempt: u32) -> Duration {
    (RETRY_BASE * (1 << attempt.min(16))).min(RETRY_CEILING)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_provider_message_is_one_bounded_safe_line() {
        assert_eq!(
            provider_line("Upstream failed:\n  this model\ttrains on data. ").as_deref(),
            Some("Upstream failed: this model trains on data.")
        );
        assert_eq!(provider_line(" \n\t "), None);
        let long = "x".repeat(400);
        let line = provider_line(&long).unwrap();
        assert_eq!(line, format!("{} …", "x".repeat(200)));
        let escaped = provider_line("a\u{1b}[31mred\u{7}").unwrap();
        assert_eq!(escaped, "a [31mred");
    }

    #[test]
    fn session_id_is_stable_and_hides_the_path() {
        let path = Path::new("/home/user/private-project/session-001");
        let value = session_id(path);
        assert_eq!(value.len(), 43);
        assert!(!value.contains("private-project"));
        assert_eq!(session_id(path), value);
        assert_ne!(session_id(Path::new("/other")), value);
    }
    #[test]
    fn backend_headers_go_only_to_their_host() {
        let names = |endpoint: &str, key: Option<&str>| -> Vec<String> {
            let headers = backend(endpoint, key, Path::new("/s"));
            headers
                .into_iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect()
        };
        let opencode = |endpoint: &str| names(endpoint, None).len() == 1;
        assert!(opencode("https://opencode.ai/zen/go/v1/chat/completions"));
        let codex = "https://chatgpt.com/backend-api/codex/responses";
        assert_eq!(names(codex, Some("opaque")), ["originator=harness"]);
        let claims = r#"{"https://api.openai.com/auth":{"chatgpt_account_id":"acct-1"}}"#;
        let jwt = format!("e30.{}.sig", base64::encode(claims.as_bytes()));
        let both = ["originator=harness", "chatgpt-account-id=acct-1"];
        assert_eq!(names(codex, Some(&jwt)), both);
        let bad = r#"{"https://api.openai.com/auth":{"chatgpt_account_id":"a
x: y"}}"#;
        let jwt = format!("e30.{}.sig", base64::encode(bad.as_bytes()));
        assert_eq!(names(codex, Some(&jwt)), ["originator=harness"]);
        assert!(names("http://chatgpt.com/backend-api/codex/responses", Some("k")).is_empty());
        for other in [
            "http://opencode.ai/zen/go/v1/chat/completions",
            "https://api.opencode.ai/v1/chat/completions",
            "https://opencode.ai.example.com/v1/chat/completions",
            "https://openrouter.ai/api/v1/chat/completions",
            "http://127.0.0.1:8080/v1/chat/completions",
        ] {
            assert!(!opencode(other), "{other}");
        }
    }
    /// The rule reaches the wire: a request body built for an OpenCode
    /// endpoint names a replayed thinking as `reasoning_content`.
    #[test]
    fn a_body_for_a_thinking_mode_backend_carries_its_field() {
        let mut reply = Message::text(Role::Assistant, "answer".into());
        reply.reasoning = Some("half".into());
        let messages = [
            Message::text(Role::System, "rules".into()),
            Message::text(Role::User, "go".into()),
            reply,
        ];
        let frame = |endpoint: &str| Frame {
            endpoint: endpoint.into(),
            wire: Wire::ChatCompletions,
            model: "m".into(),
            effort: None,
            max_tokens: None,
            instructions: "rules".into(),
            tools: Vec::new(),
            extra_body: None,
            cache_ttl: None,
        };
        let opencode = frame("https://opencode.ai/zen/go/v1/chat/completions");
        let opencode =
            super::body(&opencode, &messages, &mut Urls::default(), Path::new("/s")).unwrap();
        let sent = json::value(&opencode.bytes).unwrap();
        assert_eq!(sent["messages"][2]["reasoning_content"], "half");
        assert!(sent["messages"][2].get("reasoning").is_none());
        // A loopback peer, which every offline test sends to, keeps the
        // field its streams carry.
        let local = frame("http://127.0.0.1:1/v1/chat/completions");
        let local = super::body(&local, &messages, &mut Urls::default(), Path::new("/s")).unwrap();
        let sent = json::value(&local.bytes).unwrap();
        assert_eq!(sent["messages"][2]["reasoning"], "half");
        assert!(sent["messages"][2].get("reasoning_content").is_none());
    }
    /// A thinking-mode gateway checks every replayed assistant message for
    /// its own reasoning field; every other endpoint takes the usual one.
    #[test]
    fn the_backend_decides_the_reasoning_field() {
        for (endpoint, expected) in [
            (
                "https://opencode.ai/zen/go/v1/chat/completions",
                Reasoning::Content,
            ),
            (
                "https://openrouter.ai/api/v1/chat/completions",
                Reasoning::Text,
            ),
            ("http://127.0.0.1:8080/v1/chat/completions", Reasoning::Text),
            (
                "http://opencode.ai/zen/go/v1/chat/completions",
                Reasoning::Text,
            ),
            ("https://opencode.ai.example.com/v1", Reasoning::Text),
        ] {
            assert_eq!(reasoning(endpoint), expected, "{endpoint}");
        }
    }
    /// tests/faults.rs drives the rest of the retry rules through a provider
    /// that fails at random; these faults it cannot cause.
    #[test]
    fn faults_a_loopback_peer_cannot_cause_are_classified() {
        for (name, expected) in [
            ("LookupFailed", true),
            ("ConnectFailed", true),
            ("UntrustedCertificate", false),
            ("DuplicateToolCall", true),
            ("UnsupportedResponse", false),
            ("Cancelled", false),
        ] {
            assert_eq!(retryable(&Error::new(name), 0), expected, "{name}");
        }
    }
}
