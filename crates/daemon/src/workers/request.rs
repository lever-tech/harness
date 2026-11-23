//! One provider request, with no retry or session state.
use super::{Job, Settings};
use crate::actor::Handle;
use lh_core::{
    conversation::Message,
    error::{Error, Fact, Result},
    model::{CacheTtl, Wire},
    usage::{Cost, Usage},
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
};
use lh_wire::{
    self as wire,
    event::Event,
    request::{backend_host, body, cache_key},
    stream::{self, Head, Reply},
};
use std::{
    io::Read,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

/// Starts a request worker; spawn failure is also one terminal reply.
pub(super) fn start(
    settings: Arc<Settings>,
    id: u64,
    request: Request,
    back: Handle,
) -> Option<Job<u64>> {
    let cancel = Arc::new(Flag::new(false));
    let flag = cancel.clone();
    let completed = Arc::new(AtomicBool::new(false));
    let done = completed.clone();
    let reply = back.clone();
    let spawned = thread::Builder::new()
        .name("provider".into())
        .spawn(move || {
            let summary =
                super::media::summary(request.messages.iter().map(|message| message.as_ref()));
            let mut exchange = empty(Error::new("WorkerPanicked"));
            let result = catch_unwind(AssertUnwindSafe(|| {
                perform(&settings, id, request, &flag, &reply, &mut exchange)
            }));
            match result {
                Ok(Err(error)) => exchange.result = Err(error),
                Err(_) => exchange.result = Err(Error::new("WorkerPanicked")),
                Ok(Ok(())) => {}
            }
            exchange.result = exchange
                .result
                .map_err(|error| super::media::annotate(error, summary.as_deref()));
            if cancel::check(&flag).is_err() {
                exchange.result = Err(Error::new(Error::CANCELLED));
            }
            done.store(true, Ordering::Release);
            reply.send(Input::Replied {
                request: id,
                exchange: Box::new(exchange),
            });
        });
    match spawned {
        Ok(thread) => Some(Job {
            key: id,
            cancel,
            completed,
            thread,
        }),
        Err(error) => {
            back.send(failed(id, Error::from(error)));
            None
        }
    }
}

/// Gives even a failure before encoding truthful absent transport evidence.
fn empty(error: Error) -> Exchange {
    Exchange {
        result: Err(error),
        usage: None,
        content: String::new(),
        reasoning: String::new(),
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
    settings: &Settings,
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
    let encoded = body(&request.frame, &messages, &mut urls, key, file::sha256)?;
    evidence.sent = Sent {
        body_sha256: encoded.sha256,
        prefix: encoded.prefix,
        unsent_thinking: encoded.unsent,
    };

    let secret = config
        .profile
        .api_key_command
        .as_deref()
        .map(|command| auth::api_key(config, command, flag, &settings.clock))
        .transpose()?;
    let backend = backend_host(&request.frame.endpoint);
    let headers = request_headers(
        settings,
        request.frame.wire,
        backend.as_deref(),
        secret.as_deref(),
        key,
    );
    let client = settings.client()?;
    let started = settings.clock.moment();
    let response = client.post(
        &request.frame.endpoint,
        http::Request {
            body: &encoded.bytes,
            headers: &headers,
            response_limit: 256 * 1024 * 1024,
            ..http::Request::default()
        },
        flag,
    )?;
    evidence.status = response.status;
    evidence.request_id = response.request_id.clone();
    evidence.retry_after_ms = response
        .retry_after
        .filter(|_| matches!(response.status, 429 | 500..=599))
        .map(|seconds| seconds.saturating_mul(1000));
    let mut reply = Response {
        response,
        clock: &settings.clock,
        secret: secret.as_deref(),
        id,
        back,
        started,
        shown: evidence,
    };
    let decoded = match request.frame.wire {
        lh_core::model::Wire::ChatCompletions => {
            stream::decode::<wire::chat::Decoder>(&mut reply, started)
        }
        lh_core::model::Wire::OpenaiResponses => {
            stream::decode::<wire::responses::Decoder>(&mut reply, started)
        }
        lh_core::model::Wire::AnthropicMessages => {
            stream::decode::<wire::anthropic::Decoder>(&mut reply, started)
        }
    };
    evidence.result = decoded.result.map_err(|error| {
        if decoded.status == 401 {
            auth::refused_key(config, error)
        } else {
            error
        }
    });
    evidence.usage = decoded.usage;
    evidence.content = decoded.content;
    evidence.reasoning = decoded.reasoning;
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
        backend.as_deref(),
        decoded.status,
        evidence.result.is_ok(),
        decoded.affinity,
    );

    // Only Claude is asked to keep a prompt, and charges for keeping it.
    let frame = &request.frame;
    let claude = frame.wire == Wire::AnthropicMessages;
    let written = claude.then(|| frame.cache_ttl.unwrap_or_default());
    let rates = config.profile.rates(&frame.model);
    let priced = decoded.usage.zip(rates);

    evidence.cost_usd_estimate = priced
        .filter(|(usage, _)| !usage.reports_cost())
        .and_then(|(usage, rates)| usage.estimate(&rates, written));

    // Cold, the prompt is a write only where the provider counts one.
    evidence.cold_usd_estimate = priced
        .and_then(|(usage, rates)| cold_estimate(frame.wire, frame.cache_ttl, &usage, &rates));
    Ok(())
}

/// Builds provider headers including any transient in-memory ChatGPT turn affinity.
fn request_headers(
    settings: &Settings,
    wire: Wire,
    backend: Option<&str>,
    secret: Option<&str>,
    key: &str,
) -> Vec<(String, String)> {
    let affinity = settings
        .affinity
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    inference::headers(wire, backend, secret, key, affinity.as_deref())
}

/// Keeps the latest ChatGPT turn-state affinity in memory only after a 200 OK
/// exchange succeeds; never logs or persists it.
fn record_affinity(
    settings: &Settings,
    backend: Option<&str>,
    status: u16,
    ok: bool,
    affinity: Option<String>,
) {
    if backend == Some("chatgpt.com")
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
    clock: &'a Clock,
    secret: Option<&'a str>,
    id: u64,
    back: &'a Handle,
    started: lh_core::time::Moment,
    shown: &'a mut Exchange,
}

impl Read for Response<'_, '_> {
    /// Reads within the HTTP leaf's idle, byte and cancellation bounds.
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        let read = self.response.read(bytes);
        self.shown.bytes = self.response.bytes;
        read
    }
}

impl Reply for Response<'_, '_> {
    /// Removes the fetched credential before retaining allowlisted provider fields.
    fn provider_error(&self, error: Error, provider: lh_core::diagnostic::Provider) -> Error {
        let secrets: Vec<_> = self.secret.into_iter().collect();
        error.with(Fact::Provider(provider.sanitized(&secrets)))
    }
    /// Tool arguments, not the first text byte, mark a streamed call.
    fn calling(&mut self) -> Result<()> {
        self.timing(true);
        if self.back.send(Input::Delta {
            request: self.id,
            delta: Delta::Call,
        }) {
            Ok(())
        } else {
            Err(Error::new(Error::CANCELLED))
        }
    }
    /// Reports the response head without payloads or credentials.
    fn head(&self) -> Head {
        Head {
            status: self.response.status,
            event_stream: self.response.event_stream,
            retry_after: self.response.retry_after,
            request_id: self.response.request_id.clone(),
            affinity: self.response.codex_turn_state.clone(),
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
    /// Keeps observed timing if the decoder unwinds before returning its evidence.
    fn timing(&mut self, answer: bool) {
        let ms = self.clock.moment().since(self.started);
        self.shown.output_ms.get_or_insert([ms, ms])[1] = ms;
        if answer {
            self.shown.answer_ms.get_or_insert([ms, ms])[1] = ms;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_session::record::VERSION;
    use serde_json::json;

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
    fn chatgpt_turn_affinity_is_captured_on_200_ok_replayed_scoped_and_reset_on_remake() {
        use crate::actor::Workers;
        use lh_host::{clock::Clock, config::Config};
        use lh_session::fold::State;

        let dir = lh_testkit::tempdir();
        let config_path = dir.path().join("config.json");
        lh_testkit::write(
            &config_path,
            lh_testkit::config(json!({
                "endpoint": "https://chatgpt.com/backend-api/codex/responses",
                "model": "gpt-5"
            })),
        );
        let config = Config::load(&config_path, None).unwrap();
        let clock = Clock::test(None);
        let born: Record = serde_json::from_value(json!({
            "type": "session",
            "version": VERSION,
            "shells": [{"name": "shell", "launcher": ["sh", "-c"]}],
            "directory": dir.path().to_str().unwrap(),
            "created_ms": 1
        }))
        .unwrap();
        let mut host = super::super::Host::new(config, dir.path(), &born, clock.clone());
        let has_turn = |headers: &[(String, String)]| {
            headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("x-codex-turn-state"))
                .map(|(_, v)| v.clone())
        };

        // Turn 1: no affinity yet.
        let h1 = request_headers(
            &host.settings,
            Wire::OpenaiResponses,
            Some("chatgpt.com"),
            None,
            "sess",
        );
        assert_eq!(has_turn(&h1), None);

        // Non-200 or failed response must NOT record affinity.
        record_affinity(
            &host.settings,
            Some("chatgpt.com"),
            429,
            false,
            Some("stale-429".into()),
        );
        record_affinity(
            &host.settings,
            Some("chatgpt.com"),
            200,
            false,
            Some("stale-err".into()),
        );
        assert_eq!(*host.settings.affinity.lock().unwrap(), None);

        // Non-chatgpt.com endpoint must NOT record affinity.
        record_affinity(
            &host.settings,
            Some("api.openai.com"),
            200,
            true,
            Some("other-host".into()),
        );
        assert_eq!(*host.settings.affinity.lock().unwrap(), None);

        // 200 OK on chatgpt.com records affinity and replays on the next chatgpt.com turn only.
        record_affinity(
            &host.settings,
            Some("chatgpt.com"),
            200,
            true,
            Some("turn-token-1".into()),
        );
        let h2 = request_headers(
            &host.settings,
            Wire::OpenaiResponses,
            Some("chatgpt.com"),
            None,
            "sess",
        );
        assert_eq!(has_turn(&h2).as_deref(), Some("turn-token-1"));
        let h_other = request_headers(
            &host.settings,
            Wire::OpenaiResponses,
            Some("api.openai.com"),
            None,
            "sess",
        );
        assert_eq!(has_turn(&h_other), None);

        // Non-200 later response does not clobber existing affinity.
        record_affinity(
            &host.settings,
            Some("chatgpt.com"),
            500,
            false,
            Some("turn-500".into()),
        );
        assert_eq!(
            host.settings.affinity.lock().unwrap().as_deref(),
            Some("turn-token-1")
        );

        // Exchange structurally carries no affinity field, so nothing persists it to session records.
        let Exchange {
            result: _,
            usage: _,
            content: _,
            reasoning: _,
            status: _,
            retry_after_ms: _,
            bytes: _,
            output_ms: _,
            answer_ms: _,
            request_id: _,
            cost_usd_estimate: _,
            cold_usd_estimate: _,
            sent: _,
        } = empty(Error::new("Ok"));

        // Profile remake + adopt resets transient affinity to None.
        let shells = lh_host::config::shells(&host.settings.config, &[], &[], dir.path()).unwrap();
        let (mut opening, machine) = crate::open::configured(
            &host.settings.config,
            (shells, dir.path().to_path_buf()),
            "s1",
            &clock,
        );
        opening.push(Record::Grant(Box::new(machine.grant)));
        let serialized = serde_json::to_string(&opening).unwrap();
        assert!(!serialized.contains("turn-token-1"));
        let state = State::replay(&opening).unwrap();
        let _ = host.remake("", &state).unwrap();
        host.adopt(true);
        assert_eq!(*host.settings.affinity.lock().unwrap(), None);
    }
}
