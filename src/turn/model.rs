//! The model call: the request, its attempts, and what a broken stream keeps.
use super::{Event, Failure, Turn};
use lh_core::{
    base64,
    conversation::{Message, Role},
    digest::hex,
    json, text,
    url::Url,
    usage::{Speed, Usage},
};
use lh_core::{
    error::{Error, Fact, Result},
    media::{FILE_LIMIT, Urls},
};
use lh_core::{
    history::History,
    record::{Attempt, Frame, Record},
    wire::{self, Decode, ModelResult, Reasoning, Wire, anthropic, chat, responses},
};
use lh_host::{
    auth, cancel,
    config::Config,
    error::PathLabel,
    file::{self, Directory, Open},
    http::{Request, Response},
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
        headers.extend(backend(
            endpoint,
            self.key.as_deref(),
            &self.path,
            self.codex_turn_state.as_deref(),
        ));
        Ok(headers)
    }
    /// One model call: up to `retry_max + 1` attempts, plus one after a 401
    /// with the key command run again. After a broken stream the text so far
    /// is recorded as an assistant message, so the next attempt continues from
    /// exactly what the user saw; otherwise every attempt sends the same body.
    /// Claude takes no reply to continue, so there a retry drops that text.
    /// A failure of the request itself sets `request_failed`.
    pub(super) fn respond(&mut self) -> Result<ModelResult> {
        let mut body = self.body().inspect_err(|_| self.request_failed = true)?;
        let (mut attempt, mut retries, mut renewed) = (0, 0, false);
        loop {
            cancel::check(self.flag)?;
            // A response head may have supplied routing state even when its
            // body failed. Every attempt must see the first captured value.
            let headers = self.headers().inspect_err(|_| self.request_failed = true)?;
            if let Some(lane) = &self.sink.warming {
                if self.cfg.file.cache_warming == lh_core::warming::Mode::Off {
                    lane.invalidate("disabled");
                } else {
                    match crate::warming::request::prepare(
                        self.cfg,
                        self.frame(),
                        &body.bytes,
                        headers.clone(),
                        self.session.bytes(),
                    ) {
                        Ok(prepared) => lane.real_request(prepared),
                        Err(error) => lane.invalidate(error.name()),
                    }
                }
            }
            self.emit(Event::Requested)?;
            let started = self.client.clock().moment();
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
                metering,
            } = match self.frame().wire {
                Wire::ChatCompletions => self.attempt::<chat::Decoder>(&headers, &body),
                Wire::OpenaiResponses => self.attempt::<responses::Decoder>(&headers, &body),
                Wire::AnthropicMessages => self.attempt::<anthropic::Decoder>(&headers, &body),
            };
            if let Some(lane) = &self.sink.warming {
                lane.real_usage(metering);
            }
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
                false => (retryable && retries < self.cfg.file.retry_max)
                    .then(|| backoff(retries).max(wait)),
            };
            let Failure { error, detail, at } = Failure::of(&result);
            let reply = result.as_ref().ok();
            let timings = reply.map(|r| r.speed).filter(|s| *s != Speed::default());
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
            let cancelled = error.name() == Error::CANCELLED;
            // A completed empty answer is retried unchanged, even if it
            // streamed thinking. Only a broken stream/cancel keeps a prefix.
            let empty = error.name() == Error::EMPTY_RESPONSE;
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
                self.request_failed = error.name() != Error::CANCELLED;
                return Err(error);
            };
            if dropped {
                self.emit(Event::Dropped)?;
            }
            self.client.clock().sleep(self.flag, delay)?;
            if renew {
                self.renew_key()
                    .inspect_err(|_| self.request_failed = true)?;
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
        // The key the provider just refused, again: sending it would only
        // be refused again.
        if self.key.as_ref() == Some(&key) {
            let error = Error::new("KeyRejected")
                .with(Fact::Status(401))
                .with(Fact::Reason(
                    "the key command printed the refused key again".into(),
                ));
            return Err(super::key_failure(self.cfg, error, auth::login(command)));
        }
        // An opaque key cannot prove it still names the same auth owner.
        // Conservatively drop routing state on every successful renewal.
        self.codex_turn_state = None;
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
        let mut urls = urls(&cfg.profile.media, messages, &self.session.journal.dir)?;
        body(self.frame(), messages, &mut urls, &self.path)
    }
    fn attempt<D: Decode + Default>(
        &mut self,
        headers: &[(String, String)],
        body: &Body,
    ) -> Exchange {
        let request = Request {
            body: &body.bytes,
            headers,
            timeout_ms: lh_config::settings::IDLE_TIMEOUT_S * 1000,
            response_limit: STREAM_LIMIT,
            ..Request::default()
        };
        let mut decoder = D::default();
        let endpoint = self.frame().endpoint.clone();
        let chatgpt = backend_host(&endpoint).as_deref() == Some("chatgpt.com");
        let flag = self.flag;
        // No record is written while an attempt streams, so one mark before
        // it holds for every line the attempt reports.
        self.mark();
        let turn_state = &mut self.codex_turn_state;
        // Streamed text is a live line too: report it the way the turn
        // reports everything else.
        let mut emit = |event: Event| self.sink.report(event);
        let (mut shown, mut status, mut bytes) = ((0, 0), 0, 0);
        let mut retry_after = None;
        let mut request_id = None;
        let mut timed = Timed::default();
        let mut accounted = false;
        let clock = self.client.clock();
        let started = clock.now();
        let result = (self.client.post(&endpoint, request, flag))
            .and_then(|mut response| {
                status = response.status;
                request_id = response.request_id.take();
                if chatgpt && turn_state.is_none() {
                    *turn_state = response.codex_turn_state.take();
                }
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
                        accounted = result.is_ok() && decoder.terminal();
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
        // What the reply was billed, kept even when a check or a late cancel
        // below refuses it: the tokens were spent all the same.
        let usage = result.as_ref().ok().and_then(|r| r.usage);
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
        let metering = accounted.then(|| decoder.usage().ok().flatten()).flatten();
        let (text, thought) = decoder.shown();
        let ms = |span: Option<(Instant, Instant)>| {
            span.map(|(first, last)| [first, last].map(|at| (at - started).as_millis() as u64))
        };
        Exchange {
            result,
            usage,
            content: text[..shown.0].into(),
            reasoning: thought[..shown.1].into(),
            status,
            retry_after,
            bytes,
            output_ms: ms(timed.any),
            answer_ms: ms(timed.answer),
            metering,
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
    /// The reply's usage, once decoded, whatever became of the reply.
    usage: Option<Usage>,
    content: String,
    reasoning: String,
    status: u16,
    /// How long the provider asked to wait, after a 429 or 5xx.
    retry_after: Option<Duration>,
    bytes: usize,
    output_ms: Option<[u64; 2]>,
    answer_ms: Option<[u64; 2]>,
    /// Only metering from a fully framed terminal stream may arm warming.
    /// It need not have produced a usable assistant answer.
    metering: Option<Usage>,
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
fn urls(taken: &[lh_core::media::Kind], messages: &[Message], dir: &Directory) -> Result<Urls> {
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
        if lh_core::digest::hex(&file::sha256(&bytes)) != media.sha256 {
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
    let mut request = frame
        .wire
        .request(&to, tools, messages, urls, file::sha256)?;
    if let (Some(extra), Some(body)) = (&frame.extra_body, request.body.as_object_mut()) {
        body.extend(extra.clone());
    }
    let bytes = json::encode(&request.body, lh_host::http::BODY_LIMIT)?;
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
    taken: &[lh_core::media::Kind],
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
    hex(&file::sha256(body)[..8])
}

/// A per-session ID for prompt caches: a hash of the session path, stable
/// across turns and restarts, that does not reveal the path.
fn session_id(session: &Path) -> String {
    base64::encode(&lh_host::file::sha256(session.as_os_str().as_bytes()))
}
/// The name a backend reads a replayed reply's reasoning under. OpenCode's
/// gateway runs thinking-mode models behind Chat Completions and checks each
/// assistant message for `reasoning_content`, so there the field is sent even
/// empty, which keeps a reply that streamed no thinking from failing the next
/// request. Every other endpoint takes `reasoning`, as OpenAI-compatible
/// servers stream it.
fn reasoning(endpoint: &str) -> Reasoning {
    match backend_host(endpoint).as_deref() {
        Some("opencode.ai") => Reasoning::Content,
        _ => Reasoning::Text,
    }
}
/// OpenCode routes and caches by a per-conversation ID and asks clients to
/// send one in a header. No other origin receives that header.
/// ChatGPT needs `session-id` as well as the Responses body cache key.
/// The headers a known backend wants, by its HTTPS host.
fn backend(
    endpoint: &str,
    key: Option<&str>,
    path: &Path,
    turn_state: Option<&str>,
) -> Vec<(String, String)> {
    match backend_host(endpoint).as_deref() {
        Some("opencode.ai") => vec![("x-opencode-session".into(), session_id(path))],
        Some("chatgpt.com") => {
            let mut headers = auth::chatgpt::headers(key);
            headers.push(("session-id".into(), session_id(path)));
            headers.extend(turn_state.map(|value| ("x-codex-turn-state".into(), value.into())));
            headers
        }
        _ => Vec::new(),
    }
}

/// One HTTPS host policy for backend headers, reasoning and routing state.
fn backend_host(endpoint: &str) -> Option<String> {
    Url::parse(endpoint)
        .ok()
        .filter(|url| url.scheme == "https")
        .map(|url| url.host)
}

/// Faults that left no reply and may leave one on a repeat: drops, timeouts,
/// a stream cut before its end, an empty reply, provider errors, retryable HTTP
/// statuses, and tool calls that cannot be answered (no usable or a reused ID,
/// too many). Malformed data, authorization, and a reply the provider ended
/// itself — a cap, a filter, a refusal — are final: the same request gets the
/// same bytes.
fn retryable(error: &Error, status: u16) -> bool {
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
    use crate::{
        queue::Queue,
        turn::{Sink, Task},
    };
    use lh_core::record::Outcome;
    use lh_host::{
        cancel::Flag, clock::Clock, executor::Variables, http::tls_acceptor, mcp::Servers,
    };
    use lh_testkit::{
        Captured, Peer, call, config, read_request, responses as stream, tempdir, write,
    };
    use serde_json::json;
    use std::{
        io::Write,
        sync::{Arc, Mutex},
    };

    const CODEX: &str = "https://chatgpt.com/backend-api/codex/responses";
    const PRIVATE: &str = "synthetic-routing-";

    /// A real TLS exchange for the exact ChatGPT hostname, with normal SAN
    /// verification and only a loopback CONNECT peer. No test-only host bypass.
    struct CodexPeer {
        proxy: Peer,
        requests: Arc<Mutex<Vec<Captured>>>,
    }
    impl CodexPeer {
        fn start(replies: Vec<Vec<u8>>) -> Self {
            let tls = tls_acceptor("chatgpt.pem");
            let requests = Arc::new(Mutex::new(Vec::new()));
            let captured = requests.clone();
            let proxy = Peer::serve(replies.len(), move |n, socket| {
                socket.write_all(b"HTTP/1.1 200 Connection established\r\nx-codex-turn-state: synthetic-routing-proxy\r\n\r\n").unwrap();
                let connection = rustls::ServerConnection::new(tls.clone()).unwrap();
                let mut stream = rustls::StreamOwned::new(connection, socket);
                captured.lock().unwrap().push(read_request(&mut stream));
                stream.write_all(&replies[n]).unwrap();
                stream.flush().unwrap();
            });
            Self { proxy, requests }
        }
        fn finish(self) -> Vec<Captured> {
            self.proxy.finish();
            std::mem::take(&mut *self.requests.lock().unwrap())
        }
    }
    fn codex_config(root: &Path, peer: &CodexPeer) -> Config {
        let path = root.join("config.json");
        write(
            &path,
            config(json!({
                "endpoint": CODEX, "model": "fixture", "wire": "openai_responses",
                "proxy_env": true, "tracing": true,
                "ca_file": concat!(env!("CARGO_MANIFEST_DIR"), "/crates/lh-host/src/http/testdata/chatgpt.pem"),
                "environment": ["/bin/sh", "-c"], "policy": {"shell": "allow"}
            })),
        );
        let mut cfg = Config::load(&path, None).unwrap();
        cfg.file.retry_max = 1;
        cfg.variables = Arc::new(Variables::new(vec![
            ("HOME".into(), root.into()),
            ("XDG_CONFIG_HOME".into(), root.into()),
            ("XDG_STATE_HOME".into(), root.into()),
            ("XDG_CACHE_HOME".into(), root.into()),
            ("https_proxy".into(), peer.proxy.url.clone().into()),
        ]));
        cfg
    }
    fn reply(status: u16, state: Option<&str>, body: &str) -> Vec<u8> {
        let state = state.map_or(String::new(), |value| {
            format!("x-codex-turn-state: {value}\r\n")
        });
        format!("HTTP/1.1 {status} Fixture\r\nContent-Type: text/event-stream\r\n{state}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).into_bytes()
    }
    fn header<'a>(request: &'a Captured, name: &str) -> Option<&'a str> {
        request.head.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }
    fn private_files(path: &Path) {
        for entry in std::fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                private_files(&path);
            } else {
                let bytes = std::fs::read(&path).unwrap();
                assert!(
                    !bytes
                        .windows(PRIVATE.len())
                        .any(|part| part == PRIVATE.as_bytes()),
                    "routing state persisted in {}",
                    path.display()
                );
            }
        }
    }
    /// Direct model calls in a valid, logged turn, without running tools.
    fn in_turn<T>(cfg: &Config, path: &Path, inspect: impl FnOnce(&mut Turn<'_, '_>) -> T) -> T {
        let clock = Clock::test(None);
        let flag = Flag::new(false);
        let servers = Servers::new(clock.clone());
        let mut emit = |event: Event| {
            assert!(!serde_json::to_string(&event).unwrap().contains(PRIVATE));
            Ok(())
        };
        let mut sink = Sink {
            faulted: false,
            warming: None,
            origin: None,
            spawn: Arc::new(|_| Err(Error::new("UnexpectedChild"))),
            emit: &mut emit,
            live: None,
            incarnation: None,
            wake: None,
            run: 0,
            approve: None,
            servers: &servers,
            sessions: None,
            queued: None,
            seen: None,
            done_at: None,
            end: None,
        };
        let task = Task::Prompt("ask".into());
        let mut log = None;
        let mut turn = Turn::open(cfg, &task, path, &mut log, &mut sink, &flag, &clock).unwrap();
        assert!(turn.codex_turn_state.is_none());
        turn.log(Record::Started {
            at_ms: clock.wall_ms(),
        })
        .unwrap();
        turn.record(Message::text(Role::User, "ask".into()))
            .unwrap();
        let result = inspect(&mut turn);
        turn.log(Record::done(&Ok(Outcome::Completed), 0)).unwrap();
        result
    }

    #[test]
    fn codex_state_survives_retries_tools_and_queued_input_but_not_the_next_turn() {
        if !Path::new("/bin/sh").is_file() {
            eprintln!("skipping: /bin/sh is not available");
            return;
        }
        let tmp = tempdir();
        let calls = json!([call(
            0,
            "c1",
            "printf '%s' \"$X_CODEX_TURN_STATE$x_codex_turn_state\""
        )]);
        let peer = CodexPeer::start(vec![
            reply(500, Some("synthetic-routing-first"), ""),
            reply(200, Some("synthetic-routing-ignored"), &stream(Some(calls))),
            reply(200, None, &stream(None)),
            reply(200, Some("synthetic-routing-also-ignored"), &stream(None)),
            reply(200, None, &stream(None)),
        ]);
        let cfg = codex_config(tmp.path(), &peer);
        let path = tmp.path().join("session");
        let clock = Clock::test(None);
        let flag = Flag::new(false);
        let servers = Servers::new(clock.clone());
        let queue = Queue::default();
        let mut queued = false;
        let mut emit = |event: Event| {
            assert!(!serde_json::to_string(&event).unwrap().contains(PRIVATE));
            if let Event::Record(Record::Message { message }) = &event
                && message.role == Role::Assistant
                && message.tool_calls.is_empty()
                && !queued
            {
                queued = true;
                queue.push("queued while running").unwrap();
            }
            Ok(())
        };
        let mut sink = Sink {
            faulted: false,
            warming: None,
            origin: None,
            spawn: Arc::new(|_| Err(Error::new("UnexpectedChild"))),
            emit: &mut emit,
            live: None,
            incarnation: Some("aa"),
            wake: None,
            run: 1,
            approve: None,
            servers: &servers,
            sessions: None,
            queued: Some(&queue),
            seen: None,
            done_at: None,
            end: None,
        };
        for (n, prompt) in ["first", "next turn"].into_iter().enumerate() {
            sink.run = n as u64 + 1;
            let result = crate::turn::run(
                &cfg,
                &Task::Prompt(prompt.into()),
                &path,
                &mut None,
                None,
                &mut sink,
                &flag,
                &clock,
            )
            .unwrap();
            assert_eq!(result, Outcome::Completed);
        }
        let requests = peer.finish();
        assert_eq!(requests.len(), 5);
        let states: Vec<_> = requests
            .iter()
            .map(|r| header(r, "x-codex-turn-state"))
            .collect();
        assert_eq!(
            states,
            [
                None,
                Some("synthetic-routing-first"),
                Some("synthetic-routing-first"),
                Some("synthetic-routing-first"),
                None
            ]
        );
        // Routing changes headers only: an HTTP retry leaves the body exact.
        assert_eq!(requests[0].body, requests[1].body);
        for request in &requests {
            let body = json::value(&request.body).unwrap();
            assert_eq!(
                body["prompt_cache_key"].as_str(),
                header(request, "session-id")
            );
            assert!(!String::from_utf8_lossy(&request.body).contains(PRIVATE));
        }
        let history = lh_host::session::history(&path, &Flag::new(false)).unwrap();
        let tool = history
            .messages
            .iter()
            .find(|m| m.role == Role::Tool)
            .unwrap();
        let result = tool.result.as_ref().unwrap();
        assert_eq!(result.status, lh_core::conversation::Status::Exited);
        assert_eq!(result.exit_code, Some(0));
        assert_eq!(
            result.output_bytes, 0,
            "routing state never enters tool variables"
        );
        private_files(tmp.path());
    }

    #[test]
    fn codex_state_is_late_bound_and_survives_compaction_and_rollback() {
        let tmp = tempdir();
        let peer = CodexPeer::start(vec![
            reply(200, None, &stream(None)),
            reply(200, Some("synthetic-routing-first"), &stream(None)),
            reply(400, Some("synthetic-routing-ignored"), ""),
            reply(200, Some("synthetic-routing-ignored"), &stream(None)),
            reply(200, None, &stream(None)),
            reply(200, None, &stream(None)),
        ]);
        let mut cfg = codex_config(tmp.path(), &peer);
        cfg.profile.compact_threshold = Some(lh_core::json::Int(1));
        in_turn(&cfg, &tmp.path().join("session"), |turn| {
            let response = turn.respond().unwrap();
            turn.record(response.message).unwrap();
            assert!(turn.codex_turn_state.is_none());
            let response = turn.respond().unwrap();
            turn.record(response.message).unwrap();
            let before = serde_json::to_value(&turn.session.history.messages).unwrap();
            let error = turn.compact("summarize".into()).unwrap_err();
            assert_eq!(error.name(), "HttpStatus");
            assert!(!error.to_string().contains(PRIVATE));
            assert_eq!(
                serde_json::to_value(&turn.session.history.messages).unwrap(),
                before
            );
            turn.compact("summarize".into()).unwrap();
            turn.record(Message::text(Role::User, "more work".into()))
                .unwrap();
            turn.session.history.usage.last = Some(
                lh_core::usage::Usage::parse(&json!({
                    "prompt_tokens": 1, "completion_tokens": 0
                }))
                .unwrap(),
            );
            turn.auto_compact(true).unwrap();
            turn.respond().unwrap();
        });
        let requests = peer.finish();
        assert_eq!(requests.len(), 6);
        let states: Vec<_> = requests
            .iter()
            .map(|r| header(r, "x-codex-turn-state"))
            .collect();
        assert_eq!(
            states,
            [
                None,
                None,
                Some("synthetic-routing-first"),
                Some("synthetic-routing-first"),
                Some("synthetic-routing-first"),
                Some("synthetic-routing-first")
            ]
        );
        private_files(tmp.path());
    }

    #[test]
    fn renewing_an_opaque_auth_owner_drops_old_state_before_the_retry() {
        if !Path::new("/bin/sh").is_file() {
            eprintln!("skipping: /bin/sh is not available");
            return;
        }
        let tmp = tempdir();
        let peer = CodexPeer::start(vec![
            reply(500, Some("synthetic-routing-old-owner"), ""),
            reply(401, Some("synthetic-routing-ignored"), ""),
            reply(200, Some("synthetic-routing-new-owner"), &stream(None)),
            reply(200, Some("synthetic-routing-ignored"), &stream(None)),
        ]);
        let mut cfg = codex_config(tmp.path(), &peer);
        cfg.profile.api_key_command = Some(
            "if [ -f renewed ]; then printf synthetic-owner-new; else : > renewed; printf synthetic-owner-old; fi"
                .into(),
        );
        in_turn(&cfg, &tmp.path().join("session"), |turn| {
            turn.respond().unwrap();
            turn.respond().unwrap();
        });
        let requests = peer.finish();
        assert_eq!(requests.len(), 4);
        let states: Vec<_> = requests
            .iter()
            .map(|r| header(r, "x-codex-turn-state"))
            .collect();
        assert_eq!(
            states,
            [
                None,
                Some("synthetic-routing-old-owner"),
                None,
                Some("synthetic-routing-new-owner")
            ]
        );
        for (n, request) in requests.iter().enumerate() {
            let owner = if n < 2 {
                "Bearer synthetic-owner-old"
            } else {
                "Bearer synthetic-owner-new"
            };
            assert_eq!(header(request, "authorization"), Some(owner));
            assert_eq!(request.body, requests[0].body);
        }
        private_files(tmp.path());
    }

    #[test]
    fn codex_state_from_a_broken_stream_reaches_the_retry_unchanged() {
        let tmp = tempdir();
        let broken = lh_testkit::events(&[json!({
            "type": "response.created", "response": {"id": "broken"}
        })]);
        let peer = CodexPeer::start(vec![
            reply(200, Some("synthetic-routing-broken-stream"), &broken),
            reply(200, Some("synthetic-routing-ignored"), &stream(None)),
        ]);
        let cfg = codex_config(tmp.path(), &peer);
        in_turn(&cfg, &tmp.path().join("session"), |turn| {
            turn.respond().unwrap();
            assert_eq!(
                turn.codex_turn_state.as_deref(),
                Some("synthetic-routing-broken-stream")
            );
        });
        let requests = peer.finish();
        assert_eq!(requests.len(), 2);
        assert_eq!(header(&requests[0], "x-codex-turn-state"), None);
        assert_eq!(
            header(&requests[1], "x-codex-turn-state"),
            Some("synthetic-routing-broken-stream")
        );
        assert_eq!(requests[0].body, requests[1].body);
        private_files(tmp.path());
    }

    #[test]
    fn ignored_metadata_does_not_prevent_later_capture_or_overwrite_the_first_state() {
        let too_long = "s".repeat(4097);
        for invalid in [
            None,
            Some(""),
            Some("non-ASCII-\u{e9}"),
            Some("a\r\nX-Codex-Turn-State: b"),
            Some(too_long.as_str()),
        ] {
            let tmp = tempdir();
            let peer = CodexPeer::start(vec![
                reply(200, invalid, &stream(None)),
                reply(200, Some("synthetic-routing-valid"), &stream(None)),
                reply(200, Some("synthetic-routing-ignored"), &stream(None)),
            ]);
            let cfg = codex_config(tmp.path(), &peer);
            in_turn(&cfg, &tmp.path().join("session"), |turn| {
                turn.respond().unwrap();
                assert!(turn.codex_turn_state.is_none());
                turn.respond().unwrap();
                turn.respond().unwrap();
                assert_eq!(
                    turn.codex_turn_state.as_deref(),
                    Some("synthetic-routing-valid")
                );
            });
            let requests = peer.finish();
            assert_eq!(requests.len(), 3);
            let states: Vec<_> = requests
                .iter()
                .map(|r| header(r, "x-codex-turn-state"))
                .collect();
            assert_eq!(states, [None, None, Some("synthetic-routing-valid")]);
            private_files(tmp.path());
        }
    }

    #[test]
    fn concurrent_parent_and_child_turns_never_share_routing_state() {
        let tmp = tempdir();
        let peer = CodexPeer::start(
            (0..6)
                .map(|n| reply(200, Some(&format!("synthetic-routing-{n}")), &stream(None)))
                .collect(),
        );
        let cfg = codex_config(tmp.path(), &peer);
        // A real child starts below an already initialized parent, never an
        // arbitrary pre-existing directory without a conversation log.
        let parent = tmp.path().join("parent");
        in_turn(&cfg, &parent, |_| {});
        Directory::create(&parent.join("agents")).unwrap();
        let (ready, received) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let mut release = Vec::new();
            for path in [
                tmp.path().join("parent"),
                tmp.path().join("parent/agents/child"),
            ] {
                let cfg = &cfg;
                let ready = ready.clone();
                let (resume, wait) = std::sync::mpsc::channel();
                release.push(resume);
                scope.spawn(move || {
                    in_turn(cfg, &path, |turn| {
                        turn.respond().unwrap();
                        let first = turn.codex_turn_state.clone().unwrap();
                        ready.send(()).unwrap();
                        wait.recv_timeout(lh_testkit::HANG).unwrap();
                        for _ in 0..2 {
                            turn.respond().unwrap();
                            assert_eq!(turn.codex_turn_state.as_deref(), Some(first.as_str()));
                        }
                    })
                });
            }
            // Both owners hold a token before either is allowed to reuse it.
            for _ in 0..2 {
                received.recv_timeout(lh_testkit::HANG).unwrap();
            }
            for resume in release {
                resume.send(()).unwrap();
            }
        });
        let requests = peer.finish();
        assert_eq!(requests.len(), 6);
        let mut states = std::collections::HashMap::new();
        for (n, request) in requests.iter().enumerate() {
            let id = header(request, "session-id").unwrap();
            assert_eq!(
                header(request, "x-codex-turn-state"),
                states.get(id).map(String::as_str)
            );
            states
                .entry(id.to_owned())
                .or_insert_with(|| format!("synthetic-routing-{n}"));
        }
        assert_eq!(states.len(), 2);
        private_files(tmp.path());
    }

    #[test]
    fn cancellation_and_terminal_failure_leave_no_state_for_a_resumed_turn() {
        for cancel in [false, true] {
            let tmp = tempdir();
            let answer = stream(None);
            let peer = CodexPeer::start(vec![
                reply(
                    if cancel { 200 } else { 400 },
                    Some("synthetic-routing-failed"),
                    if cancel { &answer } else { "" },
                ),
                reply(200, None, &stream(None)),
            ]);
            let cfg = codex_config(tmp.path(), &peer);
            let path = tmp.path().join("session");
            let flag = Flag::new(false);
            let clock = Clock::test(None);
            let servers = Servers::new(clock.clone());
            let mut emit = |event: Event| {
                assert!(!serde_json::to_string(&event).unwrap().contains(PRIVATE));
                if cancel && matches!(event, Event::Generating) {
                    flag.store(true, std::sync::atomic::Ordering::Release);
                }
                Ok(())
            };
            let mut sink = Sink {
                faulted: false,
                warming: None,
                origin: None,
                spawn: Arc::new(|_| Err(Error::new("UnexpectedChild"))),
                emit: &mut emit,
                live: None,
                incarnation: Some("aa"),
                wake: None,
                run: 1,
                approve: None,
                servers: &servers,
                sessions: None,
                queued: None,
                seen: None,
                done_at: None,
                end: None,
            };
            let error = crate::turn::run(
                &cfg,
                &Task::Prompt("ask".into()),
                &path,
                &mut None,
                None,
                &mut sink,
                &flag,
                &clock,
            )
            .unwrap_err();
            assert_eq!(
                error.name(),
                if cancel { "Cancelled" } else { "HttpStatus" }
            );
            assert!(!error.to_string().contains(PRIVATE));
            drop(sink);
            in_turn(&cfg, &path, |turn| {
                turn.respond().unwrap();
            });
            let requests = peer.finish();
            assert_eq!(requests.len(), 2);
            assert!(
                requests
                    .iter()
                    .all(|r| header(r, "x-codex-turn-state").is_none())
            );
            private_files(tmp.path());
        }
    }

    #[test]
    fn a_non_chatgpt_response_cannot_seed_or_receive_codex_state() {
        let tmp = tempdir();
        let peer = CodexPeer::start(vec![
            reply(200, Some("synthetic-routing-other-host"), &stream(None)),
            reply(200, Some("synthetic-routing-other-host"), &stream(None)),
        ]);
        let mut cfg = codex_config(tmp.path(), &peer);
        cfg.profile.endpoint = "https://fixture.test/responses".into();
        in_turn(&cfg, &tmp.path().join("session"), |turn| {
            for _ in 0..2 {
                turn.respond().unwrap();
                assert!(turn.codex_turn_state.is_none());
            }
        });
        let requests = peer.finish();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert!(header(request, "x-codex-turn-state").is_none());
            assert!(header(request, "session-id").is_none());
        }
        private_files(tmp.path());
    }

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
    fn chatgpt_affinity_matches_the_body_key_and_is_session_scoped() {
        let frame = Frame {
            endpoint: "https://chatgpt.com/backend-api/codex/responses".into(),
            wire: Wire::OpenaiResponses,
            model: "fixture".into(),
            effort: None,
            max_tokens: None,
            instructions: "rules".into(),
            tools: Vec::new(),
            extra_body: None,
            cache_ttl: None,
        };
        let messages = [frame.system(), Message::text(Role::User, "go".into())];
        let mut followup = messages.to_vec();
        followup.extend([
            Message::text(Role::Assistant, "answer".into()),
            Message::text(Role::User, "continue".into()),
        ]);
        let mut identities = Vec::new();
        for path in [
            "/sessions/parent",
            "/sessions/other",
            "/sessions/parent/agents/review",
        ] {
            let path = Path::new(path);
            let headers = backend(&frame.endpoint, None, path, None);
            let identity = &headers
                .iter()
                .find(|(name, _)| name == "session-id")
                .unwrap()
                .1;
            assert_eq!(identity.len(), 43);
            assert!(!identities.contains(identity));
            // Rebuilding headers after a restart or credential refresh keeps affinity.
            assert_eq!(
                backend(&frame.endpoint, Some("synthetic-token"), path, None),
                headers
            );
            for history in [&messages[..], &followup[..]] {
                let body = body(&frame, history, &mut Urls::default(), path).unwrap();
                let sent = json::value(&body.bytes).unwrap();
                assert_eq!(sent["prompt_cache_key"].as_str(), Some(identity.as_str()));
            }
            identities.push(identity.clone());
        }
    }
    #[test]
    fn backend_headers_go_only_to_their_host() {
        let names = |endpoint: &str, key: Option<&str>| -> Vec<String> {
            let headers = backend(endpoint, key, Path::new("/s"), None);
            headers
                .into_iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect()
        };
        let opencode = |endpoint: &str| names(endpoint, None).len() == 1;
        assert!(opencode("https://opencode.ai/zen/go/v1/chat/completions"));
        let codex = "https://chatgpt.com/backend-api/codex/responses";
        let session = format!("session-id={}", session_id(Path::new("/s")));
        let plain = ["originator=harness", session.as_str()];
        assert_eq!(names(codex, None), plain);
        assert_eq!(names(codex, Some("opaque")), plain);
        let sticky = backend(
            codex,
            None,
            Path::new("/s"),
            Some("synthetic-private-state"),
        );
        assert_eq!(
            sticky.last().unwrap(),
            &(
                "x-codex-turn-state".into(),
                "synthetic-private-state".into()
            )
        );
        assert_eq!(
            backend(
                "https://opencode.ai/v1",
                None,
                Path::new("/s"),
                Some("private")
            ),
            backend("https://opencode.ai/v1", None, Path::new("/s"), None)
        );
        let claims = r#"{"https://api.openai.com/auth":{"chatgpt_account_id":"acct-1"}}"#;
        let jwt = format!("e30.{}.sig", base64::encode(claims.as_bytes()));
        let both = [
            "originator=harness",
            "chatgpt-account-id=acct-1",
            session.as_str(),
        ];
        assert_eq!(names(codex, Some(&jwt)), both);
        let bad = r#"{"https://api.openai.com/auth":{"chatgpt_account_id":"a
x: y"}}"#;
        let jwt = format!("e30.{}.sig", base64::encode(bad.as_bytes()));
        assert_eq!(names(codex, Some(&jwt)), plain);
        for other in [
            "http://chatgpt.com/backend-api/codex/responses",
            "https://api.chatgpt.com/backend-api/codex/responses",
            "https://chatgpt.com.example.com/backend-api/codex/responses",
            "https://api.openai.com/v1/responses",
            "https://openrouter.ai/api/v1/chat/completions",
            "http://127.0.0.1:8080/v1/responses",
        ] {
            assert!(names(other, Some(&jwt)).is_empty(), "{other}");
            assert!(backend(other, Some(&jwt), Path::new("/s"), Some("private")).is_empty());
        }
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
