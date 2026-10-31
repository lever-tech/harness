//! The native host: what one attempt sends and how its reply streams back,
//! the session's files, the credential, the journal and the views, for the
//! engine's model calls.
use super::{Event, Turn};
use lh_core::{
    conversation::Message,
    error::{Error, Result},
    history::History,
    json,
    media::{FILE_LIMIT, Kind, Urls},
    record::{Frame, Record},
    time::Moment,
    wire::{self, Decode, Wire, anthropic, chat, responses},
};
use lh_engine::{
    host::{Boundary, Host, Renewal},
    model::{Exchange, ModelRequest, backend_host, cache_key, provider_line},
};
use lh_host::{
    auth, cancel,
    error::PathLabel,
    file::{self, Directory, Open},
    http::{Request, Response},
};
use std::{
    collections::HashMap,
    io::{BufReader, Read},
    os::unix::ffi::OsStrExt,
    path::Path,
    time::{Duration, Instant},
};

/// Bytes one model stream may carry. A stream spends about 200 bytes of
/// framing per token, so this fits a million tokens of output; what is kept
/// of it has its own, smaller limits.
const STREAM_LIMIT: usize = 256 * 1024 * 1024;

impl Host for Turn<'_, '_> {
    fn history(&self) -> &History {
        &self.session.history
    }
    fn append(&mut self, record: Record) -> Result<()> {
        self.write(record)
    }
    fn failed(&self) -> bool {
        self.session.journal.failed
    }
    fn observe(&mut self, event: Event) -> Result<()> {
        self.emit(event)
    }
    fn now(&self) -> Moment {
        self.clock.moment()
    }
    fn pause(&mut self, at: Boundary) -> Result<()> {
        match at {
            Boundary::Step => cancel::check(self.flag),
            Boundary::Until(until) => {
                let clock = &self.clock;
                let wait = Duration::from_millis(until.since(clock.moment()));
                clock.sleep(self.flag, wait)
            }
        }
    }
    fn media(&mut self, taken: &[Kind]) -> Result<Urls> {
        let session = &self.session;
        let messages = &session.history.messages;
        urls(taken, messages, &session.journal.dir, &mut self.media)
    }
    fn post(&mut self, request: ModelRequest<'_>) -> Exchange {
        // One parse of the endpoint's host for every backend rule (TRN16).
        let backend = backend_host(request.endpoint);
        let headers = self.headers(backend.as_deref(), request.affinity);
        if let Some(lane) = &self.lane {
            let prepared = match &request.body.warm {
                None => Err(Error::new("disabled")),
                Some(Err(error)) => Err(error.clone()),
                Some(Ok(warm)) => crate::warming::request::prepare(
                    self.cfg,
                    self.frame(),
                    warm,
                    self.engine.cache_key(),
                    self.session.bytes(),
                ),
            };
            match prepared {
                Ok(prepared) => lane.real_request(prepared, self.connection.clone()),
                Err(error) => lane.invalidate(error.name()),
            }
        }
        let chatgpt = backend.as_deref() == Some("chatgpt.com");
        let (exchange, metering) = match request.wire {
            Wire::ChatCompletions => self.attempt::<chat::Decoder>(&headers, &request, chatgpt),
            Wire::OpenaiResponses => {
                self.attempt::<responses::Decoder>(&headers, &request, chatgpt)
            }
            Wire::AnthropicMessages => {
                self.attempt::<anthropic::Decoder>(&headers, &request, chatgpt)
            }
        };
        if let Some(lane) = &self.lane {
            lane.real_usage(metering.map(|usage| usage.prompt_tokens));
        }
        exchange
    }
    /// Runs the key command again, for a key that expired during the turn.
    /// Commands lose any variable that holds either key: both were fetched.
    fn renew_credential(&mut self) -> Result<Renewal> {
        let renewed = (self.connection).credential(self.cfg, true, self.flag, &self.clock)?;
        let key = renewed;
        if key.is_none() || self.key == key {
            return Ok(Renewal::Same);
        }
        self.key = key;
        Ok(Renewal::Renewed)
    }
    fn credential_failure(&self, error: Error) -> Error {
        let command = (self.cfg.profile.api_key_command.as_deref()).unwrap_or_default();
        super::key_failure(self.cfg, error, auth::login(command))
    }
}

impl Turn<'_, '_> {
    /// What an attempt to the backend at HTTPS host `backend` carries
    /// besides its body: the stream it accepts, the key, and the backend's
    /// own headers.
    fn headers(&self, backend: Option<&str>, affinity: Option<&str>) -> Vec<(String, String)> {
        let (wire, key) = (self.frame().wire, self.key.as_deref());
        headers(wire, backend, key, self.engine.cache_key(), affinity)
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
    /// One attempt, decoded as it streams, and the metering a fully framed
    /// terminal stream reported: only that may arm warming, whether or not
    /// it produced a usable answer.
    fn attempt<D: Decode + Default>(
        &mut self,
        headers: &[(String, String)],
        model: &ModelRequest<'_>,
        chatgpt: bool,
    ) -> (Exchange, Option<lh_core::usage::Usage>) {
        let request = Request {
            body: &model.body.bytes,
            headers,
            timeout_ms: lh_config::settings::IDLE_TIMEOUT_S * 1000,
            response_limit: STREAM_LIMIT,
            ..Request::default()
        };
        let mut decoder = D::default();
        let flag = self.flag;
        // No record is written while an attempt streams, so one mark before
        // it holds for every line the attempt reports.
        self.mark();
        // Streamed text is a live line too: report it the way the turn
        // reports everything else.
        let mut emit = |event: Event| self.sink.report(event);
        let (mut shown, mut status, mut bytes) = ((0, 0), 0, 0);
        let (mut retry_after, mut request_id, mut affinity) = (None, None, None);
        let mut timed = Timed::default();
        let mut accounted = false;
        let clock = &self.clock;
        let started = clock.now();
        let result = (self.connection.client.post(model.endpoint, request, flag))
            .and_then(|mut response| {
                status = response.status;
                request_id = response.request_id.take();
                if chatgpt {
                    affinity = response.codex_turn_state.take();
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
                        let error = Error::new("HttpStatus").with(lh_core::Fact::Status(status));
                        Err(match retry_after {
                            Some(wait) => error.with(lh_core::Fact::Detail(
                                "retry after",
                                format!("{}s", wait.as_secs()),
                            )),
                            None => error,
                        })
                    }
                };
                bytes = response.bytes;
                result
            })
            .and_then(|()| decoder.result());
        let metering = accounted.then(|| decoder.usage().ok().flatten()).flatten();
        let (text, thought) = decoder.shown();
        let ms = |span: Option<(Instant, Instant)>| {
            span.map(|(first, last)| [first, last].map(|at| (at - started).as_millis() as u64))
        };
        let exchange = Exchange {
            result,
            content: text[..shown.0].into(),
            reasoning: thought[..shown.1].into(),
            status,
            retry_after,
            bytes,
            output_ms: ms(timed.any),
            answer_ms: ms(timed.answer),
            request_id,
            affinity,
        };
        (exchange, metering)
    }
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
/// there, unchanged, and of a type in `taken`. `encoded` keeps them for the
/// run.
fn urls(
    taken: &[lh_core::media::Kind],
    messages: &[Message],
    dir: &Directory,
    encoded: &mut HashMap<String, String>,
) -> Result<Urls> {
    let files = || messages.iter().flat_map(|m| &m.files);
    // What the files take in a body is summed before any is read (R09):
    // a URL is about 4/3 of its file.
    let (mut unread, mut size) = (Vec::new(), 0u64);
    let mut seen = std::collections::HashSet::new();
    for media in files() {
        let name = media.file();
        let path = dir.path().join(&name);
        let fail = |error: &'static str| Error::new(error).path(&path);
        if !taken.contains(&media.kind) {
            return Err(fail("UnsupportedMedia"));
        }
        if !seen.insert(&media.sha256) {
            continue;
        }
        if let Some(url) = encoded.get(&media.sha256) {
            size += url.len() as u64;
            continue;
        }
        let file =
            file::missing(dir.file(&name, Open::Read))?.ok_or_else(|| fail("MissingMedia"))?;
        size += file.metadata()?.len().div_ceil(3) * 4;
        unread.push((media, path, file));
    }
    if size > lh_core::wire::BODY_LIMIT as u64 {
        return Err(Error::new("RequestLimit"));
    }
    // Each file is read, checked and encoded once per run (UX10).
    for (media, path, file) in unread {
        let bytes = file::read_all(file, FILE_LIMIT).map_err(|error| error.path(&path))?;
        if lh_core::digest::hex(&file::sha256(&bytes)) != media.sha256 {
            return Err(Error::new("MediaChanged").path(&path));
        }
        encoded.insert(media.sha256.clone(), media.url(&bytes));
    }
    let mut urls = Urls::default();
    for media in files() {
        if !urls.again(&media.sha256) {
            urls.insert(media.sha256.clone(), encoded[&media.sha256].clone());
        }
    }
    Ok(urls)
}

/// Replies whose thinking a request with `frame` would leave out, in the
/// session at `path`: seals that do not go, and reasoning a changed prefix
/// drops. The target profile's media policy and files are checked too. The
/// frame's instructions are the system message, as recording it makes.
pub fn dropped(frame: &Frame, messages: &[Message], path: &Path, taken: &[Kind]) -> Result<usize> {
    let dir = Directory::open(path)?;
    let mut messages = messages.to_vec();
    match messages.first_mut() {
        Some(system) => *system = frame.system(),
        None => messages.push(frame.system()),
    }
    let mut urls = urls(taken, &messages, &dir, &mut HashMap::new())?;
    let key = cache_key(file::sha256, path.as_os_str().as_bytes());
    Ok(lh_engine::model::body(frame, &messages, &mut urls, &key, file::sha256, false)?.unsent)
}

/// What a request of `wire` to the backend at HTTPS host `backend` carries
/// besides its body: the stream it accepts, `key`, and the backend's own
/// headers for `session` and the run's routing token.
pub(crate) fn headers(
    wire: Wire,
    backend: Option<&str>,
    key: Option<&str>,
    session: &str,
    affinity: Option<&str>,
) -> Vec<(String, String)> {
    let mut headers = vec![("accept".into(), "text/event-stream".into())];
    let claude = wire == Wire::AnthropicMessages;
    if claude {
        headers.push(("anthropic-version".into(), "2023-06-01".into()));
    }
    if let Some(key) = key {
        headers.push(match claude {
            true => ("x-api-key".into(), key.to_string()),
            false => ("authorization".into(), format!("Bearer {key}")),
        });
    }
    headers.extend(backend_headers(backend, key, session, affinity));
    headers
}

/// OpenCode routes and caches by a per-conversation ID and asks clients to
/// send one in a header. No other origin receives that header. ChatGPT needs
/// `session-id` as well as the Responses body cache key, and takes the run's
/// routing token back. The headers a known backend wants, by its HTTPS host.
fn backend_headers(
    backend: Option<&str>,
    key: Option<&str>,
    session: &str,
    affinity: Option<&str>,
) -> Vec<(String, String)> {
    match backend {
        Some("opencode.ai") => vec![("x-opencode-session".into(), session.into())],
        Some("chatgpt.com") => {
            let mut headers = auth::chatgpt::headers(key);
            headers.push(("session-id".into(), session.into()));
            headers.extend(affinity.map(|value| ("x-codex-turn-state".into(), value.into())));
            headers
        }
        _ => Vec::new(),
    }
}

/// The message a failed request's JSON body names, if any. Bounded, so a body
/// cannot flood the terminal or the caller.
fn provider_message(response: &mut Response<'_>) -> Option<String> {
    const BODY: u64 = 8 * 1024;
    let mut bytes = Vec::new();
    let mut reader = (&mut *response).take(BODY);
    reader.read_to_end(&mut bytes).ok()?;
    provider_said(&bytes)
}
/// What a provider said in an error body, on one line: OpenAI's
/// `error.message`, else a string `error`, a top-level `message` or a string
/// `detail`, else a short UTF-8 text body (TRN05).
fn provider_said(bytes: &[u8]) -> Option<String> {
    const TEXT: usize = 1024;
    let said = match json::value(bytes) {
        Ok(value) => {
            let error = value.get("error");
            let fields = [error.and_then(|error| error.get("message")), error];
            (fields
                .into_iter()
                .chain([value.get("message"), value.get("detail")]))
            .flatten()
            .find_map(serde_json::Value::as_str)?
            .to_owned()
        }
        Err(_) if bytes.len() <= TEXT => std::str::from_utf8(bytes).ok()?.to_owned(),
        Err(_) => return None,
    };
    provider_line(&said)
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

    use lh_core::{base64, conversation::Role};
    use lh_engine::model::Body;
    use lh_host::config::Config;

    fn session_id(path: &Path) -> String {
        cache_key(file::sha256, path.as_os_str().as_bytes())
    }
    fn backend(
        endpoint: &str,
        key: Option<&str>,
        path: &Path,
        affinity: Option<&str>,
    ) -> Vec<(String, String)> {
        let host = backend_host(endpoint);
        backend_headers(host.as_deref(), key, &session_id(path), affinity)
    }
    fn body(frame: &Frame, messages: &[Message], urls: &mut Urls, path: &Path) -> Result<Body> {
        lh_engine::model::body(
            frame,
            messages,
            urls,
            &session_id(path),
            file::sha256,
            false,
        )
    }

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
        let mut log = crate::turn::NativeHost::default();
        let mut turn = Turn::open(cfg, &task, path, &mut log, &mut sink, &flag, &clock).unwrap();
        assert!(turn.run.affinity().is_none());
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
                &mut crate::turn::NativeHost::default(),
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
            let response = turn.model_call().unwrap();
            turn.record(response.message).unwrap();
            assert!(turn.run.affinity().is_none());
            let response = turn.model_call().unwrap();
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
            turn.model_call().unwrap();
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

    /// UX10/R09: a file is read and encoded once per run, however many
    /// requests send it; what the files take is summed before any is read.
    #[test]
    fn media_is_encoded_once_per_run_and_measured_before_it_is_read() {
        let tmp = tempdir();
        let dir = Directory::open(tmp.path()).unwrap();
        let png = |bytes: &[u8]| lh_core::media::Media {
            kind: Kind::Png,
            bytes: bytes.len(),
            width: 1,
            height: 1,
            sha256: lh_core::digest::hex(&file::sha256(bytes)),
            name: None,
        };
        // Session files are private, or lh refuses them.
        let private = |name: String| {
            use std::os::unix::fs::OpenOptionsExt;
            (std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true))
            .mode(0o600)
            .open(tmp.path().join(name))
            .unwrap()
        };
        let media = png(b"synthetic");
        private(media.file()).write_all(b"synthetic").unwrap();
        let mut message = Message::text(Role::User, "look".into());
        message.files = vec![media.clone()];
        let messages = [message.clone(), message];
        let mut encoded = HashMap::new();
        let first = urls(&[Kind::Png], &messages, &dir, &mut encoded).unwrap();
        // Changed on disk mid-run: the run sends what it checked, unread.
        private(media.file()).write_all(b"changed").unwrap();
        let mut again = urls(&[Kind::Png], &messages, &dir, &mut encoded).unwrap();
        let mut first = first;
        assert_eq!(again.take(&media.sha256), first.take(&media.sha256));
        assert_eq!(again.take(&media.sha256), media.url(b"synthetic"));
        let fresh = urls(&[Kind::Png], &messages, &dir, &mut HashMap::new());
        assert_eq!(
            fresh.err().map(|e| e.name().to_owned()).as_deref(),
            Some("MediaChanged")
        );
        // Files whose URLs outgrow a body fail before one is read.
        let huge = png(b"huge");
        private(huge.file())
            .set_len(lh_core::wire::BODY_LIMIT as u64)
            .unwrap();
        let mut message = Message::text(Role::User, "look".into());
        message.files = vec![huge];
        let error = urls(&[Kind::Png], &[message], &dir, &mut HashMap::new())
            .err()
            .unwrap();
        assert_eq!(error.name(), "RequestLimit");
    }

    #[test]
    fn an_error_body_says_what_the_provider_said_in_each_shape() {
        let said = |body: &str| provider_said(body.as_bytes());
        let words = Some("over capacity".to_owned());
        for body in [
            r#"{"error":{"message":"over capacity"}}"#,
            r#"{"error":"over capacity"}"#,
            r#"{"message":"over capacity"}"#,
            r#"{"detail":"over capacity"}"#,
            "over capacity\n",
        ] {
            assert_eq!(said(body), words, "{body}");
        }
        assert_eq!(said(r#"{"detail":[{"loc":"body"}]}"#), None);
        assert_eq!(
            said(&"x".repeat(2048)),
            None,
            "a long text body is not words"
        );
        assert_eq!(provider_said(&[0xff, 0xfe]), None);
    }

    /// TRN08/H5: the host keeps the key its command printed for the
    /// session, runs the command again only when the provider refuses the
    /// key, and never for a turn a changed endpoint refuses.
    #[test]
    fn the_key_command_runs_once_per_session_until_the_provider_refuses_it() {
        let tmp = tempdir();
        let peer = CodexPeer::start(vec![
            reply(200, None, &stream(None)),
            reply(401, None, ""),
            reply(200, None, &stream(None)),
        ]);
        let mut cfg = codex_config(tmp.path(), &peer);
        cfg.profile.api_key_command = Some(
            "n=1; [ -f r1 ] && n=2; [ -f r2 ] && n=3; : > r$n; printf synthetic-key-$n".into(),
        );
        let path = tmp.path().join("session");
        let clock = Clock::test(None);
        let flag = Flag::new(false);
        let servers = Servers::new(clock.clone());
        let mut emit = |_: Event| Ok(());
        let mut sink = Sink {
            faulted: false,
            origin: None,
            spawn: Arc::new(|_| Err(Error::new("UnexpectedChild"))),
            emit: &mut emit,
            live: None,
            incarnation: None,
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
        let mut host = crate::turn::NativeHost::default();
        let mut turn = |cfg: &Config, sink: &mut Sink<'_>| {
            let task = Task::Prompt("ask".into());
            crate::turn::run(cfg, &task, &path, &mut host, None, sink, &flag, &clock)
        };
        for _ in 0..2 {
            assert_eq!(turn(&cfg, &mut sink).unwrap(), Outcome::Completed);
        }
        cfg.profile.endpoint = "https://elsewhere.invalid/v1/responses".into();
        cfg.profile.api_key_command = Some("exit 3".into());
        let error = turn(&cfg, &mut sink).unwrap_err();
        assert_eq!(error.name(), "EndpointChanged");
        let keys: Vec<_> = (peer.finish().iter())
            .map(|r| header(r, "authorization").map(str::to_owned))
            .collect();
        let key = |n: u8| Some(format!("Bearer synthetic-key-{n}"));
        assert_eq!(keys, [key(1), key(1), key(2)]);
        assert!(tmp.path().join("r2").exists() && !tmp.path().join("r3").exists());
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
            turn.model_call().unwrap();
            turn.model_call().unwrap();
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
            turn.model_call().unwrap();
            assert_eq!(turn.run.affinity(), Some("synthetic-routing-broken-stream"));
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
                turn.model_call().unwrap();
                assert!(turn.run.affinity().is_none());
                turn.model_call().unwrap();
                turn.model_call().unwrap();
                assert_eq!(turn.run.affinity(), Some("synthetic-routing-valid"));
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
                        turn.model_call().unwrap();
                        let first = turn.run.affinity().unwrap().to_owned();
                        ready.send(()).unwrap();
                        wait.recv_timeout(lh_testkit::HANG).unwrap();
                        for _ in 0..2 {
                            turn.model_call().unwrap();
                            assert_eq!(turn.run.affinity(), Some(first.as_str()));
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
                &mut crate::turn::NativeHost::default(),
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
                turn.model_call().unwrap();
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
                turn.model_call().unwrap();
                assert!(turn.run.affinity().is_none());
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
        let opencode = body(&opencode, &messages, &mut Urls::default(), Path::new("/s")).unwrap();
        let sent = json::value(&opencode.bytes).unwrap();
        assert_eq!(sent["messages"][2]["reasoning_content"], "half");
        assert!(sent["messages"][2].get("reasoning").is_none());
        // A loopback peer, which every offline test sends to, keeps the
        // field its streams carry.
        let local = frame("http://127.0.0.1:1/v1/chat/completions");
        let local = body(&local, &messages, &mut Urls::default(), Path::new("/s")).unwrap();
        let sent = json::value(&local.bytes).unwrap();
        assert_eq!(sent["messages"][2]["reasoning"], "half");
        assert!(sent["messages"][2].get("reasoning_content").is_none());
    }
}
