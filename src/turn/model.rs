//! The model call: the request, its attempts, and what a broken stream keeps.
use super::{Event, Failure, Turn};
use crate::{
    auth, base64, cancel,
    config::Config,
    conversation::{self, Message, Role},
    error::{Error, Fact, Result},
    file::{self, Directory, Open},
    http::{Request, Response, Url},
    json,
    media::{self, FILE_LIMIT, Urls},
    usage::{Rate, Speed, Usage},
    wire::{self, Decode, ModelResult, Wire, chat, responses},
};
use std::{
    io::{BufReader, Read},
    os::unix::ffi::OsStrExt,
    path::Path,
    time::{Duration, Instant},
};

impl Turn<'_, '_> {
    fn headers(&self) -> Result<Vec<(String, String)>> {
        let mut headers = vec![("accept".into(), "text/event-stream".into())];
        if let Some(path) = &self.cfg.profile.auth_dir {
            let login = auth::chatgpt::credential(&self.client, path, self.flag)
                .map_err(|e| e.during("reading the ChatGPT login"))?;
            headers.extend(login.headers());
        } else if let Some(key) = &self.key {
            headers.push(("authorization".into(), format!("Bearer {key}")));
        }
        if opencode(&self.cfg.profile.endpoint) {
            headers.push(("x-opencode-session".into(), session_id(self.path)));
        }
        Ok(headers)
    }
    /// One model call: up to `retry_max + 1` attempts. After a broken stream
    /// the text so far is recorded as an assistant message, so the next
    /// attempt continues from exactly what the user saw.
    pub(super) fn respond(&mut self) -> Result<ModelResult> {
        let headers = self.headers()?;
        let mut attempt = 0;
        loop {
            cancel::check(self.flag)?;
            let started = self.client.clock().now();
            let Attempt {
                result,
                content,
                reasoning,
                status,
                bytes,
                body_sha256,
            } = match self.cfg.profile.wire {
                Wire::ChatCompletions => self.attempt::<chat::Decoder>(&headers)?,
                Wire::OpenaiResponses => self.attempt::<responses::Decoder>(&headers)?,
            };
            let retryable = (result.as_ref()).is_err_and(|e| retryable(e, status));
            let delay = (retryable && attempt < self.cfg.file.retry_max.0).then(|| {
                backoff(
                    self.cfg.file.retry_base_ms.0,
                    self.cfg.file.retry_max_ms.0,
                    attempt,
                )
            });
            self.emit(Event::Attempt {
                attempt: attempt + 1,
                http_status: status,
                failure: Failure::of(&result),
                bytes,
                ms: self.client.clock().since(started).as_millis() as u64,
                retry_ms: delay.map(|d| d.as_millis() as u64),
                speed: result.as_ref().ok().map(|result| result.speed),
                body_sha256,
            })?;
            let error = match result {
                Ok(result) => return Ok(result),
                Err(error) => error,
            };
            // Text still trusted: a fault that left a stream which framed
            // correctly, or a cancellation mid-stream. A semantic finish
            // keeps nothing: it carries no reply.
            if retryable || error.name() == "Cancelled" {
                self.keep_shown(content, reasoning)?;
            }
            let Some(delay) = delay else {
                return Err(error);
            };
            self.client.clock().sleep(self.flag, delay)?;
            attempt += 1;
        }
    }
    /// Record the text a broken stream showed. Its tool calls are never
    /// kept, run, or sent back.
    fn keep_shown(&mut self, content: String, reasoning: String) -> Result<()> {
        let chat = self.cfg.profile.wire == Wire::ChatCompletions;
        let reasoning = (chat && !reasoning.is_empty()).then_some(reasoning);
        if content.is_empty() && reasoning.is_none() {
            return Ok(());
        }
        let mut message = Message::text(Role::Assistant, content);
        message.reasoning = reasoning;
        self.record(message, None)
    }
    fn attempt<D: Decode + Default>(&mut self, headers: &[(String, String)]) -> Result<Attempt> {
        let cfg = self.cfg;
        let messages = &self.session.history.messages;
        let mut urls = urls(cfg, messages, &self.session.dir)?;
        let body = body(cfg, messages, &mut urls, self.path)?;
        let request = Request {
            body: &body,
            headers,
            timeout_ms: cfg.file.idle_timeout_ms.0,
            ..Request::default()
        };
        let body_sha256 = fingerprint(&body);
        let mut decoder = D::default();
        let (flag, emit) = (self.flag, &mut self.sink.emit);
        let (mut shown, mut status, mut bytes) = ((0, 0), 0, 0);
        let mut timed = Timed::default();
        let clock = self.client.clock();
        let started = clock.now();
        let result = (self.client.post(&cfg.profile.endpoint, request, flag))
            .and_then(|mut response| {
                status = response.status;
                let result = match status {
                    200 => {
                        let result =
                            wire::decode(&mut decoder, BufReader::new(&mut response), &mut |d| {
                                let now = clock.now();
                                timed.saw(d.streamed(), now);
                                show(d, &mut shown, now - started, emit)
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
                        Err(Error::new("HttpStatus").with(Fact::Status(status)))
                    }
                };
                bytes = response.bytes;
                result
            })
            .and_then(|()| decoder.result())
            .map(|mut result| {
                result.speed = timed.speed(result.speed, result.usage);
                result
            });
        // A reply that reuses an earlier call ID cannot be answered.
        let transcript = &self.session.history.transcript;
        let result = result.and_then(|r| transcript.check(&r.message).map(|()| r));
        let result = cancel::check(flag).and(result);
        let (text, thought) = decoder.shown();
        Ok(Attempt {
            result,
            content: text[..shown.0].into(),
            reasoning: thought[..shown.1].into(),
            status,
            bytes,
            body_sha256,
        })
    }
}

/// One model request: its result, the text and reasoning shown before it,
/// and its HTTP status and body size.
struct Attempt {
    result: Result<ModelResult>,
    content: String,
    reasoning: String,
    status: u16,
    bytes: usize,
    /// The first 8 bytes of the request body's SHA-256, as 16 hex characters:
    /// a stable fingerprint that shows cache hits and prefix breaks without
    /// ever carrying request text into a log.
    body_sha256: String,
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
    /// The server's timing, else decode measured from the stream. Reasoning
    /// counted apart may be hidden, generated before the answer streams, so
    /// then only the answer and its tokens are timed. A span under a second is
    /// a burst, not a measurement, and yields no rate.
    fn speed(&self, server: Speed, usage: Option<Usage>) -> Speed {
        let measured = usage.and_then(|usage| {
            let (tokens, (first, last)) = match usage.reasoning_tokens {
                Some(reasoning) => (
                    usage.completion_tokens.saturating_sub(reasoning),
                    self.answer?,
                ),
                None => (usage.completion_tokens, self.any?),
            };
            // The first token arrives as the timing starts.
            Rate::measured(tokens.saturating_sub(1), (last - first).as_millis() as u64)
        });
        Speed {
            decode: server.decode.or(measured),
            ..server
        }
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
/// there, unchanged, and of a type the profile takes.
fn urls(cfg: &Config, messages: &[Message], dir: &Directory) -> Result<Urls> {
    let mut urls = Urls::default();
    for media in messages.iter().flat_map(|m| &m.files) {
        let name = media.file();
        let path = dir.path().join(&name);
        let fail = |error: &'static str| Error::new(error).path(&path);
        if !cfg.profile.media.contains(&media.kind) {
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

/// The request body for the profile's wire, with its extra fields.
fn body(cfg: &Config, messages: &[Message], urls: &mut Urls, session: &Path) -> Result<Vec<u8>> {
    let profile = &cfg.profile;
    let (model, effort) = (&profile.model, profile.reasoning_effort);
    let tokens = profile.max_tokens.map(|n| n.0);
    let (timeout_s, described) = (cfg.file.command_timeout_s.0, cfg.file.command_descriptions);
    let tool = conversation::shell_schema(timeout_s, described, &profile.media);
    let mut body = match profile.wire {
        Wire::ChatCompletions => chat::request(model, tool, messages, urls, tokens, effort)?,
        Wire::OpenaiResponses => {
            let mut body = responses::request(model, tool, messages, urls, tokens, effort)?;
            // Routes every turn of a session to the same prompt cache.
            body["prompt_cache_key"] = session_id(session).into();
            body
        }
    };
    if let (Some(extra), Some(body)) = (&profile.extra_body, body.as_object_mut()) {
        body.extend(extra.clone());
    }
    json::encode(&body, crate::http::BODY_LIMIT)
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
/// OpenCode routes and caches by a per-conversation ID and asks clients to
/// send one in a header. No other origin receives that header.
fn opencode(endpoint: &str) -> bool {
    Url::parse(endpoint).is_ok_and(|url| url.scheme == "https" && url.host == "opencode.ai")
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
    let clipped: String = message.chars().take(SHOWN).map(plain).collect();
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
/// A control or bidi character never reaches the terminal.
fn plain(ch: char) -> char {
    if crate::text::moves(ch) { ' ' } else { ch }
}
/// `base * 2^attempt` for the zero-based attempt, saturating at `ceiling`.
fn backoff(base_ms: u32, ceiling_ms: u32, attempt: u32) -> Duration {
    let delay = (base_ms as u64).saturating_mul(1u64 << attempt.min(16));
    Duration::from_millis(delay.min(ceiling_ms as u64))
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
    fn decode_is_measured_over_the_output_that_was_timed() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let timed = Timed {
            seen: (0, 0),
            any: Some((at(0), at(3000))),
            answer: Some((at(2000), at(3000))),
        };
        let usage = |reasoning| Usage {
            prompt_tokens: 10,
            completion_tokens: 101,
            cached_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: reasoning,
            cost_usd: None,
        };
        let decode = |reasoning| timed.speed(Speed::default(), Some(usage(reasoning))).decode;
        let rate = |tokens, ms| Rate {
            tokens,
            ms,
            measured: true,
        };
        assert_eq!(decode(None), Some(rate(100, 3000)), "reasoning streamed");
        assert_eq!(decode(Some(40)), Some(rate(60, 1000)), "reasoning apart");
        let burst = Timed {
            seen: (0, 0),
            any: Some((at(0), at(300))),
            answer: Some((at(200), at(300))),
        };
        assert_eq!(
            burst.speed(Speed::default(), Some(usage(None))).decode,
            None,
            "a burst is timed by buffering, not by the model"
        );
        assert_eq!(
            timed
                .speed(
                    Speed::default(),
                    Some(Usage {
                        completion_tokens: 1,
                        ..usage(None)
                    })
                )
                .decode,
            None,
            "a single token leaves no interval to time"
        );
        let server = Speed {
            encode: Some(Rate::default()),
            decode: Some(Rate::default()),
        };
        assert_eq!(
            timed.speed(server, Some(usage(None))),
            server,
            "the server's wins"
        );
        assert_eq!(
            Timed::default()
                .speed(Speed::default(), Some(usage(None)))
                .decode,
            None
        );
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
    fn session_header_goes_only_to_opencode() {
        assert!(opencode("https://opencode.ai/zen/go/v1/chat/completions"));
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
    #[test]
    fn backoff_grows_exponentially_and_saturates() {
        let ms = Duration::from_millis;
        assert_eq!(backoff(500, 8_000, 0), ms(500));
        assert_eq!(backoff(500, 8_000, 1), ms(1_000));
        assert_eq!(backoff(500, 8_000, 3), ms(4_000));
        assert_eq!(backoff(500, 8_000, 4), ms(8_000));
        assert_eq!(backoff(500, 8_000, 32), ms(8_000));
        assert_eq!(backoff(u32::MAX, 600_000, 16), ms(600_000));
    }
    #[test]
    fn only_dropped_replies_are_retried() {
        for (name, status, expected) in [
            ("LookupFailed", 0, true),
            ("ConnectFailed", 0, true),
            ("TransportFailed", 0, true),
            ("UntrustedCertificate", 0, false),
            ("RequestTimeout", 0, true),
            ("IncompleteStream", 0, true),
            ("EmptyResponse", 0, true),
            ("ProviderError", 0, true),
            ("HttpStatus", 503, true),
            ("HttpStatus", 429, true),
            ("HttpStatus", 408, true),
            ("HttpStatus", 400, false),
            ("HttpStatus", 401, false),
            ("HttpStatus", 200, false),
            ("InvalidStream", 0, false),
            ("InvalidJson", 0, false),
            ("Cancelled", 0, false),
            ("DuplicateToolCall", 0, true),
            // A reply the provider ended itself: the same request repeats it.
            ("IncompleteResponse", 0, false),
            ("ProviderRefusal", 0, false),
            ("UnsupportedResponse", 0, false),
        ] {
            assert_eq!(
                retryable(&Error::new(name), status),
                expected,
                "{name}/{status}"
            );
        }
    }
}
