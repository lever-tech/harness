//! One provider request, with no retry or session state.
use super::{Job, Settings};
use crate::actor::{Handle, Mail};
use lh_core::{
    conversation::Message,
    error::{Error, Fact, Result},
    model::{CacheTtl, Dialect, Wire},
    time::Stretch,
    usage::{Billing, Cost, Usage, price},
};
use lh_host::{
    auth,
    cancel::{self, Flag},
    clock::Clock,
    file, http, inference,
};
use lh_session::{
    machine::{Delta, Exchange, Input, Request, Sent},
    record::Record,
    retry,
};
use lh_wire::{
    self as wire,
    event::Event,
    request::{body, cache_key, reasoning},
    stream::{self, Head, Reply},
};
use std::{
    io::Read,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, PoisonError},
};

/// The keys this daemon's sessions were given, shared by all of them and
/// their children: a session does not run its profile's command again while
/// the key it printed is fresh.
static KEYS: auth::Keys = auth::Keys::new();

/// Starts a request worker; spawn failure is also one terminal reply.
pub(super) fn start(
    settings: Arc<Settings>,
    id: u64,
    request: Request,
    back: Handle,
) -> Option<Job<u64>> {
    super::spawn_job(
        "provider",
        id,
        back,
        move |id, flag, reply| {
            let summary =
                super::media::summary(request.messages.iter().map(|message| message.as_ref()));
            let mut exchange = empty(Error::new("WorkerPanicked"));
            let result = catch_unwind(AssertUnwindSafe(|| {
                perform(&settings, id, request, flag, reply, &mut exchange)
            }));
            match result {
                Ok(Err(error)) => exchange.result = Err(error),
                Err(_) => exchange.result = Err(Error::new("WorkerPanicked")),
                Ok(Ok(())) => {}
            }
            exchange.result = exchange
                .result
                .map_err(|error| super::media::annotate(error, summary.as_deref()));
            if cancel::check(flag).is_err() {
                exchange.result = Err(Error::new(Error::CANCELLED));
            }
            // A connection the path dropped or stalled may have taken its pool with it.
            if exchange
                .result
                .as_ref()
                .is_err_and(|error| retry::network_fault(error) || error.name() == Error::STALLED)
            {
                settings.servers.clear_pool();
            }
            Input::Replied {
                request: id,
                exchange: Box::new(exchange),
            }
        },
        failed,
    )
}

/// Keeps what a provider says of its plan's rate windows, where the file
/// declares headers to read them from. Only those headers are looked at, and
/// nothing else of the response is kept.
fn capture(settings: &Settings, endpoint: &str, response: &http::Response<'_>, back: &Handle) {
    let Some(spec) = &settings.config.profile.limits else {
        return;
    };
    if spec.headers.is_empty() {
        return;
    }
    let reading = spec.read(settings.clock.wall_ms(), |name| {
        inference::header(response, name)
    });

    // A reading with nothing in it is still the latest: what the provider no
    // longer says is not said from what it said before.
    let _ = back.mail(Mail::Limits {
        endpoint: endpoint.to_owned(),
        reading: Box::new(reading),
    });
}

/// Gives even a failure before encoding truthful absent transport evidence.
fn empty(error: Error) -> Exchange {
    Exchange {
        result: Err(error),
        usage: None,
        content: String::new(),
        reasoning: String::new(),
        reasoning_field: None,
        status: 0,
        retry_after_ms: None,
        bytes: 0,
        output_ms: None,
        answer_ms: None,
        request_id: None,
        cost_usd_estimate: None,
        cold_usd_estimate: None,
        sent: Sent {
            body_sha256: lh_core::digest::hex(&file::sha256(&[])[..8]),
            prefix: None,
            unsent_thinking: 0,
        },
    }
}

/// Constructs the exactly-once terminal input for a refused worker start.
pub(super) fn failed(id: u64, error: Error) -> Input {
    Input::Replied {
        request: id,
        exchange: Box::new(empty(error)),
    }
}

/// What a session's requests are named by to a provider's cache: a digest
/// of `born`, the record its log begins with, which says where and when it
/// began. So the name is the log's own. It stays when the directory moves,
/// and a copy of the session has it too: what a provider kept of the first
/// is there for the copy, which another name would not find (measured,
/// X119: 1 hit of 12 under another name, 6 of 6 under the same).
pub(super) fn key(born: &Record) -> String {
    let line = serde_json::to_vec(born).expect("a record is JSON");

    cache_key(file::sha256, &line)
}

/// Encodes, fetches a credential, sends and reconciles exactly one exchange.
fn perform(
    settings: &Arc<Settings>,
    id: u64,
    request: Request,
    flag: &Flag,
    back: &Handle,
    evidence: &mut Exchange,
) -> Result<()> {
    let config = &settings.config;
    if request.frame.endpoint != config.profile.endpoint {
        return Err(Error::new("EndpointChanged"));
    }
    let key = &settings.key;
    let mut messages: Vec<Message> = request
        .messages
        .iter()
        .map(|message| (**message).clone())
        .collect();
    if messages
        .first()
        .is_none_or(|message| message.role != lh_core::conversation::Role::System)
    {
        messages.insert(0, request.frame.system());
    }
    let mut urls = super::media::urls(settings, &messages)?;
    let encoded = body(
        &request.frame,
        request.effort,
        &messages,
        &mut urls,
        key,
        file::sha256,
    )?;
    evidence.sent = Sent {
        body_sha256: encoded.sha256,
        prefix: encoded.prefix,
        unsent_thinking: encoded.unsent,
    };

    let secret = config
        .profile
        .api_key_command
        .as_deref()
        .map(|command| KEYS.key(config, command, flag, &settings.clock))
        .transpose()?;
    let dialect = request.frame.dialect;
    let headers = request_headers(
        settings,
        request.frame.wire,
        dialect,
        secret.as_deref(),
        key,
    );
    // The declared `limits` command, when its interval has passed: it runs
    // beside this request in a thread of its own, so no turn waits for it.
    super::limits::start(settings, &request.frame.endpoint, back);
    let client = settings.client()?;
    let started = settings.clock.moment();
    // A completion asked for twice is answered twice and nothing else: the
    // request may go again on a new connection.
    let response = client.post_repeatable(
        &request.frame.endpoint,
        http_request(&encoded.bytes, &headers),
        flag,
    )?;
    // What the provider says of its plan's rate windows, where the file says
    // where to read them: only the declared headers are looked at.
    capture(settings, &request.frame.endpoint, &response, back);
    let head = Head {
        status: response.status,
        event_stream: inference::event_stream(&response),
        retry_after: inference::retry_after(&response),
        request_id: inference::request_id(&response),
        affinity: inference::codex_turn_state(&response),
    };
    evidence.status = head.status;
    evidence.request_id.clone_from(&head.request_id);
    evidence.retry_after_ms = head
        .retry_after
        .filter(|_| lh_core::diagnostic::honors_retry_after(head.status))
        .map(|seconds| seconds.saturating_mul(1000));
    let mut reply = Response {
        response,
        head,
        clock: &settings.clock,
        secret: secret.as_deref(),
        id,
        back,
        started,
        progress: None,
        receiving: None,
        settled: 0,
        shown: evidence,
    };
    let decoded = match request.frame.wire {
        lh_core::model::Wire::ChatCompletions => {
            let decoder = wire::chat::Decoder::new(reasoning(dialect));
            stream::decode(decoder, &mut reply, started)
        }
        lh_core::model::Wire::OpenaiResponses => {
            stream::decode(wire::responses::Decoder::default(), &mut reply, started)
        }
        lh_core::model::Wire::AnthropicMessages => {
            stream::decode(wire::anthropic::Decoder::default(), &mut reply, started)
        }
        lh_core::model::Wire::GeminiInteractions => {
            stream::decode(wire::gemini::Decoder::default(), &mut reply, started)
        }
    };
    evidence.result = decoded.result.map_err(|error| {
        if decoded.status == 401 {
            if let Some(command) = &config.profile.api_key_command {
                KEYS.refused(config, command);
            }
            auth::refused_key(config, error)
        } else {
            error
        }
    });
    evidence.usage = decoded.usage;
    evidence.content = decoded.content;
    evidence.reasoning = decoded.reasoning;
    evidence.reasoning_field = decoded.reasoning_field;
    evidence.status = decoded.status;
    evidence.retry_after_ms = decoded
        .retry_after
        .map(|wait| wait.as_millis().min(u128::from(u64::MAX)) as u64);
    evidence.bytes = decoded.bytes;
    evidence.output_ms = decoded.output_ms;
    evidence.answer_ms = decoded.answer_ms;
    evidence.request_id = decoded.request_id;
    record_affinity(
        settings,
        dialect,
        decoded.status,
        evidence.result.is_ok(),
        decoded.affinity,
    );

    // Only Claude is asked to keep a prompt, and charges for keeping it.
    let frame = &request.frame;
    let claude = frame.wire == Wire::AnthropicMessages;
    let written = claude.then(|| frame.cache_ttl.unwrap_or_default());
    let rates = config.profile.rates(&frame.model);
    let billing = config.profile.billing;
    let priced = decoded.usage.zip(rates);

    // A price the provider gave is the price: an estimate stands in only
    // where it gave none, and a plan gives none at all. Nothing is recorded
    // for a plan, so nothing later reads an estimate of its as spend.
    match billing {
        Billing::Plan => {
            evidence.cost_usd_estimate = None;
            evidence.cold_usd_estimate = None;
        }
        Billing::Metered => {
            evidence.cost_usd_estimate = priced
                .filter(|(usage, _)| !price(Some(*usage), None, billing).0.exact())
                .and_then(|(usage, rates)| usage.estimate(&rates, written));
            // Cold, the prompt is a write only where the provider counts one.
            evidence.cold_usd_estimate = priced.and_then(|(usage, rates)| {
                cold_estimate(frame.wire, frame.cache_ttl, &usage, &rates)
            });
        }
    }
    Ok(())
}

/// HTTP request bounds for one provider call: the inference idle limit and
/// streaming body limit, with no total deadline while bytes keep arriving.
fn http_request<'a>(body: &'a [u8], headers: &'a [(String, String)]) -> http::Request<'a> {
    http::Request {
        body,
        headers,
        timeout_ms: lh_config::settings::IDLE_TIMEOUT_S * 1000,
        response_limit: 256 * 1024 * 1024,
        ..http::Request::default()
    }
}

/// Builds provider headers including any transient in-memory ChatGPT turn affinity.
fn request_headers(
    settings: &Settings,
    wire: Wire,
    dialect: Dialect,
    secret: Option<&str>,
    key: &str,
) -> Vec<(String, String)> {
    let affinity = settings
        .affinity
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    inference::headers(
        wire,
        dialect,
        secret,
        key,
        affinity.as_deref(),
        &settings.config.profile.headers,
    )
}

/// Keeps the latest ChatGPT turn-state affinity in memory only after a 200 OK
/// exchange succeeds; never logs or persists it.
fn record_affinity(
    settings: &Settings,
    dialect: Dialect,
    status: u16,
    ok: bool,
    affinity: Option<String>,
) {
    if dialect == Dialect::ChatGpt
        && status == 200
        && ok
        && let Some(affinity) = affinity
    {
        *settings
            .affinity
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(affinity);
    }
}

/// What the prompt alone would cost with none of it cached: about the price of
/// the next request once the provider's cache has let go of this one. The
/// whole prompt is a write where the provider counts what it keeps: Claude, by
/// whatever road, and elsewhere only a provider that says it kept what it
/// wrote. How long it is asked to keep it is the TTL the wire states, never an
/// invented one: a provider asked for nothing prices the prompt at input
/// rates, as an uncached request is.
fn cold_estimate(
    wire: Wire,
    cache_ttl: Option<CacheTtl>,
    usage: &Usage,
    rates: &Cost,
) -> Option<f64> {
    let claude = wire == Wire::AnthropicMessages;
    let keeps = claude || usage.cache_write_tokens.is_some_and(|kept| kept > 0);

    let written = cache_ttl.filter(|_| keeps);

    usage.cold(rates, written)
}

struct Response<'a, 'http> {
    response: http::Response<'http>,
    head: Head,
    clock: &'a Clock,
    secret: Option<&'a str>,
    id: u64,
    back: &'a Handle,
    started: lh_core::time::Moment,
    /// When the provider last made progress, if it has.
    progress: Option<lh_core::time::Moment>,
    /// When the framer started reading an unfinished SSE event (or draining
    /// trailing bytes after the stream's end marker), if it is doing so.
    receiving: Option<lh_core::time::Moment>,
    /// Transport bytes read when the reply last advanced, or when the framer
    /// began the event it reads: the bytes past it are the ones that arrived
    /// and did not advance the reply.
    settled: usize,
    shown: &'a mut Exchange,
}

impl Read for Response<'_, '_> {
    /// Reads within the HTTP leaf's idle, byte and cancellation bounds, and
    /// within the progress bound: checked before each wait, so bytes that
    /// end a wait are decoded, and count if they are progress, first.
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        self.alive()?;
        let read = self.response.read(bytes);
        self.shown.bytes = self.response.bytes;

        // A wait the transport gave up on, in a reply that has shown nothing
        // yet, is the wait the reply's own bound is on: that bound is the one
        // the exchange fails on, whatever end the transport called it. Past
        // its first progress the transport's idle bound is the one to say so.
        if read.is_err() && self.progress.is_none() && self.receiving.is_none() {
            self.waited()?;
        }
        read
    }
}

impl Reply for Response<'_, '_> {
    /// Removes the fetched credential before retaining allowlisted provider fields.
    fn provider_error(&self, error: Error, provider: lh_core::diagnostic::Provider) -> Error {
        let secrets: Vec<_> = self.secret.into_iter().collect();
        error.with(Fact::Provider(provider.sanitized(&secrets)))
    }
    /// Reports a streamed tool call name, or `None` when arguments arrive first.
    fn calling(&mut self, name: Option<&str>) -> Result<()> {
        self.timing(true);
        if self.back.send(Input::Delta {
            request: self.id,
            delta: Delta::Call(name.map(str::to_owned)),
        }) {
            Ok(())
        } else {
            Err(Error::new(Error::CANCELLED))
        }
    }
    /// Reports the response head without payloads or credentials.
    fn head(&self) -> Head {
        self.head.clone()
    }
    fn progressed(&mut self, now: lh_core::time::Moment) {
        self.progress = Some(now);
        self.settled = self.response.bytes;
    }
    fn framing(&mut self, active: bool) {
        if !active {
            self.receiving = None;
            return;
        }
        if self.receiving.is_none() {
            self.receiving = Some(self.clock.moment());
            self.settled = self.response.bytes;
        }
    }
    /// Reports transport bytes actually read, not decoded text length.
    fn bytes(&self) -> usize {
        self.response.bytes
    }
    /// Samples the host's real or injected monotonic clock.
    fn now(&self) -> lh_core::time::Moment {
        self.clock.moment()
    }
    /// Retains shown content even if decoding panics, then posts visible deltas.
    fn observe(&mut self, event: Event) -> Result<()> {
        let delta = match event {
            Event::Reasoning { content, .. } => {
                self.shown.reasoning.push_str(&content);
                Delta::Reasoning(content)
            }
            Event::Text { content } => {
                self.shown.content.push_str(&content);
                Delta::Text(content)
            }
            Event::Generating => {
                self.timing(false);
                return Ok(());
            }
            _ => return Ok(()),
        };
        self.timing(matches!(delta, Delta::Text(_)));
        if !self.back.send(Input::Delta {
            request: self.id,
            delta,
        }) {
            return Err(Error::new(Error::CANCELLED));
        }
        Ok(())
    }
}

impl Response<'_, '_> {
    /// Fails a reply held open without progress: `STALL_S` after its last,
    /// `IDLE_TIMEOUT_S` from the start before any, or `STALL_S` to finish an
    /// event once its first bytes have arrived. A server that only sends
    /// keepalives is waiting on something, and says nothing of what.
    ///
    /// Only bytes that arrived and did not advance the reply are what this
    /// fails: a wait that reads nothing is the transport's idle bound to end,
    /// so no answer here turns on where the thread that reads happened to be
    /// when the clock moved. A reply that has shown nothing at all is the one
    /// exception, and `read` gives it this bound when the transport gives up
    /// the wait: the two bounds are the same one there, and only this one says
    /// what the reply waited past.
    fn alive(&self) -> Result<()> {
        if self.response.bytes == self.settled {
            return Ok(());
        }
        self.waited()
    }

    /// The reply's own bound, and what it waited past: `STALL_S` after its
    /// last progress, `IDLE_TIMEOUT_S` from its start before any, or `STALL_S`
    /// to finish an event its first bytes began.
    fn waited(&self) -> Result<()> {
        let (since, limit_s, how) = match (self.receiving, self.progress) {
            (Some(at), _) => (at, lh_config::settings::STALL_S, "for an unfinished event"),
            (None, Some(at)) => (
                at,
                lh_config::settings::STALL_S,
                "since the provider's last progress",
            ),
            (None, None) => (
                self.started,
                lh_config::settings::IDLE_TIMEOUT_S,
                "and no progress",
            ),
        };
        let quiet_ms = self.clock.moment().since(since);

        if quiet_ms < u64::from(limit_s) * 1000 {
            return Ok(());
        }
        let quiet = format!("{}s {how}", quiet_ms / 1000);

        Err(Error::new(Error::STALLED).with(Fact::Detail("waited", quiet)))
    }
    /// Keeps observed timing if the decoder unwinds before returning its evidence.
    fn timing(&mut self, answer: bool) {
        let ms = self.clock.moment().since(self.started);
        Stretch::mark(&mut self.shown.output_ms, ms);
        if answer {
            Stretch::mark(&mut self.shown.answer_ms, ms);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_session::record::VERSION;
    use serde_json::json;
    use std::io::Write as _;

    #[test]
    fn a_session_is_named_to_a_cache_by_how_its_log_begins() {
        let born = |ms: u64| -> Record {
            let shells = json!([{"name": "shell", "launcher": ["sh", "-c"]}]);
            let record = json!({"type": "session", "version": VERSION, "shells": shells,
                                "directory": "/work", "created_ms": ms});

            serde_json::from_value(record).unwrap()
        };
        let first = born(1);

        // Read back from its log, or from a copy of it, a session has the
        // name it was made with.
        let line = serde_json::to_string(&first).unwrap();
        let read: Record = serde_json::from_str(&line).unwrap();

        assert_eq!(key(&read), key(&first));
        assert_ne!(key(&born(2)), key(&first));
    }

    /// Rates whose write price is stated or left out: a prompt counted as a
    /// write has no estimate at all without one.
    fn rates(write: Option<f64>) -> Cost {
        serde_json::from_value(json!({
            "input_usd_per_million": 1.0,
            "output_usd_per_million": 2.0,
            "cache_write_usd_per_million": write,
        }))
        .unwrap()
    }

    /// A prompt of `tokens` the provider wrote to its cache, as either wire
    /// reports one.
    fn written(tokens: u64) -> Usage {
        serde_json::from_value(json!({
            "prompt_tokens": tokens,
            "completion_tokens": 0,
            "cache_write_tokens": tokens,
            "cache_write_1h_tokens": tokens,
        }))
        .unwrap()
    }

    #[test]
    fn a_wire_stating_no_ttl_estimates_the_prompt_at_input_rates() {
        // Chat states no TTL, and neither does the profile: nothing is asked
        // to be kept, so the next request costs what a fresh prompt does.
        let prompt = written(1_000);
        let estimate = cold_estimate(Wire::ChatCompletions, None, &prompt, &rates(None));

        assert_eq!(estimate, Some(1_000.0 / 1_000_000.0));
    }

    #[test]
    fn claude_keeps_the_prompt_and_pays_the_write_rate() {
        let estimate = cold_estimate(
            Wire::AnthropicMessages,
            Some(CacheTtl::OneHour),
            &written(1_000),
            &rates(Some(3.0)),
        );

        assert_eq!(estimate, Some(1_000.0 * 3.0 / 1_000_000.0));
    }

    #[test]
    fn provider_static_headers_are_sent_with_the_request() {
        let dir = lh_testkit::tempdir();
        let path = dir.path().join("config.json");
        let endpoint = "https://provider.invalid/v1/chat/completions";
        let mut profile = lh_testkit::profile("m", endpoint);
        profile["model"]["provider"]["headers"] = json!({"x-cmd-zdr": "1"});
        lh_testkit::write(&path, lh_testkit::single(profile));
        let config = lh_host::config::Config::load(&path, None, None).unwrap();
        let clock = Clock::test(None);
        let born: Record = serde_json::from_value(json!({"type": "session", "version": VERSION,
            "shells": [{"name": "shell", "launcher": ["sh", "-c"]}],
            "directory": dir.path(), "created_ms": 1}))
        .unwrap();
        let host = super::super::Host::new(config, None, dir.path(), &born, clock);
        let headers = request_headers(
            &host.settings,
            Wire::ChatCompletions,
            Dialect::Standard,
            None,
            "sess",
        );
        assert!(headers.contains(&("x-cmd-zdr".into(), "1".into())));
    }

    #[test]
    fn chatgpt_turn_affinity_is_kept_after_a_200_and_sent_only_to_chatgpt() {
        let dir = lh_testkit::tempdir();
        let path = dir.path().join("config.json");
        let endpoint = "https://chatgpt.com/backend-api/codex/responses";
        lh_testkit::write(
            &path,
            lh_testkit::single(lh_testkit::profile("gpt-5", endpoint)),
        );
        let config = lh_host::config::Config::load(&path, None, None).unwrap();
        let clock = Clock::test(None);
        let born: Record = serde_json::from_value(json!({"type": "session", "version": VERSION,
            "shells": [{"name": "shell", "launcher": ["sh", "-c"]}],
            "directory": dir.path(), "created_ms": 1}))
        .unwrap();
        let mut host = super::super::Host::new(config, None, dir.path(), &born, clock.clone());
        let settings = host.settings.clone();
        let sent = |dialect| {
            let headers = request_headers(&settings, Wire::OpenaiResponses, dialect, None, "sess");
            let turn = headers
                .into_iter()
                .find(|(name, _)| name == "x-codex-turn-state");
            turn.map(|(_, value)| value)
        };

        // Only a successful 200 on the ChatGPT dialect is kept, and a later
        // failure leaves it.
        let replies = [
            (Dialect::ChatGpt, 429, false, "limited"),
            (Dialect::ChatGpt, 200, false, "broken"),
            (Dialect::Standard, 200, true, "elsewhere"),
            (Dialect::ChatGpt, 200, true, "kept"),
            (Dialect::ChatGpt, 500, false, "failed"),
        ];
        for (index, (dialect, status, ok, token)) in replies.into_iter().enumerate() {
            assert_eq!(sent(Dialect::ChatGpt).is_some(), index > 3);
            record_affinity(&settings, dialect, status, ok, Some(token.into()));
        }

        assert_eq!(sent(Dialect::ChatGpt).as_deref(), Some("kept"));
        assert_eq!(sent(Dialect::Standard), None);

        // The token never reaches a record, and a remade profile forgets it.
        let shells = lh_host::config::shells(&settings.config, &[], &[], dir.path()).unwrap();
        let (mut opening, machine) =
            crate::open::configured(&settings.config, (shells, dir.path().into()), "s1", &clock);
        opening.push(Record::Grant(Box::new(machine.grant)));
        assert!(!serde_json::to_string(&opening).unwrap().contains("kept"));

        use crate::actor::Workers as _;
        let state = lh_session::fold::State::replay(&opening).unwrap();
        host.remake("", None, &state).unwrap();
        host.accept_remake(true);
        host.adopt();
        assert_eq!(*host.settings.affinity.lock().unwrap(), None);
    }

    /// A reply's wait fails on bytes that arrived and did not advance it, and
    /// on nothing else: with no byte past `settled`, a clock that moved past
    /// `STALL_S` alone does not fail a wait no byte has ended.
    #[test]
    fn a_reply_stalls_on_bytes_that_arrive_without_progress() {
        let clock = Clock::test(None);
        let client = http::Client::new(None, false, clock.clone()).unwrap();
        let peer = lh_testkit::Peer::start(vec![
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello".to_vec(),
        ]);
        let flag = Flag::new(false);
        let response = client
            .post(
                &peer.url,
                http::Request {
                    body: b"",
                    ..http::Request::default()
                },
                &flag,
            )
            .unwrap();
        let (back, _mailbox) = crate::actor::mailbox();
        let mut shown = empty(Error::new("FixtureReply"));
        let started = clock.moment();
        let mut reply = Response {
            response,
            head: Head {
                status: 200,
                event_stream: true,
                retry_after: None,
                request_id: None,
                affinity: None,
            },
            clock: &clock,
            secret: None,
            id: 1,
            back: &back,
            started,
            // The reply advanced once, before any byte of the body arrived.
            progress: Some(started),
            receiving: None,
            settled: 0,
            shown: &mut shown,
        };

        // No byte has arrived since, and the wait the clock alone would fail
        // is not one this reply has been waiting on.
        clock.advance(std::time::Duration::from_secs(
            u64::from(lh_config::settings::STALL_S) + 14,
        ));
        assert!(reply.alive().is_ok());

        // Bytes that arrive and do not advance it are what it fails.
        let mut bytes = [0u8; 5];
        reply.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"hello");
        assert_eq!((reply.response.bytes, reply.settled), (5, 0));

        let stalled = reply.alive().unwrap_err();
        let waited = stalled.facts().iter().find_map(|fact| match fact {
            Fact::Detail("waited", said) => Some(said.clone()),
            _ => None,
        });

        assert_eq!(stalled.name(), "Stalled");
        assert_eq!(
            waited.as_deref(),
            Some("74s since the provider's last progress")
        );
        peer.finish();
    }

    /// A reply its peer wrote nothing of, past the bound it began with, is
    /// stalled on the idle bound: no progress ever came, so the wait is the
    /// one `IDLE_TIMEOUT_S` measures from the start.
    #[test]
    fn a_reply_that_never_progressed_stalls_on_the_idle_bound() {
        // One clock for the reply and for the transport that reads it: the
        // bound under test is the reply's, and the transport's own wait is
        // ended by moving that clock past the deadline, as a sleep would.
        let clock = Clock::test(None);
        let client = http::Client::new(None, false, clock.clone()).unwrap();
        let deadline = clock.now() + std::time::Duration::from_secs(1);
        let (release, held) = std::sync::mpsc::channel::<()>();
        let peer = lh_testkit::Peer::serve(1, move |_, stream| {
            // The head, and nothing after it: the reply is the wait itself.
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                      Content-Length: 5\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            // Held open, as a provider with nothing to say, until the test is
            // told what it waited past.
            let _ = held.recv_timeout(lh_testkit::HANG);
        });
        let flag = Flag::new(false);
        let response = client
            .post(
                &peer.url,
                http::Request {
                    body: b"",
                    deadline: Some(deadline),
                    ..http::Request::default()
                },
                &flag,
            )
            .unwrap();
        let (back, _mailbox) = crate::actor::mailbox();
        let mut shown = empty(Error::new("FixtureReply"));
        let started = clock.moment();
        let mut reply = Response {
            response,
            head: Head {
                status: 200,
                event_stream: true,
                retry_after: None,
                request_id: None,
                affinity: None,
            },
            clock: &clock,
            secret: None,
            id: 1,
            back: &back,
            started,
            // Nothing of the reply came: no progress, and no event begun.
            progress: None,
            receiving: None,
            settled: 0,
            shown: &mut shown,
        };

        // Past the transport's deadline and past the reply's own bound: the
        // wait the transport gave up on is the reply's to name.
        let idle = u64::from(lh_config::settings::IDLE_TIMEOUT_S) + 14;
        clock.advance(std::time::Duration::from_secs(idle));
        let stalled = reply.waited().unwrap_err();
        let waited = stalled.facts().iter().find_map(|fact| match fact {
            Fact::Detail("waited", said) => Some(said.clone()),
            _ => None,
        });

        assert_eq!(stalled.name(), "Stalled");
        assert_eq!(waited.as_deref(), Some("314s and no progress"));

        // The wait the transport gave up on fails on the same bound, and
        // says what it waited past.
        let mut bytes = [0u8; 5];
        let refused = reply.read(&mut bytes).unwrap_err();
        assert!(refused.to_string().contains("Stalled"), "{refused}");
        assert!(
            refused.to_string().contains("314s and no progress"),
            "{refused}"
        );

        drop(release);
        peer.finish();
    }

    #[test]
    fn provider_requests_use_idle_timeout_within_retry_budget() {
        let idle = lh_config::settings::IDLE_TIMEOUT_S;
        let request = http_request(b"{}", &[]);

        assert_eq!(request.timeout_ms, idle * 1000);
        assert!(request.deadline.is_none());
        assert!(idle <= lh_config::settings::RETRY_BUDGET_S_DEFAULT);
        assert!(u64::from(request.timeout_ms) <= retry::Budget::default().elapsed_ms);
    }
}
