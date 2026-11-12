//! The native host for the engine's model calls: what one attempt sends and how its
//! reply streams back, plus the session's files, the credential, the journal and the views.
use super::{Event, Task, Turn, effects::Fact};
use lh_core::{
    conversation::Message,
    error::{Error, Result},
    history::History,
    media::{FILE_LIMIT, Kind, Urls},
    record::{Frame, Record},
    time::Moment,
    wire::Wire,
};
use lh_engine::{
    host::{Boundary, Head, Host, Ran, Renewal, Ruling},
    model::{ModelRequest, backend_host, cache_key},
    tools::Request,
};
use lh_host::{
    auth, cancel,
    error::PathLabel,
    file::{self, Directory, Open},
};
use std::{collections::HashMap, os::unix::ffi::OsStrExt, path::Path};

impl Host for Turn<'_, '_, '_> {
    fn diagnose(&mut self, error: Error) -> Error {
        self.diagnose(error)
    }
    fn provider_error(&self, error: Error, provider: lh_core::diagnostic::Provider) -> Error {
        let key = self.connection.key();
        let secrets: Vec<_> = self.key.iter().chain(&key).map(String::as_str).collect();
        error.with(lh_core::error::Fact::Provider(provider.sanitized(&secrets)))
    }

    fn service_reads(&mut self) {
        if let Some(mailbox) = self.channels.mailbox.as_ref() {
            mailbox.service_reads(
                self.session.history,
                self.session.journal.projection_end(),
                self.session.journal.durable_end(),
            );
        }
    }
    fn acknowledgements(&mut self) -> Vec<lh_engine::admission::Acknowledgement> {
        self.channels.mailbox.as_mut().map_or_else(Vec::new, |m| {
            m.validated_acknowledgements(self.session.history, self.session.journal.unchanged())
        })
    }
    fn acknowledged(&mut self, route: u64, result: Result<()>) {
        let end = self.session.journal.durable_end();
        if let Some(mailbox) = self.channels.mailbox.as_mut() {
            mailbox.acknowledged(route, result, end);
        }
    }
    fn sync_acknowledgements(&mut self) -> Result<()> {
        self.session
            .journal
            .fence(lh_host::session::journal::Fence::Acked)
            .inspect_err(|e| self.fault(e))
    }
    fn admissions(&mut self) -> Vec<lh_engine::admission::Command> {
        if let Some(mailbox) = self.channels.mailbox.as_mut() {
            return mailbox.admissions();
        }
        #[cfg(test)]
        if let Some(commands) = self.channels.commands {
            return commands.drain();
        }
        Vec::new()
    }
    fn admission_guard(&self, route: u64) -> Result<()> {
        if route == 0 {
            return cancel::check(&self.flag);
        }
        self.channels
            .mailbox
            .as_ref()
            .ok_or(Error::new("AdmissionRoute"))?
            .admission_guard(route)
    }
    fn append_accept(&mut self, record: Record, defer: bool) -> Result<()> {
        let sync = if defer {
            lh_host::session::journal::Sync::Later
        } else {
            lh_host::session::journal::Sync::Fence(lh_host::session::journal::Fence::Accepted)
        };
        self.session.append_with(record, sync).inspect_err(|error| {
            // Ledger backpressure rejects before any write, so only an actual journal failure may
            // fault accepted work and its follow-ups.
            if self.session.journal.failed {
                self.fault(error);
            }
        })
    }
    fn receipt(&mut self, route: u64, result: Result<u64>, fresh: bool) {
        let end = self.session.journal.durable_end();
        if let Some(mailbox) = self.channels.mailbox.as_mut() {
            let pending = result
                .as_ref()
                .ok()
                .and_then(|input| self.session.history.inputs.get(*input));
            mailbox.receipt(route, result, Some(end), fresh, pending);
        } else {
            #[cfg(test)]
            if fresh
                && let Ok(input) = result
                && self.session.history.inputs.get(input).is_some_and(|p| {
                    self.start
                        .input
                        .as_ref()
                        .is_none_or(|key| p.client != key.client || p.id != key.id)
                })
            {
                self.selected.push(input);
            }
        }
    }

    fn next(&mut self, at: Boundary) -> lh_engine::host::Inbox {
        if let Boundary::Child {
            watch,
            until,
            stopped,
        } = at
        {
            let result = match &mut self.child_watch {
                Some((current, set)) if *current == watch => {
                    let channels = &self.channels;
                    // A stopped run's wait is for its children, so its own stop
                    // must not wake it again and again.
                    let flag = (!stopped).then_some(&*self.flag);
                    set.wait(&self.clock, flag, until, || {
                        if (channels.mailbox.as_ref()).is_some_and(|m| m.child_work(stopped)) {
                            return true;
                        }
                        #[cfg(test)]
                        if channels.commands.is_some_and(|commands| commands.pending()) {
                            return true;
                        }
                        false
                    })
                }
                _ => Err(Error::new("ChildWatchChanged")),
            };
            if let Err(error) = result {
                self.child_watch_error = Some(error);
            }
        }
        if let Some(mailbox) = self.channels.mailbox.as_mut() {
            return mailbox.next(at);
        }
        if let Boundary::Until(until) = at {
            let _ = self.clock.sleep(
                &self.flag,
                std::time::Duration::from_millis(until.since(self.clock.moment())),
            );
        }
        #[cfg(test)]
        let inputs = self.selected.clone();
        #[cfg(not(test))]
        let inputs = Vec::new();
        lh_engine::host::Inbox {
            inputs,
            intent: if cancel::check(&self.flag).is_err() {
                lh_engine::input::Intent::Stop
            } else {
                lh_engine::input::Intent::Run
            },
            close: matches!(at, Boundary::Idle { .. }),
            settings: None,
        }
    }
    fn begin_run(&mut self, task: &Task, _: Option<&lh_engine::input::Accepted>) -> Result<()> {
        // An abandoned wait's failure must not poison an eligible follow-up.
        self.child_watch = None;
        self.child_watch_error = None;
        self.lane.iter().for_each(|lane| lane.set_active(true));
        self.agents = super::agents::Agents::default();
        self.media.clear();
        self.done_at = None;
        let name = self.name.take();
        self.start_task(name.as_deref(), task)
    }
    fn delivering(&mut self, id: &lh_engine::input::Id) -> Result<()> {
        if let Some(mailbox) = self.channels.mailbox.as_mut() {
            return mailbox.delivering(id);
        }
        cancel::check(&self.flag)?;
        Ok(())
    }
    fn consumed(&mut self, id: &lh_engine::input::Id) {
        if let Some(mailbox) = self.channels.mailbox.as_mut() {
            mailbox.consumed(id, self.session.bytes());
        }
        #[cfg(test)]
        self.selected
            .retain(|input| self.session.history.inputs.get(*input).is_some());
    }
    fn watch_children(&mut self, names: &[String]) -> Result<lh_engine::host::ChildWatch> {
        if let Some(error) = self.child_watch_error.take() {
            return Err(error);
        }
        let watch = lh_engine::host::ChildWatch::new(self.next_operation()?);
        let set = super::child_wait::WaitSet::new(self, names)?;
        self.child_watch = Some((watch, set));
        Ok(watch)
    }
    fn unwatch_children(&mut self, watch: lh_engine::host::ChildWatch) {
        if self
            .child_watch
            .as_ref()
            .is_some_and(|(current, _)| *current == watch)
        {
            self.child_watch = None;
        }
    }
    fn saved_output(&self, number: usize) -> Option<String> {
        lh_host::executor::saved(&self.session.journal.dir, number)
    }
    fn stop_child(&mut self, name: &str) {
        self.stop_child(name);
    }
    fn children_waiting(&mut self, waiting: bool) {
        if waiting {
            self.progress
                .phase(self.start.run, lh_core::status::Phase::Agents, None);
        }
        self.lane.iter().for_each(|lane| lane.pause(waiting));
    }
    fn release_children(&mut self) {
        self.agents.stop();
    }
    fn failure(&self, error: Error) -> Error {
        self.files(error)
    }
    fn stamp_done(&self, done: &mut Record) {
        super::stamp(done, self.progress.finish(self.start.run));
    }
    fn end_run(&mut self, end: &lh_engine::input::Completion) {
        let done_at = end.recorded.then(|| self.session.bytes());
        if end.result.is_err()
            && let Some(live) = self.live.take()
        {
            live.discard();
        }
        self.faulted |= self.session.journal.failed;
        self.done_at = done_at;
        let _ = self.emit(Event::Record(end.done.clone()));
    }
    fn transition(
        &mut self,
        end: &lh_engine::input::Completion,
        next: Option<&lh_engine::input::Accepted>,
        forced: bool,
    ) -> Result<bool> {
        let rebound = match self.channels.mailbox.as_mut() {
            Some(mailbox) => mailbox.transition(end, next, forced)?,
            None => None,
        };
        let Some((run, seen, flag)) = rebound else {
            return Ok(false);
        };
        self.flag = super::ActiveFlag::Owned(flag);
        let start = &mut self.start;
        (start.run, start.seen) = (run, seen);
        if let Some(parent) = &mut start.parent {
            parent.run = run;
        }
        start.input = next.map(|input| input.id.clone());
        start.origin = None;
        self.live = None;
        Ok(true)
    }

    fn shell(&self) -> &lh_core::argv::Argv {
        &self.shell
    }
    fn sync_inputs(&mut self) -> Result<()> {
        self.session
            .journal
            .fence(lh_host::session::journal::Fence::Inputs)
            .inspect_err(|error| self.fault(error))
    }
    fn sync_decisions(&mut self) -> Result<()> {
        self.session
            .sync_decisions()
            .inspect_err(|error| self.fault(error))?;
        self.decision_end = Some(self.session.journal.durable_end());
        Ok(())
    }
    fn history(&self) -> &History {
        self.session.history
    }
    fn append(&mut self, record: Record) -> Result<()> {
        self.write(record)
    }
    fn failed(&self) -> bool {
        self.session.journal.failed
    }
    fn phase(&mut self, phase: lh_core::status::Phase, call: Option<&str>) -> Result<()> {
        self.progress.phase(self.start.run, phase, call);
        Ok(())
    }
    fn observe(&mut self, event: Event) -> Result<()> {
        self.emit(event)
    }
    fn now(&self) -> Moment {
        self.clock.moment()
    }
    fn media(&mut self, taken: &[Kind]) -> Result<Urls> {
        let session = &self.session;
        let messages = &session.history.messages;
        urls(taken, messages, &session.journal.dir, &mut self.media)
    }
    fn post(&mut self, request: ModelRequest<'_>) -> Result<Head> {
        self.reply = Some(self.send(request)?);
        match self.fact()? {
            Fact::Head(head) => Ok(head),
            _ => Err(Error::new("InvalidEffectCompletion")),
        }
    }
    fn read(&mut self) -> Result<Option<Vec<u8>>> {
        match self.fact()? {
            Fact::Bytes(bytes) => Ok(Some(bytes)),
            Fact::End => Ok(None),
            Fact::Head(_) => Err(Error::new("InvalidEffectCompletion")),
        }
    }
    fn close(&mut self) {
        let Some(raw) = &self.reply else {
            return;
        };
        raw.cancel();
        while !matches!(self.fact(), Ok(Fact::End)) {}
        self.reply = None;
    }
    fn credential(&mut self, renew: bool) -> Result<Renewal> {
        // Commands lose any variable that holds either key, because both were fetched.
        let cfg = self.cfg.clone();
        let connection = self.connection.clone();
        let flag = self.flag.clone();
        let clock = self.clock.clone();
        let key = self.perform(move || connection.credential(&cfg, renew, &flag, &clock))??;
        let renewal = if key.is_some() && key != self.key {
            Renewal::Renewed
        } else {
            Renewal::Same
        };
        self.key = key;
        Ok(renewal)
    }
    fn consult(
        &mut self,
        program: &lh_core::argv::Argv,
        input: &serde_json::Value,
    ) -> Result<Ruling> {
        let variables = self.variables();
        let dir = Directory::open(self.session.journal.dir.path())?;
        let (program, input) = (program.clone(), input.clone());
        let flag = self.flag.clone();
        let clock = self.clock.clone();
        self.perform(move || {
            let ruling =
                lh_host::policy::consult(&program, &input, (&dir, &variables), &flag, &clock)?;
            Ok(Ruling {
                action: ruling.action,
                why: ruling.why,
            })
        })?
    }
    fn ask(&mut self, request: &Request, why: &str) -> Result<Option<lh_core::policy::Approval>> {
        let Some(mailbox) = (self.channels.mailbox.as_mut()).filter(|m| m.interactive()) else {
            return Ok(None);
        };
        let previous = self.progress.snapshot();
        self.progress.phase(
            self.start.run,
            lh_core::status::Phase::Approval,
            Some(request.tool_call_id()),
        );
        // The lanes pause before the question is published.
        self.lane.iter().for_each(|lane| lane.pause(true));
        let pending = mailbox.ask(request, why);
        let answer = (|| {
            let Some((_, answer)) = pending? else {
                return Ok(None);
            };
            self.block(
                |_| match answer.try_recv() {
                    Ok(answer) => Some(answer),
                    Err(std::sync::mpsc::TryRecvError::Empty) => None,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        Some(Err(Error::new(Error::CANCELLED)))
                    }
                },
                |_| unreachable!("approval needs an interactive mailbox"),
            )
            .map(Some)
        })();
        self.lane.iter().for_each(|lane| lane.pause(false));
        if let Some(previous) = previous {
            self.progress
                .phase(self.start.run, previous.phase, previous.call.as_deref());
        }
        answer
    }
    fn tool(&mut self, request: &Request, finished: Option<&str>) -> Result<Ran> {
        let started = match request {
            Request::Shell(call) => self.start_shell(call)?,
            Request::Mcp(call) => self.start_mcp(call)?,
            Request::Agent(call) => self.start_child(call, finished)?,
        };
        let pending = match started {
            Ok(pending) => pending,
            Err(why) => return Ok(Err(why)),
        };
        let completion = self.settle(&pending)?;
        self.tool_done(completion).map(Ok)
    }
    fn probe(
        &mut self,
        names: &[String],
        dispatches: &[(String, lh_core::record::Dispatch)],
    ) -> Result<lh_engine::ChildActivity> {
        let pending = self.probe_children(names, dispatches)?;
        let activity = self.settle(&pending)??;
        if let Some((_, watch)) = &mut self.child_watch {
            watch.observe(&activity);
        }
        Ok(activity)
    }
    fn drain(&mut self) -> Result<()> {
        let lane = self.lane.clone();
        let (records, warning) = self.perform(move || {
            lane.map_or_else(|| (Vec::new(), None), |lane| lane.finish_active())
        })?;
        self.warm_records(records);
        if let Some(content) = warning {
            let _ = self.report(Event::Warning { content });
        }
        if let Some(mailbox) = self.channels.mailbox.as_mut() {
            mailbox.before_idle();
        }
        Ok(())
    }
    fn metering(&mut self, usage: Option<lh_core::usage::Usage>) {
        if let Some(lane) = &self.lane {
            lane.real_usage(usage.map(|u| u.prompt_tokens));
        }
    }
    fn credential_failure(&self, error: Error) -> Error {
        let command = (self.cfg.profile.api_key_command.as_deref()).unwrap_or_default();
        super::key_failure(self.cfg, error, auth::login(command))
    }
}

impl<'scope> Turn<'_, '_, 'scope> {
    /// Waits for `poll` while servicing admission and reads: the mailbox wakes on any
    /// effect's end, and a bare turn waits for its own with `own`.
    fn block<T>(&mut self, mut poll: impl FnMut(&mut Self) -> Option<T>, own: impl Fn(&Self)) -> T {
        loop {
            lh_engine::admission::service(self);
            if let Some(mailbox) = self.channels.mailbox.as_mut() {
                mailbox.effect_observe();
            }
            if let Some(done) = poll(self) {
                return done;
            }
            match self.channels.mailbox.as_ref() {
                Some(mailbox) => mailbox.effect_wait(),
                None => own(self),
            }
        }
    }
    fn settle<T>(&mut self, pending: &super::effects::Pending<T>) -> Result<T> {
        self.block(|_| pending.poll(), |_| pending.wait())
    }
    fn perform<T: Send + 'scope>(&mut self, run: impl FnOnce() -> T + Send + 'scope) -> Result<T> {
        let pending = self.task(run)?;
        self.settle(&pending)
    }
    fn fact(&mut self) -> Result<Fact> {
        self.block(
            |turn| {
                let raw = turn.reply.as_ref().expect("running attempt");
                #[cfg(test)]
                if let Some(mailbox) = turn.channels.mailbox.as_mut() {
                    mailbox.before_post_poll(|| raw.wait_full());
                }
                raw.poll()
            },
            |turn| turn.reply.as_ref().expect("running attempt").wait(),
        )
    }
    fn send(&mut self, request: ModelRequest<'_>) -> Result<super::effects::Consumer> {
        // One parse of the endpoint's host for every backend rule (TRN16).
        let backend = backend_host(request.endpoint);
        let headers = headers(
            request.wire,
            backend.as_deref(),
            self.key.as_deref(),
            request.cache_key,
            request.affinity,
        );
        if let Some(lane) = &self.lane {
            let prepared = match &request.body.warm {
                None => Err(Error::new("disabled")),
                Some(Err(error)) => Err(error.clone()),
                Some(Ok(warm)) => crate::warming::request::prepare(
                    self.cfg,
                    self.frame(),
                    warm,
                    request.cache_key,
                    self.session.bytes(),
                ),
            };
            match prepared {
                Ok(prepared) => lane.real_request(prepared, self.connection.clone()),
                Err(error) => lane.invalidate(error.name()),
            }
        }
        self.mark();
        let chatgpt = backend.as_deref() == Some("chatgpt.com");
        let wake = self.channels.mailbox.as_ref().map(|m| m.effect_wake());
        self.effects.post(
            self.connection.clone(),
            request.endpoint,
            &request.body.bytes,
            headers,
            chatgpt,
            self.flag.clone(),
            wake,
        )
    }
    /// The newest frame, which a started session always has: where requests go, how, and what
    /// they carry.
    pub(super) fn frame(&self) -> &Frame {
        self.session
            .history
            .frame
            .as_ref()
            .expect("a session starts with a frame")
    }
}

// The synchronous URL oracle owns its thread, so other tests and effect workers
// cannot change this counter. Tests compare deltas rather than reset it.
#[cfg(test)]
std::thread_local! {
    static MEDIA_CONTENT_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The conversation's files as data URLs, each read back and checked: still there,
/// unchanged, and of a type in `taken`. `encoded` keeps them for the run.
fn urls(
    taken: &[lh_core::media::Kind],
    messages: &[Message],
    dir: &Directory,
    encoded: &mut HashMap<String, String>,
) -> Result<Urls> {
    let files = || messages.iter().flat_map(|m| &m.files);
    // What the files take in a body is summed before any is read (R09), because a
    // URL is about 4/3 of its file.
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
        #[cfg(test)]
        MEDIA_CONTENT_READS.with(|reads| reads.set(reads.get() + 1));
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

/// The replies whose thinking a request with `frame` would leave out, in the session at
/// `path`: seals that do not go, and reasoning a changed prefix drops. The target profile's
/// media policy and files are checked too, and the frame's instructions are the system
/// message, as recording it makes.
pub(crate) fn dropped(
    frame: &Frame,
    messages: &[Message],
    path: &Path,
    taken: &[Kind],
) -> Result<usize> {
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

/// What a request of `wire` to the backend at HTTPS host `backend` carries besides its
/// body: the stream it accepts, `key`, and that backend's own headers for `session` and the
/// run's routing token.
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

/// The headers a known backend wants, by its HTTPS host. OpenCode routes and caches by a
/// per-conversation ID and asks clients to send one in a header, and no other origin
/// receives that header. ChatGPT needs `session-id` as well as the Responses body cache key,
/// and takes the run's routing token back.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::{Fixture, Task};
    use crate::test_support::without_shell;
    use lh_core::json;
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

    /// A real TLS exchange for the exact ChatGPT hostname, with normal SAN verification and
    /// only a loopback CONNECT peer. No test-only host bypass.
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
                "ca_file": concat!(env!("CARGO_MANIFEST_DIR"), "/../host/src/http/testdata/chatgpt.pem"),
                "policy": {"shell": "allow"}
            })),
        );
        let mut cfg = crate::test_support::loaded(&path, None);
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
    fn states(requests: &[Captured]) -> Vec<Option<&str>> {
        requests
            .iter()
            .map(|r| header(r, "x-codex-turn-state"))
            .collect()
    }
    fn answered(state: Option<&str>) -> Vec<u8> {
        reply(200, state, &stream(None))
    }
    fn private_files(path: &Path) {
        for entry in std::fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                private_files(&path);
                continue;
            }
            let bytes = std::fs::read(&path).unwrap();
            let leaked = bytes
                .windows(PRIVATE.len())
                .any(|part| part == PRIVATE.as_bytes());
            assert!(!leaked, "routing state persisted in {}", path.display());
        }
    }
    fn ran(
        cfg: &Config,
        prompt: &str,
        path: &Path,
        host: &mut crate::execution::NativeHost,
        sink: &mut Fixture<'_>,
        flag: &Flag,
        clock: &Clock,
    ) -> Result<Outcome> {
        let task = Task::Prompt(prompt.into());
        crate::execution::run_fixture(cfg, &task, path, host, None, sink, flag, clock)
    }
    fn frame(endpoint: &str, wire: Wire) -> Frame {
        Frame {
            endpoint: endpoint.into(),
            wire,
            model: "fixture".into(),
            effort: None,
            max_tokens: None,
            instructions: "rules".into(),
            tools: Vec::new(),
            extra_body: None,
            cache_ttl: None,
        }
    }
    /// Runs direct model calls in a valid, logged turn, without running tools.
    fn in_turn<T>(
        cfg: &Config,
        path: &Path,
        inspect: impl FnOnce(&lh_engine::Engine, &mut lh_engine::Run, &mut Turn<'_, '_, '_>) -> T,
    ) -> T {
        let clock = Clock::test(None);
        let flag = Flag::new(false);
        let servers = Servers::new(clock.clone());
        let mut emit = |event: Event| {
            assert!(!serde_json::to_string(&event).unwrap().contains(PRIVATE));
            Ok(())
        };
        let mut sink = Fixture::new(&mut emit, &servers);
        let task = Task::Prompt("ask".into());
        let mut log = crate::execution::NativeHost::default();
        std::thread::scope(|scope| {
            let effects = crate::execution::effects::Effects::new(scope).unwrap();
            let mut turn = Turn::fixture(
                cfg, &task, path, &mut log, &mut sink, &flag, &clock, &effects,
            )
            .unwrap();
            let engine = lh_engine::Engine::open(
                lh_engine::settings::EngineSettings::of(cfg),
                file::sha256,
                path.as_os_str().as_bytes(),
            );
            let mut run = lh_engine::Run::default();
            let at_ms = clock.wall_ms();
            turn.log(Record::Started {
                inputs: Vec::new(),
                at_ms,
            })
            .unwrap();
            turn.record(Message::text(Role::User, "ask".into()))
                .unwrap();
            let result = inspect(&engine, &mut run, &mut turn);
            turn.log(Record::done(&Ok(Outcome::Completed), 0)).unwrap();
            result
        })
    }

    #[test]
    fn a_new_run_discards_abandoned_child_wait_errors_but_preserves_same_run_errors() {
        use lh_engine::{host::ChildWatch, input::Intent};
        use std::sync::atomic::Ordering;
        let tmp = tempdir();
        let config_path = tmp.path().join("config.json");
        let fixture =
            json!({"endpoint": "http://127.0.0.1:1/model", "model": "fixture", "allow_http": true});
        write(&config_path, config(fixture));
        let cfg = crate::test_support::loaded(&config_path, None);
        in_turn(&cfg, &tmp.path().join("session"), |_, _, turn| {
            let old = turn.watch_children(&[]).unwrap();
            turn.flag.store(true, Ordering::Release);
            // A stale boundary deterministically exercises the same deferred error
            // slot as a failed LockWatch, without a kernel fault hook.
            let boundary = |watch| Boundary::Child {
                watch,
                until: None,
                stopped: false,
            };
            let inbox = turn.next(boundary(ChildWatch::new(u64::MAX)));
            assert_eq!(inbox.intent, Intent::Stop);
            let deferred = turn.child_watch_error.as_ref().unwrap().name();
            assert_eq!(deferred, "ChildWatchChanged");
            assert!(turn.child_watch.is_some());
            turn.log(Record::done(&Err(Error::new(Error::CANCELLED)), 0))
                .unwrap();
            turn.flag.store(false, Ordering::Release);
            // Driver::serve starts an eligible forced follow-up on this same Turn,
            // and its first registration must not inherit the old failure.
            turn.begin_run(&Task::Prompt("forced follow-up".into()), None)
                .unwrap();
            assert!(turn.child_watch.is_none() && turn.child_watch_error.is_none());
            let fresh = turn.watch_children(&[]).unwrap();
            assert_ne!(fresh, old);
            assert_eq!(turn.next(boundary(old)).intent, Intent::Run);
            assert_eq!(
                turn.watch_children(&[]).unwrap_err().name(),
                "ChildWatchChanged",
                "a deferred error still belonging to this run must be reported"
            );
            let watch = turn.child_watch.as_ref().map(|(watch, _)| *watch);
            assert_eq!(watch, Some(fresh));
            turn.unwatch_children(fresh);
        });
    }

    #[test]
    fn codex_state_survives_retries_tools_and_queued_input_but_not_the_next_turn() {
        if without_shell() {
            return;
        }
        let tmp = tempdir();
        let command = "printf '%s' \"$X_CODEX_TURN_STATE$x_codex_turn_state\"";
        let calls = json!([call(0, "c1", command)]);
        let peer = CodexPeer::start(vec![
            reply(500, Some("synthetic-routing-first"), ""),
            reply(200, Some("synthetic-routing-ignored"), &stream(Some(calls))),
            answered(None),
            answered(Some("synthetic-routing-also-ignored")),
            answered(None),
        ]);
        let cfg = codex_config(tmp.path(), &peer);
        let path = tmp.path().join("session");
        let clock = Clock::test(None);
        let flag = Flag::new(false);
        let servers = Servers::new(clock.clone());
        let commands = super::super::FixtureCommands::default();
        let mut queued = false;
        let mut emit = |event: Event| {
            assert!(!serde_json::to_string(&event).unwrap().contains(PRIVATE));
            if let Event::Record(Record::Message {
                input: None,
                message,
            }) = &event
                && message.role == Role::Assistant
                && message.tool_calls.is_empty()
                && !queued
            {
                queued = true;
                commands.push("queued while running").unwrap();
            }
            Ok(())
        };
        let mut sink = Fixture {
            live: Some(crate::live::Live::new(None)),
            run: 1,
            commands: Some(&commands),
            ..Fixture::new(&mut emit, &servers)
        };
        for (run, prompt) in [(1, "first"), (2, "next turn")] {
            sink.run = run;
            let mut host = crate::execution::NativeHost::default();
            let result = ran(&cfg, prompt, &path, &mut host, &mut sink, &flag, &clock);
            assert_eq!(result.unwrap(), Outcome::Completed);
        }
        let requests = peer.finish();
        let first = Some("synthetic-routing-first");
        assert_eq!(states(&requests), [None, first, first, first, None]);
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
            answered(None),
            answered(Some("synthetic-routing-first")),
            reply(400, Some("synthetic-routing-ignored"), ""),
            answered(Some("synthetic-routing-ignored")),
            answered(None),
            answered(None),
        ]);
        let mut cfg = codex_config(tmp.path(), &peer);
        cfg.profile.compact_threshold = Some(lh_core::json::Int(1));
        in_turn(&cfg, &tmp.path().join("session"), |engine, run, turn| {
            let response = engine.call(turn, run).unwrap();
            turn.record(response.message).unwrap();
            assert!(run.affinity().is_none());
            let response = engine.call(turn, run).unwrap();
            turn.record(response.message).unwrap();
            let messages =
                |turn: &Turn<'_, '_, '_>| serde_json::to_value(&turn.session.history.messages);
            let before = messages(turn).unwrap();
            let error = engine.compact(turn, run, Some("summarize")).unwrap_err();
            assert_eq!(error.name(), "HttpStatus");
            assert!(!error.to_string().contains(PRIVATE));
            assert_eq!(messages(turn).unwrap(), before);
            engine.compact(turn, run, Some("summarize")).unwrap();
            turn.record(Message::text(Role::User, "more work".into()))
                .unwrap();
            let usage = json!({"prompt_tokens": 1, "completion_tokens": 0});
            turn.session.history.usage.last = Some(lh_core::usage::Usage::parse(&usage).unwrap());
            engine.auto_compact(turn, run, 0).unwrap();
            engine.call(turn, run).unwrap();
        });
        let first = Some("synthetic-routing-first");
        assert_eq!(
            states(&peer.finish()),
            [None, None, first, first, first, first]
        );
        private_files(tmp.path());
    }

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
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true).mode(0o600);
            options.open(tmp.path().join(name)).unwrap()
        };
        let media = png(b"synthetic");
        private(media.file()).write_all(b"synthetic").unwrap();
        let mut message = Message::text(Role::User, "look".into());
        message.files = vec![media.clone()];
        let messages = [message.clone(), message];
        let reads = || MEDIA_CONTENT_READS.with(std::cell::Cell::get);
        let mut encoded = HashMap::new();
        let initial_reads = reads();
        let first = urls(&[Kind::Png], &messages, &dir, &mut encoded).unwrap();
        assert_eq!(
            reads() - initial_reads,
            1,
            "same-SHA occurrences share one read"
        );
        // The file changed on disk mid-run, so the run sends what it checked, unread.
        private(media.file()).write_all(b"changed").unwrap();
        let cached_reads = reads();
        let mut again = urls(&[Kind::Png], &messages, &dir, &mut encoded).unwrap();
        assert_eq!(reads() - cached_reads, 0, "cached reuse reads no content");
        let mut first = first;
        assert_eq!(again.take(&media.sha256), first.take(&media.sha256));
        assert_eq!(again.take(&media.sha256), media.url(b"synthetic"));
        let fresh_reads = reads();
        let fresh = urls(&[Kind::Png], &messages, &dir, &mut HashMap::new());
        assert_eq!(fresh.err().unwrap().name(), "MediaChanged");
        assert_eq!(
            reads() - fresh_reads,
            1,
            "a fresh cache checks the file again"
        );
        // Even a small unread file before the oversized one must not be read.
        let small = png(b"small");
        private(small.file()).write_all(b"small").unwrap();
        let huge = png(b"huge");
        private(huge.file())
            .set_len(lh_core::wire::BODY_LIMIT as u64)
            .unwrap();
        let mut message = Message::text(Role::User, "look".into());
        message.files = vec![small, huge];
        let oversized_reads = reads();
        let error = urls(&[Kind::Png], &[message], &dir, &mut HashMap::new())
            .err()
            .unwrap();
        assert_eq!(error.name(), "RequestLimit");
        assert_eq!(
            reads() - oversized_reads,
            0,
            "oversized refusal reads no content"
        );
    }

    #[test]
    fn provider_diagnostic_keeps_cause_and_request_identity_without_credentials_or_payloads() {
        let tmp = tempdir();
        let body = json!({"error":{"type":"invalid_request_error", "code":"bad_model",
            "message":"synthetic-key cannot use this model", "payload":"private-payload"}})
        .to_string();
        let response = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nx-request-id: req-7\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let peer = CodexPeer::start(vec![response.into_bytes()]);
        let mut cfg = codex_config(tmp.path(), &peer);
        cfg.profile.api_key_command = Some("printf synthetic-key".into());
        cfg.file.retry_max = 0;
        let path = tmp.path().join("session");
        in_turn(&cfg, &path, |engine, run, turn| {
            let error = engine.call(turn, run).unwrap_err();
            assert!(error.diagnosed());
            assert!(!error.to_string().contains("synthetic-key"));
            let _ = turn.diagnose(error);
        });
        assert_eq!(peer.finish().len(), 1);
        let records = lh_testkit::records(&path.join(lh_host::session::LOG));
        let diagnostics: Vec<_> = records
            .iter()
            .filter(|r| r["type"] == "diagnostic")
            .collect();
        assert_eq!(diagnostics.len(), 1);
        let provider = &diagnostics[0]["provider"];
        assert_eq!(provider["status"], 400);
        assert_eq!(provider["error_type"], "invalid_request_error");
        assert_eq!(provider["code"], "bad_model");
        assert_eq!(provider["request_id"], "req-7");
        assert_eq!(provider["message"], "[redacted] cannot use this model");
        let encoded = diagnostics[0].to_string();
        assert!(!encoded.contains("private-payload"));
        assert!(!encoded.contains("synthetic-key"));
    }

    #[test]
    fn the_key_command_runs_once_per_session_until_the_provider_refuses_it() {
        let tmp = tempdir();
        let peer = CodexPeer::start(vec![answered(None), reply(401, None, ""), answered(None)]);
        let mut cfg = codex_config(tmp.path(), &peer);
        cfg.profile.api_key_command = Some(
            "n=1; [ -f r1 ] && n=2; [ -f r2 ] && n=3; : > r$n; printf synthetic-key-$n".into(),
        );
        let path = tmp.path().join("session");
        let clock = Clock::test(None);
        let flag = Flag::new(false);
        let servers = Servers::new(clock.clone());
        let mut emit = |_: Event| Ok(());
        let mut sink = Fixture {
            run: 1,
            ..Fixture::new(&mut emit, &servers)
        };
        let mut host = crate::execution::NativeHost::default();
        let mut turn = |cfg: &Config, sink: &mut Fixture<'_>| {
            ran(cfg, "ask", &path, &mut host, sink, &flag, &clock)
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
        if without_shell() {
            return;
        }
        let tmp = tempdir();
        let peer = CodexPeer::start(vec![
            reply(500, Some("synthetic-routing-old-owner"), ""),
            reply(401, Some("synthetic-routing-ignored"), ""),
            answered(Some("synthetic-routing-new-owner")),
            answered(Some("synthetic-routing-ignored")),
        ]);
        let mut cfg = codex_config(tmp.path(), &peer);
        cfg.profile.api_key_command = Some(
            "if [ -f renewed ]; then printf synthetic-owner-new; else : > renewed; printf synthetic-owner-old; fi"
                .into(),
        );
        in_turn(&cfg, &tmp.path().join("session"), |engine, run, turn| {
            engine.call(turn, run).unwrap();
            engine.call(turn, run).unwrap();
        });
        let requests = peer.finish();
        let (old, new) = (
            Some("synthetic-routing-old-owner"),
            Some("synthetic-routing-new-owner"),
        );
        assert_eq!(states(&requests), [None, old, None, new]);
        for (n, request) in requests.iter().enumerate() {
            let owner = if n < 2 { "old" } else { "new" };
            let owner = format!("Bearer synthetic-owner-{owner}");
            assert_eq!(header(request, "authorization"), Some(owner.as_str()));
            assert_eq!(request.body, requests[0].body);
        }
        private_files(tmp.path());
    }

    #[test]
    fn codex_state_from_a_broken_stream_reaches_the_retry_unchanged() {
        let tmp = tempdir();
        let created = json!({"type": "response.created", "response": {"id": "broken"}});
        let broken = lh_testkit::events(&[created]);
        let peer = CodexPeer::start(vec![
            reply(200, Some("synthetic-routing-broken-stream"), &broken),
            answered(Some("synthetic-routing-ignored")),
        ]);
        let cfg = codex_config(tmp.path(), &peer);
        in_turn(&cfg, &tmp.path().join("session"), |engine, run, turn| {
            engine.call(turn, run).unwrap();
            assert_eq!(run.affinity(), Some("synthetic-routing-broken-stream"));
        });
        let requests = peer.finish();
        assert_eq!(
            states(&requests),
            [None, Some("synthetic-routing-broken-stream")]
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
                answered(invalid),
                answered(Some("synthetic-routing-valid")),
                answered(Some("synthetic-routing-ignored")),
            ]);
            let cfg = codex_config(tmp.path(), &peer);
            in_turn(&cfg, &tmp.path().join("session"), |engine, run, turn| {
                engine.call(turn, run).unwrap();
                assert!(run.affinity().is_none());
                engine.call(turn, run).unwrap();
                engine.call(turn, run).unwrap();
                assert_eq!(run.affinity(), Some("synthetic-routing-valid"));
            });
            let valid = Some("synthetic-routing-valid");
            assert_eq!(states(&peer.finish()), [None, None, valid]);
            private_files(tmp.path());
        }
    }

    #[test]
    fn concurrent_parent_and_child_turns_never_share_routing_state() {
        let tmp = tempdir();
        let routed = |n| answered(Some(&format!("synthetic-routing-{n}")));
        let peer = CodexPeer::start((0..6).map(routed).collect());
        let cfg = codex_config(tmp.path(), &peer);
        // A real child starts below an already initialized parent, never an
        // arbitrary pre-existing directory without a conversation log.
        let parent = tmp.path().join("parent");
        in_turn(&cfg, &parent, |_, _, _| {});
        Directory::create(&parent.join("agents")).unwrap();
        let (ready, received) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let mut release = Vec::new();
            for path in [parent.clone(), parent.join("agents/child")] {
                let cfg = &cfg;
                let ready = ready.clone();
                let (resume, wait) = std::sync::mpsc::channel();
                release.push(resume);
                scope.spawn(move || {
                    in_turn(cfg, &path, |engine, run, turn| {
                        engine.call(turn, run).unwrap();
                        let first = run.affinity().unwrap().to_owned();
                        ready.send(()).unwrap();
                        wait.recv_timeout(lh_testkit::HANG).unwrap();
                        for _ in 0..2 {
                            engine.call(turn, run).unwrap();
                            assert_eq!(run.affinity(), Some(first.as_str()));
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
            let state = states.get(id).map(String::as_str);
            assert_eq!(header(request, "x-codex-turn-state"), state);
            let first = || format!("synthetic-routing-{n}");
            states.entry(id.to_owned()).or_insert_with(first);
        }
        assert_eq!(states.len(), 2);
        private_files(tmp.path());
    }

    #[test]
    fn cancellation_and_terminal_failure_leave_no_state_for_a_resumed_turn() {
        for cancel in [false, true] {
            let tmp = tempdir();
            let failed = Some("synthetic-routing-failed");
            let first = if cancel {
                answered(failed)
            } else {
                reply(400, failed, "")
            };
            let peer = CodexPeer::start(vec![first, answered(None)]);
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
            let fixture = Fixture::new(&mut emit, &servers);
            let mut sink = Fixture {
                live: Some(crate::live::Live::new(None)),
                run: 1,
                ..fixture
            };
            let mut host = crate::execution::NativeHost::default();
            let error = ran(&cfg, "ask", &path, &mut host, &mut sink, &flag, &clock).unwrap_err();
            assert_eq!(
                error.name(),
                if cancel { "Cancelled" } else { "HttpStatus" }
            );
            assert!(!error.to_string().contains(PRIVATE));
            drop((sink, host));
            in_turn(&cfg, &path, |engine, run, turn| {
                engine.call(turn, run).unwrap();
            });
            assert_eq!(states(&peer.finish()), [None, None]);
            private_files(tmp.path());
        }
    }

    #[test]
    fn a_non_chatgpt_response_cannot_seed_or_receive_codex_state() {
        let tmp = tempdir();
        let other = || answered(Some("synthetic-routing-other-host"));
        let peer = CodexPeer::start(vec![other(), other()]);
        let mut cfg = codex_config(tmp.path(), &peer);
        cfg.profile.endpoint = "https://fixture.test/responses".into();
        in_turn(&cfg, &tmp.path().join("session"), |engine, run, turn| {
            for _ in 0..2 {
                engine.call(turn, run).unwrap();
                assert!(run.affinity().is_none());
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
        let frame = frame(CODEX, Wire::OpenaiResponses);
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
            let refreshed = backend(&frame.endpoint, Some("synthetic-token"), path, None);
            assert_eq!(refreshed, headers);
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
        let s = Path::new("/s");
        let names = |endpoint: &str, key: Option<&str>| -> Vec<String> {
            let headers = backend(endpoint, key, s, None).into_iter();
            headers
                .map(|(name, value)| format!("{name}={value}"))
                .collect()
        };
        let opencode = |endpoint: &str| names(endpoint, None).len() == 1;
        assert!(opencode("https://opencode.ai/zen/go/v1/chat/completions"));
        let codex = CODEX;
        let session = format!("session-id={}", session_id(s));
        let plain = ["originator=harness", session.as_str()];
        assert_eq!(names(codex, None), plain);
        assert_eq!(names(codex, Some("opaque")), plain);
        let sticky = backend(codex, None, s, Some("synthetic-private-state"));
        let state = (
            "x-codex-turn-state".into(),
            "synthetic-private-state".into(),
        );
        assert_eq!(sticky.last().unwrap(), &state);
        let opencode_v1 = "https://opencode.ai/v1";
        let unrouted = backend(opencode_v1, None, s, None);
        assert_eq!(backend(opencode_v1, None, s, Some("private")), unrouted);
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
            assert!(backend(other, Some(&jwt), s, Some("private")).is_empty());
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
    #[test]
    fn a_body_for_a_thinking_mode_backend_carries_its_field() {
        let mut reply = Message::text(Role::Assistant, "answer".into());
        reply.reasoning = Some("half".into());
        let messages = [
            Message::text(Role::System, "rules".into()),
            Message::text(Role::User, "go".into()),
            reply,
        ];
        // A loopback peer, which every offline test sends to, keeps the
        // field its streams carry.
        for (endpoint, field, other) in [
            (
                "https://opencode.ai/zen/go/v1/chat/completions",
                "reasoning_content",
                "reasoning",
            ),
            (
                "http://127.0.0.1:1/v1/chat/completions",
                "reasoning",
                "reasoning_content",
            ),
        ] {
            let frame = frame(endpoint, Wire::ChatCompletions);
            let sent = body(&frame, &messages, &mut Urls::default(), Path::new("/s")).unwrap();
            let sent = json::value(&sent.bytes).unwrap();
            assert_eq!(sent["messages"][2][field], "half");
            assert!(sent["messages"][2].get(other).is_none());
        }
    }
}
