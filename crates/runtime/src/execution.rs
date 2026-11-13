//! Native run resources for `lh_engine::Engine::serve`: the journal and live output,
//! the provider connection, and the native tools and children. The engine owns model
//! progression, policy, input delivery and follow-up decisions; this adapter keeps no
//! second execution loop.
mod agents;
mod channels;
mod child_wait;
pub(crate) use channels::Channels;
#[cfg(test)]
mod fixture;
#[cfg(test)]
pub(crate) use fixture::{Fixture, run_fixture};
mod effects;
mod host;
pub(crate) mod model;
mod preflight;
mod tools;

use crate::{
    children::ChildStart,
    projection::note,
    registry::{Parent, Registry},
};
pub(crate) use host::{Connection, NativeHost, Ownership};
use lh_host::auth::{api_key, key_failure};

use crate::live::Live;
use lh_config::settings::frame;
use lh_core::{
    argv::Argv,
    error::{Error, Fact, Result},
    live::{Chunk, Kind, Phase},
    trace::Origin,
};
use lh_host::{
    cancel::{self, Flag},
    clock::Clock,
    config::Config,
    error::PathLabel,
    file,
    mcp::Servers,
};

#[cfg(test)]
use lh_core::{conversation::Message, record::Settings};
use lh_core::{record::Header, record::Outcome, record::Record};
use lh_engine::tools::{AgentCall, McpCall};
pub(crate) use lh_host::inference::headers;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

/// What a turn reports and what a run does: the portable core's own, re-exported so the
/// worker, `--json` and both front ends read one vocabulary.
pub(crate) use lh_core::event::{Event, Task};

/// What a view shows while a session's log is faulted, and what the warning that faulted
/// it begins with.
#[cfg(test)]
pub(crate) const LOG_FAILED: &str = lh_core::authority::LOG_FAILED;

/// A follow-up carries its run, the log length its user saw, and its cancel flag.
pub(crate) type Rebind = (u64, Option<u64>, Arc<Flag>);
/// A direct caller lends its flag; the authority lends each new run its own.
#[derive(Clone)]
enum ActiveFlag<'a> {
    Borrowed(&'a Flag),
    Owned(Arc<Flag>),
}
impl std::ops::Deref for ActiveFlag<'_> {
    type Target = Flag;
    fn deref(&self) -> &Flag {
        match self {
            Self::Borrowed(flag) => flag,
            Self::Owned(flag) => flag,
        }
    }
}
/// Uncommitted arrivals for direct native adapter fixtures. Draining this never accepts
/// work; the actual journal transaction does.
#[cfg(test)]
pub(crate) struct FixtureCommands {
    commands: std::sync::Mutex<std::collections::VecDeque<lh_engine::admission::Command>>,
    signal: Arc<crate::owner::Signal>,
}
#[cfg(test)]
impl Default for FixtureCommands {
    fn default() -> Self {
        Self {
            commands: Default::default(),
            signal: crate::owner::Signal::new(None),
        }
    }
}
#[cfg(test)]
impl FixtureCommands {
    fn push(&self, text: &str) -> Result<()> {
        let mut commands = self.commands.lock().unwrap();
        assert!(commands.len() < lh_core::input::PENDING_LIMIT);
        commands.push_back(lh_engine::admission::Command {
            route: 0,
            key: lh_host::client::admission_key()?,
            text: text.into(),
            origin: lh_core::record::InputOrigin::View,
            at_ms: 0,
        });
        drop(commands);
        self.signal.bump();
        Ok(())
    }
    fn drain(&self) -> Vec<lh_engine::admission::Command> {
        self.commands.lock().unwrap().drain(..).collect()
    }
    fn pending(&self) -> bool {
        !self.commands.lock().unwrap().is_empty()
    }
}

/// Immutable admission metadata. The native adapter owns completion and live publication,
/// and neither returns through the caller's event callback.
#[derive(Clone, Default)]
pub(crate) struct RunStart {
    pub(crate) input: Option<lh_engine::input::Id>,
    pub(crate) origin: Option<Origin>,
    pub(crate) registry: Option<Arc<Registry>>,
    pub(crate) parent: Option<Parent>,
    /// Where the run reports what its views follow and the log does not hold.
    pub(crate) live: Option<Live>,
    pub(crate) progress: Option<Arc<crate::progress::Progress>>,
    pub(crate) run: u64,
    pub(crate) seen: Option<u64>,
}
pub(crate) struct Ended {
    pub(crate) result: Result<Outcome>,
    pub(crate) faulted: bool,
    #[cfg(test)]
    pub(crate) done_at: Option<u64>,
}
/// Lends native resources to the resident engine and returns explicit completion facts.
/// The engine is restored only after the borrowing adapter is dropped.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run(
    cfg: &Config,
    task: &Task,
    path: &Path,
    host: &mut NativeHost,
    name: Option<&str>,
    channels: &mut Channels<'_, '_>,
    mut start: RunStart,
    flag: &Flag,
    clock: &Clock,
) -> Ended {
    let progress = start
        .progress
        .get_or_insert_with(|| {
            let progress = Arc::new(crate::progress::Progress::new(
                clock.clone(),
                start.live.clone(),
            ));
            progress.begin(start.run);
            progress
        })
        .clone();
    let mut faulted = false;
    let mut done_at = None;
    let result = (|| {
        if matches!(task, Task::Prompt(_)) && start.input.is_none() {
            start.input = Some(lh_host::client::admission_key()?);
        }
        std::thread::scope(|scope| {
            let effects = effects::Effects::new(scope)?;
            let settings = lh_engine::settings::EngineSettings::of(cfg);
            let mut engine = match host.engine.take() {
                Some(mut engine) => {
                    engine.configure(settings);
                    engine
                }
                None => lh_engine::Engine::open(
                    settings,
                    file::sha256,
                    path.as_os_str().as_encoded_bytes(),
                ),
            };
            let served = {
                match Turn::open(
                    cfg,
                    task,
                    path,
                    host,
                    channels.reborrow(),
                    &start,
                    flag,
                    clock,
                    &effects,
                ) {
                    Ok(mut turn) => {
                        turn.name = name.map(str::to_owned);
                        let initial = match task {
                            Task::Prompt(text) => Some(lh_engine::input::Accepted {
                                id: turn.start.input.clone().unwrap_or_default(),
                                text: text.clone(),
                            }),
                            Task::Compact(_) => None,
                        };
                        let result = engine.serve(&mut turn, task.clone(), initial);
                        Ok((result, turn.faulted, turn.done_at))
                    }
                    Err(error) => Err(error),
                }
            };
            let result = match served {
                Ok((result, failed, end)) => {
                    faulted = failed;
                    done_at = end;
                    result
                }
                Err(error) => {
                    if let Some(lane) = host.lane(cfg) {
                        for failure in lane.join_active() {
                            let mut writer = host.writer(path, flag);
                            let root = channels
                                .sessions
                                .and_then(Path::parent)
                                .or_else(|| path.parent())
                                .unwrap_or(path);
                            crate::diagnostics::report(
                                writer.as_mut().map_err(|error| error.clone()),
                                root,
                                start.live.as_ref(),
                                failure,
                                clock,
                                &mut |event, _| (channels.emit)(event),
                            );
                        }
                    }
                    faulted = host.release();
                    let result = Err(error);
                    let mut done = Record::done(&result, 0);
                    stamp(&mut done, progress.finish(start.run));
                    let _ = (channels.emit)(Event::Record(done));
                    host.engine = Some(engine);
                    return result;
                }
            };
            if faulted {
                host.journal = None;
            } else {
                host.release();
            }
            host.engine = Some(engine);
            result
        })
    })();
    let result = result.map_err(|error| {
        if error.diagnosed() {
            return error;
        }
        let root = channels
            .sessions
            .and_then(Path::parent)
            .or_else(|| path.parent())
            .unwrap_or(path);
        crate::diagnostics::report(
            Err(Error::new("DiagnosticNoWriter")),
            root,
            start.live.as_ref(),
            error,
            clock,
            &mut |_, _| Ok(()),
        )
    });
    let _ = done_at;
    Ended {
        result,
        faulted,
        #[cfg(test)]
        done_at,
    }
}

/// The shell a new session starts with: the one its client chose, since only the client
/// runs the profile's `shell` command, where the user is.
fn new_shell(cfg: &Config) -> Result<lh_core::argv::Argv> {
    cfg.shell
        .clone()
        .ok_or_else(|| Error::new("ShellMissing").field("shell"))
}
fn stamp(done: &mut Record, timing: lh_core::status::Timing) {
    if let Record::Done {
        timing: recorded, ..
    } = done
    {
        *recorded = timing;
    }
}

/// This build's own version and revision, which its build script knows.
fn build() -> lh_core::trace::Build {
    lh_core::trace::Build {
        version: env!("CARGO_PKG_VERSION").into(),
        revision: option_env!("LH_BUILD_REVISION").map(str::to_owned),
        dirty: option_env!("LH_BUILD_DIRTY").map(|value| value == "true"),
    }
}

/// Records the settings `cfg` and `name` make where they differ from the newest one; a
/// session keeps its name unless it is given one.
fn settle(
    session: &mut lh_host::session::Writer<'_>,
    cfg: &Config,
    name: Option<&str>,
) -> Result<()> {
    let settings = crate::settings::continued(session.history, cfg, name);
    let logged = session.history.settings.as_ref();
    if logged != Some(&settings) {
        session.append(Record::Settings(settings))?;
    }
    Ok(())
}

struct Turn<'a, 'b: 'scope, 'scope> {
    effects: &'a effects::Effects<'scope>,
    reply: Option<effects::Consumer>,
    operation: u64,
    child_watch: Option<(lh_engine::host::ChildWatch, child_wait::WaitSet)>,
    child_watch_error: Option<Error>,
    progress: Arc<crate::progress::Progress>,
    cfg: &'a Config,
    connection: Arc<Connection>,
    clock: Clock,
    session: lh_host::session::Writer<'a>,
    path: PathBuf,
    /// The shell the session's commands run through, frozen from the loaded session's
    /// settings record, else from its header.
    shell: Argv,
    /// The key requests carry, which is fetched once the cheap refusals have passed.
    key: Option<String>,
    name: Option<String>,
    agents: agents::Agents,
    #[cfg(test)]
    selected: Vec<u64>,
    /// The frozen policy-batch fence, whose admissions and results may sync later bytes.
    decision_end: Option<u64>,
    lane: Option<Arc<crate::warming::Lane>>,
    /// The data URLs of the conversation's files, by SHA-256: each one is read and
    /// encoded once per run.
    media: std::collections::HashMap<String, String>,
    channels: Channels<'a, 'b>,
    /// The current run's identity: the first run's, then each follow-up's.
    start: RunStart,
    faulted: bool,
    done_at: Option<u64>,
    live: Option<Live>,
    flag: ActiveFlag<'scope>,
}
impl Drop for Turn<'_, '_, '_> {
    fn drop(&mut self) {
        // Tasks cancel before fields, Agents included, drop or the effect scope
        // joins, and Consumer's own drop separately abandons and wakes raw I/O.
        let _cancel = effects::CancelOnUnwind(&self.flag);
        if std::thread::panicking()
            && let Some(mailbox) = self.channels.mailbox.as_ref()
        {
            mailbox.cancel_effects();
        }
    }
}
impl<'a, 'b: 'scope, 'scope> Turn<'a, 'b, 'scope> {
    #[allow(clippy::too_many_arguments)]
    fn open(
        cfg: &'a Config,
        task: &Task,
        path: &Path,
        host: &'a mut NativeHost,
        mut channels: Channels<'a, 'b>,
        start: &RunStart,
        flag: &'scope Flag,
        clock: &Clock,
        effects: &'a effects::Effects<'scope>,
    ) -> Result<Self> {
        let path = file::absolute(path)?;
        let host::Lent {
            journal: log,
            history,
            connection,
            lane,
        } = host.lend(cfg, clock)?;
        cancel::check(flag)?;
        let mut seen = start.seen;
        // A session this turn would start has no refusal to wait for, because its key comes
        // first: a failing command leaves no session behind.
        let starts = matches!(task, Task::Prompt(_)) && seen.unwrap_or(0) == 0;
        let mut key = None;
        if starts && log.is_none() && !path.exists() {
            let (credential, advanced) = preflight::credential(
                cfg,
                &path,
                log,
                history,
                channels.mailbox.as_deref_mut(),
                connection.clone(),
                flag,
                clock,
                effects,
            )?;
            key = credential;
            // Only this resident writer advanced an otherwise absent session, and an external
            // creation still fails the original seen guard.
            if let Some(end) = advanced {
                seen = Some(end);
            }
        }
        let (mut session, created) = match host::load(log, history, &path, starts, flag) {
            Err(error) if error.name() == Error::FILE_NOT_FOUND => {
                return Err(Error::new(match task {
                    Task::Prompt(_) => "SessionChanged",
                    Task::Compact(_) => "NothingToCompact",
                }));
            }
            loaded => loaded?,
        };
        if let Some(mailbox) = channels.mailbox.as_ref() {
            mailbox.loaded(session.history, session.bytes());
        }
        // Reconciliation precedes the stale view and log guards. A pending idle retry is
        // explicitly refused rather than started again, and consumed or acked keys keep the
        // ledger's StaleInput refusal. Neither path inserts a second input.
        let origin = start
            .origin
            .clone()
            .map_or(lh_core::record::InputOrigin::View, |dispatch| {
                lh_core::record::InputOrigin::Parent { dispatch }
            });
        if let (Some(key), Task::Prompt(text)) = (&start.input, task)
            && lh_core::input::valid_client(&key.client)
            && session
                .history
                .inputs
                .retry(&key.client, key.id, text, &origin)?
                .is_some()
        {
            return Err(Error::new("InputPending"));
        }
        if seen.is_some_and(|seen| seen != session.bytes()) {
            return Err(Error::new("SessionChanged"));
        }
        // Only a turn that goes on to send warns, because a refusal names itself.
        if cfg.file.allow_http {
            (channels.emit)(Event::Warning {
                content: "Plaintext HTTP explicitly enabled".into(),
            })?;
        }
        // A session never ends up without its header, not even through a cancel.
        if created {
            let header = Header {
                shell: new_shell(cfg)?,
                created_ms: clock.wall_ms(),
            };
            session.start(header, frame(cfg, &[]))?;
        } else if session.history.frame.is_none() {
            // The turn was cut short before its frame, so nothing else can follow the header.
            session.frame(frame(cfg, &[]))?;
        }
        let shell = (session.history.shell().cloned()).expect("a started session has a header");
        // The key comes after every refusal that needs none (TRN08) and before the input is
        // accepted, so a refused key leaves a scripted caller its prompt. It comes from the host
        // while the host has one for this profile; a changed endpoint needs none, because
        // `start_task` refuses it.
        let sent = session.history.frame.as_ref().map(|frame| &frame.endpoint);
        if key.is_none() && sent == Some(&cfg.profile.endpoint) {
            key = connection.credential(cfg, false, flag, clock)?;
        }
        cancel::check(flag)?;
        Ok(Turn {
            effects,
            reply: None,
            operation: 0,
            progress: start.progress.clone().unwrap_or_else(|| {
                let progress = Arc::new(crate::progress::Progress::new(
                    clock.clone(),
                    start.live.clone(),
                ));
                progress.begin(start.run);
                progress
            }),
            child_watch: None,
            child_watch_error: None,
            cfg,
            connection,
            clock: clock.clone(),
            session,
            path: path.clone(),
            shell,
            key,
            name: None,
            agents: agents::Agents::default(),
            #[cfg(test)]
            selected: Vec::new(),
            decision_end: None,
            lane,
            media: Default::default(),
            channels,
            start: start.clone(),
            faulted: false,
            done_at: None,
            live: None,
            flag: ActiveFlag::Borrowed(flag),
        })
    }
}
impl Turn<'_, '_, '_> {
    fn report(&mut self, event: Event) -> Result<()> {
        self.progress.observe(
            self.start.run,
            &event,
            lh_engine::model::attempt_limit(self.cfg.file.retry_budget_s),
        );
        channels::report(self.live.as_ref(), self.channels.emit, event)
    }
    fn start_task(&mut self, name: Option<&str>, task: &Task) -> Result<()> {
        if self.session.history.torn {
            self.report(Event::Warning {
                content: "the log ended in a line cut short; it is dropped, \
                          and the log as it was kept as damaged-N.jsonl"
                    .into(),
            })?;
        }
        // The frame changes only when the user applies it, so an unchanged frame needs no
        // advisory projection, though sending still validates media.
        if self.frame() != &frame(self.cfg, &self.session.history.messages)
            && let Some(note) = note(
                self.cfg,
                self.session.history,
                self.session.journal.dir.path(),
            )
        {
            // Shared scripted turns also have a queue but remain noninteractive, so advice follows
            // the actual approver mode.
            let apply = if self
                .channels
                .mailbox
                .as_ref()
                .is_some_and(|mailbox| mailbox.interactive())
            {
                "/profile"
            } else {
                "--profile"
            };
            let content = format!(
                "config changed: `{apply} {}` applies it ({note})",
                self.cfg.name
            );
            self.report(Event::Warning { content })?;
        }
        // Requests go to the frame's endpoint with the profile's key, which belongs to the
        // profile's endpoint: until the user applies a changed one, nothing is sent or written.
        if self.frame().endpoint != self.cfg.profile.endpoint {
            let error = Error::new("EndpointChanged").field("endpoint");
            return Err(error.path(&self.cfg.path));
        }
        let start = self.session.bytes();
        settle(&mut self.session, self.cfg, name)?;
        if self.session.bytes() > start {
            let settings = self.session.history.settings.clone().unwrap();
            self.emit(Event::Record(Record::Settings(settings)))?;
        }
        let at_ms = self.clock.wall_ms();
        let initial = self
            .start
            .input
            .as_ref()
            .and_then(|key| {
                self.channels
                    .mailbox
                    .as_mut()
                    .and_then(|mailbox| mailbox.initial(key))
            })
            .or_else(|| match (task, self.start.input.as_ref()) {
                (Task::Prompt(text), Some(key))
                    if !self
                        .session
                        .history
                        .inputs
                        .pending()
                        .any(|p| p.client == key.client && p.id == key.id) =>
                {
                    Some(lh_engine::admission::Command {
                        route: 0,
                        key: key.clone(),
                        text: text.clone(),
                        at_ms,
                        origin: self
                            .start
                            .origin
                            .clone()
                            .map_or(lh_core::record::InputOrigin::View, |dispatch| {
                                lh_core::record::InputOrigin::Parent { dispatch }
                            }),
                    })
                }
                _ => None,
            });
        let mut fenced = Vec::new();
        if let Some(command) = &initial {
            fenced.push(lh_engine::admission::accept(self, command, true)?);
        } else if let Some(key) = &self.start.input {
            // Follow-ups retain the original durable identity, and a Started fence is sticky, so an
            // already-fenced input is never fenced again.
            fenced.extend(
                self.session
                    .history
                    .inputs
                    .pending()
                    .filter(|p| p.client == key.client && p.id == key.id && !p.fenced)
                    .map(|p| p.input),
            );
        }
        let started = self.log(Record::Started {
            inputs: fenced.clone(),
            at_ms,
        });
        started?;
        if let Some(command) = &initial {
            lh_engine::host::Host::receipt(self, command.route, Ok(fenced[0]), true);
        }
        if let Some(mailbox) = self.channels.mailbox.as_ref() {
            mailbox.fenced(&fenced);
        }
        // The turn began under the session lock, so it is followed from here.
        self.live = self.start.live.clone();
        if let Some(live) = &self.live {
            live.begin(self.start.run, self.session.bytes());
            self.progress.publish();
        }
        if self.cfg.file.tracing {
            let cost = self.cfg.profile.rates(&self.frame().model);
            let trace =
                lh_host::session::trace::turn(self.cfg, build(), cost, self.start.origin.clone());
            self.log(Record::Trace(trace))?;
        }
        Ok(())
    }
    #[cfg(test)]
    fn record(&mut self, message: Message) -> Result<()> {
        self.log(Record::Message {
            input: None,
            message,
        })
    }
    fn diagnose(&mut self, error: Error) -> Error {
        let root = self
            .channels
            .sessions
            .and_then(Path::parent)
            .or_else(|| self.path.parent())
            .unwrap_or(&self.path);
        let error = crate::diagnostics::report(
            Ok(&mut self.session),
            root,
            self.live.as_ref(),
            error,
            &self.clock,
            &mut |event, _| (self.channels.emit)(event),
        );
        if self.session.journal.failed {
            self.faulted = true;
            if let Some(mailbox) = self.channels.mailbox.as_ref() {
                mailbox.log_failed();
            }
        }
        error
    }

    fn log(&mut self, record: Record) -> Result<()> {
        self.write(record.clone())?;
        self.emit(Event::Record(record))
    }
    /// Appends the record to the session, refresh billing first; a user message ends the warm
    /// prefix. A failed write faults the log.
    fn write(&mut self, record: Record) -> Result<()> {
        if let Some(lane) = self.lane.clone() {
            self.warm_records(lane.billing(&record));
        }
        self.session.append(record).inspect_err(|error| {
            // A failed write or sync faults the log, which then says so with why.
            if self.session.journal.failed {
                self.fault(error);
            }
        })
    }
    /// Appends refresh billing. A refresh never changes the turn: a record the log cannot take
    /// faults it, and the rest of the batch is dropped rather than kept to be written again.
    fn warm_records(&mut self, records: Vec<crate::record::Warm>) {
        for warm in records {
            let record = Record::Warm(warm);
            if let Err(error) = self.session.append(record.clone()) {
                self.fault(&error);
                break;
            }
            // Published or not, the record is in the log that a view reads.
            let _ = self.emit(Event::Record(record));
        }
    }
    /// Faults the log after `error`: it takes no more records until the session is reopened,
    /// and the user is told once.
    fn fault(&mut self, error: &Error) {
        self.session.journal.failed = true;
        if let Some(mailbox) = self.channels.mailbox.as_ref() {
            mailbox.log_failed();
        }
        if !std::mem::replace(&mut self.faulted, true) {
            let _ = self.diagnose(error.clone());
        }
    }
    fn emit(&mut self, event: Event) -> Result<()> {
        self.mark();
        self.report(event)
    }
    /// Sets the log length every live line from here carries. A turn calls it after the records
    /// it appends and before an attempt streams.
    fn mark(&mut self) {
        let at = self.session.bytes();
        if let Some(lane) = &self.lane {
            lane.boundary(at);
        }
        if let Some(end) = self.channels.end {
            end.store(at, std::sync::atomic::Ordering::Release);
        }
        if let Some(live) = &self.live {
            live.mark(at);
        }
    }
    /// `error`, noting the files if the provider refused the request, if the request outgrew
    /// lh's limit, or if a stored file is gone or changed: removing them may fix it.
    fn files(&self, error: Error) -> Error {
        let refused = match error.name() {
            "HttpStatus" => (error.facts().iter()).any(|f| matches!(f, Fact::Status(400 | 413))),
            name => matches!(
                name,
                "MissingMedia" | "MediaChanged" | "UnsupportedMedia" | "JsonLimit" | "RequestLimit"
            ),
        };
        let messages = &self.session.history.messages;
        match refused && messages.iter().any(|m| !m.files.is_empty()) {
            true => error.with(Fact::Files(self.path.to_owned())),
            false => error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::Failure;
    use crate::test_support::without_shell;
    use lh_core::conversation::Role;
    use lh_host::executor::Variables;
    use lh_testkit::{Peer, chat, config, response, tempdir, write};
    use serde_json::json;
    use std::sync::atomic::Ordering;

    fn configured(path: &Path, fields: serde_json::Value) -> Config {
        write(path, config(fields));
        crate::test_support::loaded(path, None)
    }
    fn fixture(path: &Path) -> Config {
        configured(
            path,
            json!({"endpoint": "http://127.0.0.1:1/model", "model": "fixture"}),
        )
    }
    fn served(root: &Path, peer: &Peer) -> Config {
        let endpoint = format!("{}/model", peer.url);
        let fields = json!({"endpoint": endpoint, "model": "fixture", "allow_http": true});
        configured(&root.join("config.json"), fields)
    }
    fn ran(
        cfg: &Config,
        prompt: &str,
        path: &Path,
        sink: &mut Fixture<'_>,
        flag: &Flag,
        clock: &Clock,
    ) -> Result<Outcome> {
        let (task, mut host) = (Task::Prompt(prompt.into()), NativeHost::default());
        run_fixture(cfg, &task, path, &mut host, None, sink, flag, clock)
    }
    fn messages(turn: &Turn<'_, '_, '_>) -> serde_json::Value {
        serde_json::to_value(&turn.session.history.messages).unwrap()
    }
    fn compaction_error(cfg: &Config, turn: &mut Turn<'_, '_, '_>) -> Error {
        let settings = lh_engine::settings::EngineSettings::of(cfg);
        let engine = lh_engine::Engine::open(settings, file::sha256, b"fixture");
        let mut run = lh_engine::Run::default();
        engine
            .compact(turn, &mut run, Some("summarize"))
            .unwrap_err()
    }

    fn followed(tmp: &std::path::Path, body: Vec<u8>) -> (Peer, Config, Clock) {
        let peer = Peer::start(vec![body]);
        let cfg = served(tmp, &peer);
        (peer, cfg, Clock::test(None))
    }

    #[test]
    fn a_live_line_reports_the_event_it_was_written_from() {
        let live = Live::new(None);
        let clock = Clock::test(None);
        let servers = Servers::new(clock.clone());
        let mut emit = |_: Event| Ok(());
        let events = vec![
            Event::Requested,
            Event::Generating,
            // A drop cuts the text before it, so it comes first here.
            Event::Dropped,
            Event::Text {
                content: "reply".into(),
            },
            Event::Reasoning {
                content: "thought".into(),
                elapsed_ms: 12,
            },
            Event::Compacting,
            Event::Compacted {
                failure: Failure::default(),
            },
        ];
        {
            let mut sink = Fixture {
                live: Some(live.clone()),
                ..Fixture::new(&mut emit, &servers)
            };
            for event in &events {
                sink.report(event.clone()).unwrap();
            }
            // A warning may echo provider words, which no file may hold.
            let content = "provider: kept in memory".into();
            sink.report(Event::Warning { content }).unwrap();
        }
        let lines = live.lines();
        assert_eq!(lines.len(), events.len(), "a silent event writes no line");
        // The `--json` line a reader writes from the lines is the line the daemon published, byte
        // for byte: the inverse drops nothing a reader needs and invents nothing the log never
        // held. `Kind::Compacted` is why a line cannot be a state alone: it carries the numbers.
        let line = |event: &Event| {
            let mut bytes = serde_json::to_vec(event).unwrap();
            bytes.push(b'\n');
            bytes
        };
        let mut from_file = Vec::new();
        for (live, event) in lines.into_iter().zip(&events) {
            let read = live.kind.event();
            let same = "a live line re-serialises to the event it was written from";
            assert_eq!(line(&read), line(event), "{same}");
            from_file.extend(line(&read));
        }
        let published: Vec<u8> = events.iter().flat_map(line).collect();
        assert_eq!(
            from_file, published,
            "the whole stream a reader takes from the lines is the whole stream that was published"
        );
    }

    #[test]
    fn a_finish_that_contradicts_the_calls_makes_one_attempt() {
        let tmp = tempdir();
        let delta = json!({"tool_calls": [lh_testkit::call(0, "c1", "pwd")]});
        let body = lh_testkit::events(&[
            json!({"choices": [{"index": 0, "delta": delta, "finish_reason": "stop"}]}),
        ]) + "data: [DONE]\n\n";
        let peer = Peer::start(vec![response(&body), response(&body)]);
        let mut cfg = served(tmp.path(), &peer);
        cfg.file.retry_budget_s = 3;
        let clock = Clock::test(None);
        let servers = Servers::new(clock.clone());
        let mut emit = |_: Event| Ok(());
        let mut sink = Fixture {
            run: 1,
            ..Fixture::new(&mut emit, &servers)
        };
        let session = tmp.path().join("session");
        let error = ran(&cfg, "ask", &session, &mut sink, &Flag::new(false), &clock).unwrap_err();
        assert_eq!(error.name(), "InconsistentFinish");
        assert_eq!(peer.stop().len(), 1);
    }

    #[test]
    fn a_running_turn_writes_the_lines_a_reader_joins_on() {
        let tmp = tempdir();
        let (_peer, cfg, clock) = followed(tmp.path(), response(&chat(None)));
        let servers = Servers::new(clock.clone());
        let flag = Flag::new(false);
        let mut emit = |_: Event| Ok(());
        let path = tmp.path().join("session");
        let live = Live::new(None);
        let fixture = Fixture::new(&mut emit, &servers);
        let mut sink = Fixture {
            live: Some(live.clone()),
            run: 1,
            ..fixture
        };
        let result = ran(&cfg, "ask", &path, &mut sink, &flag, &clock);
        assert_eq!(result.unwrap(), Outcome::Completed);
        let lines = live.lines();
        assert!((lines.windows(2)).all(|pair| pair[0].at <= pair[1].at));
        let states: Vec<_> = (lines.iter())
            .filter_map(|line| match line.kind {
                Kind::State { name } => Some(name),
                _ => None,
            })
            .collect();
        assert_eq!(states.first(), Some(&Phase::Requested));
        assert!(states.contains(&Phase::Generating));
        let text: String = (lines.iter())
            .filter_map(|line| match &line.kind {
                Kind::Delta { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "finished");
        let log = std::fs::metadata(path.join("conversation.jsonl")).unwrap();
        assert!(lines.iter().all(|line| line.at <= log.len()));
    }

    #[test]
    fn a_turn_that_keeps_nothing_leaves_no_live_lines_and_no_text() {
        let tmp = tempdir();
        // Text arrives and then the stream ends without a finish, so the reply fails
        // for good and the log keeps none of it.
        let delta = json!({"index": 0, "delta": {"content": "never kept"}, "finish_reason": null});
        let body = response(&lh_testkit::events(&[json!({"choices": [delta]})]));
        let (_peer, cfg, clock) = followed(tmp.path(), body);
        let servers = Servers::new(clock.clone());
        let flag = Flag::new(false);
        let mut emit = |_: Event| Ok(());
        let path = tmp.path().join("session");
        let live = Live::new(None);
        let fixture = Fixture::new(&mut emit, &servers);
        let mut sink = Fixture {
            live: Some(live.clone()),
            run: 1,
            ..fixture
        };
        let result = ran(&cfg, "ask", &path, &mut sink, &flag, &clock);
        assert!(result.is_err());
        // The turn began, so its failure is in the log; once the turn ends, no view
        // joins a reply the turn did not keep.
        let log = std::fs::read(path.join(lh_host::session::LOG)).unwrap();
        assert!(String::from_utf8_lossy(&log).contains("\"type\":\"done\""));
        let lines = live.lines().len() as u64;
        assert!(lines > 0 && live.line(1, 0, lines).is_none());
    }

    /// One reply whose session fails the next `kind` sync, with a refresh billed as the reply
    /// ends: it gives the result, whether the turn faulted the log, its warnings, and the log
    /// length it reported.
    fn planted(
        tmp: &std::path::Path,
        kind: &'static str,
    ) -> (Result<Outcome>, bool, Vec<String>, u64) {
        let (_peer, cfg, clock) = followed(tmp, response(&chat(None)));
        let path = tmp.join("session");
        let servers = Servers::new(clock.clone());
        let lane = crate::warming::Lane::new(clock.clone(), Arc::new(|| {}));
        match kind {
            "panic" => lane.panicking(),
            kind => lh_host::session::fault::plant(&path, kind),
        }
        let bill = lane.clone();
        let warm = crate::record::Warm {
            at_ms: clock.wall_ms(),
            phase: lh_core::warming::Phase::Streaming,
            source: 0,
            exchange: crate::record::Attempt {
                attempt: 1,
                http_status: 200,
                body_sha256: "0123456789abcdef".into(),
                ..Default::default()
            },
        };
        let flag = Flag::new(false);
        let mut warnings = Vec::new();
        let mut emit = |event: Event| {
            match event {
                // The reply is the last record before the turn finishes.
                Event::Record(Record::Message {
                    input: None,
                    message,
                }) if message.role == Role::Assistant => {
                    bill.pend(vec![warm.clone()]);
                }
                Event::Warning { content }
                    if content.starts_with(LOG_FAILED) || content.starts_with("cache warming") =>
                {
                    warnings.push(content);
                }
                _ => {}
            }
            Ok(())
        };
        let mut sink = Fixture {
            run: 1,
            seen: Some(0),
            ..Fixture::new(&mut emit, &servers)
        };
        let (task, mut host) = (
            Task::Prompt("ask".into()),
            NativeHost::new(lane, Arc::default()),
        );
        let result = run_fixture(
            &cfg, &task, &path, &mut host, None, &mut sink, &flag, &clock,
        );
        let (faulted, seen) = (sink.faulted, sink.done_at.unwrap_or(0));
        drop(sink);
        (result, faulted, warnings, seen)
    }

    #[test]
    fn a_done_the_log_cannot_keep_faults_it_once_and_reports_no_end() {
        let tmp = tempdir();
        let (result, faulted, warnings, seen) = planted(tmp.path(), "done");
        assert_eq!(result.unwrap(), Outcome::Completed);
        assert!(faulted, "the owner starts nothing after this turn");
        assert!(warnings.is_empty());
        let evidence = std::fs::read_to_string(tmp.path().join("diagnostics.jsonl")).unwrap();
        assert!(evidence.contains("IoError"), "{evidence}");
        assert_eq!(seen, 0, "an unsynced Done is no completion boundary");
    }

    #[test]
    fn a_panicking_refresh_warns_and_the_turn_still_completes() {
        let tmp = tempdir();
        let (result, faulted, warnings, _) = planted(tmp.path(), "panic");
        assert_eq!(result.unwrap(), Outcome::Completed);
        assert!(!faulted);
        assert!(warnings.is_empty());
        let log = std::fs::read_to_string(tmp.path().join("session").join(lh_host::session::LOG))
            .unwrap();
        assert!(log.contains("\"type\":\"diagnostic\""), "{log}");
        assert_eq!(log.matches("WarmingWorkerFailed").count(), 2, "{log}");
    }

    #[test]
    fn a_refresh_the_log_cannot_keep_faults_it_and_the_turn_still_completes() {
        let tmp = tempdir();
        let (result, faulted, warnings, seen) = planted(tmp.path(), "warm");
        assert_eq!(result.unwrap(), Outcome::Completed);
        assert!(faulted);
        assert!(warnings.is_empty());
        let evidence = std::fs::read_to_string(tmp.path().join("diagnostics.jsonl")).unwrap();
        assert!(evidence.contains("IoError"), "{evidence}");
        assert_eq!(seen, 0);
        // Nothing follows the faulted refresh, not even the Done.
        let session = tmp.path().join("session");
        assert!(
            lh_host::session::history(&session, &Flag::new(false))
                .unwrap()
                .open
        );
    }

    #[test]
    fn a_decision_the_log_cannot_keep_runs_no_call() {
        let tmp = tempdir();
        let counter = tmp.path().join("counter");
        let command = format!("printf x > {}", counter.display());
        let call = lh_testkit::call(0, "c1", &command);
        let peer = Peer::start(vec![response(&chat(Some(json!([call]))))]);
        let cfg = configured(
            &tmp.path().join("config.json"),
            json!({"endpoint": format!("{}/model", peer.url), "model": "fixture",
            "allow_http": true, "policy": {"shell": "allow"}}),
        );
        let clock = Clock::test(None);
        let session = tmp.path().join("session");
        lh_host::session::fault::plant(&session, "policy");
        let servers = Servers::new(clock.clone());
        let mut warnings = Vec::new();
        let mut emit = |event: Event| {
            if let Event::Warning { content } = event
                && content.starts_with(LOG_FAILED)
            {
                warnings.push(content);
            }
            Ok(())
        };
        let mut sink = Fixture {
            run: 1,
            ..Fixture::new(&mut emit, &servers)
        };
        let result = ran(&cfg, "ask", &session, &mut sink, &Flag::new(false), &clock);
        assert_eq!(result.unwrap_err().name(), "IoError");
        assert!(sink.faulted);
        drop(sink);
        assert!(warnings.is_empty());
        let evidence = std::fs::read_to_string(tmp.path().join("diagnostics.jsonl")).unwrap();
        assert!(evidence.contains("IoError"), "{evidence}");
        assert!(
            !counter.exists(),
            "the call ran before its decision was durable"
        );
        assert!(
            lh_host::session::history(&session, &Flag::new(false))
                .unwrap()
                .open
        );
    }

    #[test]
    fn queued_delivery_checks_cancellation_before_each_record_and_keeps_the_suffix() {
        let tmp = tempdir();
        let mut cfg = fixture(&tmp.path().join("config.json"));
        cfg.variables = Arc::new(Variables::new(Vec::new()));
        let clock = Clock::test(None);
        let servers = Servers::new(clock.clone());
        // One client's IDs ascend, and the launch input precedes what it queued.
        let initial = lh_host::client::admission_key().unwrap();
        let commands = FixtureCommands::default();
        commands.push("queued one").unwrap();
        commands.push("queued two").unwrap();
        let flag = Flag::new(false);
        let mut delivered = Vec::new();
        let mut emit = |event| {
            if let Event::Record(Record::Message { message, .. }) = event
                && message.role == Role::User
            {
                let text = message.content.unwrap();
                if text == "queued one" {
                    flag.store(true, Ordering::Release);
                }
                delivered.push(text);
            }
            Ok(())
        };
        let fixture = Fixture::new(&mut emit, &servers);
        let commands = Some(&commands);
        let mut sink = Fixture {
            input: Some(initial),
            commands,
            ..fixture
        };
        let session = tmp.path().join("session");
        let result = ran(&cfg, "initial", &session, &mut sink, &flag, &clock);
        drop(sink);
        assert_eq!(result.unwrap_err().name(), "Cancelled");
        assert_eq!(delivered, ["initial", "queued one"]);
        let history = lh_host::session::history(&session, &Flag::new(false)).unwrap();
        let pending: Vec<_> = history.inputs.pending().map(|p| p.text.as_ref()).collect();
        assert_eq!(pending, ["queued two"]);
    }

    #[test]
    fn events_roundtrip_with_tagged_records_as_the_untagged_fallback() {
        let tmp = tempdir();
        let cfg = fixture(&tmp.path().join("config.json"));
        let failure = Failure {
            error: Some("SyntheticFailure".into()),
            detail: Some("synthetic detail".into()),
            at: Some("fixture.rs:1".into()),
        };
        let events = vec![
            Event::Requested,
            Event::Generating,
            Event::Text {
                content: "reply".into(),
            },
            Event::Reasoning {
                content: "thought".into(),
                elapsed_ms: 12,
            },
            Event::Warning {
                content: "warning".into(),
            },
            Event::Dropped,
            Event::Compacting,
            Event::Compacted {
                failure: Failure::default(),
            },
            Event::Compacted { failure },
            Event::Note {
                content: "note".into(),
            },
            Event::Reset,
        ];
        for event in events {
            let encoded = serde_json::to_value(event.clone()).unwrap();
            let decoded: Event = serde_json::from_value(encoded.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), encoded);
        }
        use lh_core::record::Entry;
        let edited = Entry::New(Box::new(Message::text(Role::User, "edited".into())));
        let profile = cfg.name.clone();
        let records = vec![
            Record::Message {
                input: None,
                message: Message::text(Role::Assistant, "reply".into()),
            },
            Record::Policy(lh_core::record::PolicyRecord {
                layer: 0,
                tool_call_id: "call".into(),
                command: Some("pwd".into()),
                mcp: None,
                agent: None,
                decision: Some(lh_core::policy::Action::Allow),
                rule: Some(1),
                why: None,
                approval: None,
                loads: Vec::new(),
            }),
            Record::Edit {
                kind: lh_core::record::EditKind::Manual,
                tokens: None,
                frame: None,
                messages: vec![
                    Entry::Keep(lh_core::projection::Source {
                        start: 1,
                        end: 2,
                        slot: 0,
                    }),
                    edited,
                ],
            },
            Record::Frame(frame(&cfg, &[])),
            Record::Settings(Settings {
                name: None,
                profile,
                effort: None,
                shell: None,
            }),
            Record::Started {
                inputs: Vec::new(),
                at_ms: 42,
            },
            Record::Attempt(lh_core::record::Attempt {
                attempt: 1,
                http_status: 200,
                body_sha256: "0123456789abcdef".into(),
                ..lh_core::record::Attempt::default()
            }),
            Record::Trace(lh_host::session::trace::turn(&cfg, build(), None, None)),
            Record::Child {
                dispatch: None,
                name: "child".into(),
                profile: "fixture".into(),
            },
            Record::done(&Ok(Outcome::Completed), 7),
            Record::done(&Ok(Outcome::ApprovalRequired), 8),
            Record::done(&Err(Error::new("SyntheticFailure")), 9),
        ];
        for record in records {
            let expected = serde_json::to_value(&record).unwrap();
            let encoded = serde_json::to_value(Event::Record(record).clone()).unwrap();
            assert_eq!(encoded, expected, "records keep their existing wire schema");
            let decoded: Event = serde_json::from_value(encoded.clone()).unwrap();
            assert!(matches!(&decoded, Event::Record(_)), "{encoded}");
            assert_eq!(serde_json::to_value(decoded).unwrap(), encoded);
        }
    }

    #[test]
    fn tasks_roundtrip_with_an_explicit_tagged_schema() {
        for (task, expected) in [
            (
                Task::Prompt("hello".into()),
                json!({"type":"prompt","content":"hello"}),
            ),
            (
                Task::Compact(None),
                json!({"type":"compact","content":null}),
            ),
            (
                Task::Compact(Some("summarize".into())),
                json!({"type":"compact","content":"summarize"}),
            ),
        ] {
            let encoded = serde_json::to_value(task.clone()).unwrap();
            assert_eq!(encoded, expected);
            let decoded: Task = serde_json::from_value(encoded.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), encoded);
        }
    }

    #[test]
    fn a_turn_uses_submitting_auth_and_proxy_variables_in_the_host_config_directory() {
        if without_shell() {
            return;
        }
        let tmp = tempdir();
        let host = tmp.path().join("host");
        let project = tmp.path().join("project");
        std::fs::create_dir(&host).unwrap();
        std::fs::create_dir(&project).unwrap();
        std::fs::write(host.join("key"), "printf '%s' \"$LH_TEST_TOKEN\"").unwrap();
        std::fs::write(project.join("key"), "printf project-key").unwrap();
        let proxy = Peer::start(vec![response(&chat(None))]);
        let mut cfg = configured(
            &host.join("config.json"),
            json!({
                "endpoint": "http://provider.invalid/model", "model": "fixture",
                "api_key_command": ". ./key", "allow_http": true, "proxy_env": true
            }),
        );
        let homes = [
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_STATE_HOME",
            "XDG_CACHE_HOME",
        ];
        let mut variables: Vec<_> = homes.map(|name| (name.into(), tmp.path().into())).into();
        variables.extend([
            ("PATH".into(), "/submitting/bin".into()),
            (
                "LH_TEST_TOKEN".into(),
                "synthetic-turn-submitting-key".into(),
            ),
            ("BASH_ENV".into(), project.join("key").into()),
            ("http_proxy".into(), proxy.url.clone().into()),
        ]);
        cfg.variables = Arc::new(Variables::new(variables));
        let clock = Clock::test(None);
        let servers = Servers::new(clock.clone());
        let mut emit = |_| Ok(());
        let host = crate::Host::new(Some(tmp.path()), clock.clone()).unwrap();
        let mut sink = Fixture {
            registry: Some(host.registry.clone()),
            sessions: Some(tmp.path()),
            ..Fixture::new(&mut emit, &servers)
        };
        let session = tmp.path().join("session");
        let outcome = ran(&cfg, "go", &session, &mut sink, &Flag::new(false), &clock);
        assert_eq!(outcome.unwrap(), Outcome::Completed);
        let requests = proxy.finish();
        assert_eq!(requests.len(), 1);
        let head = &requests[0].head;
        assert!(head.starts_with("POST http://provider.invalid/model HTTP/1.1\r\n"));
        assert!(head.contains("authorization: Bearer synthetic-turn-submitting-key\r\n"));
        assert!(!head.contains("project-key"));
    }

    #[test]
    fn a_failed_log_stops_compaction_without_a_request_or_history_change() {
        let tmp = tempdir();
        let fields = json!({"endpoint":"http://127.0.0.1:1","model":"fixture","allow_http":true});
        let cfg = configured(&tmp.path().join("config"), fields);
        let flag = Flag::new(false);
        let clock = Clock::test(None);
        let servers = Servers::new(clock.clone());
        let host = crate::Host::new(None, clock.clone()).unwrap();
        let mut events = Vec::new();
        let mut emit = |event| {
            events.push(serde_json::to_value(event).unwrap());
            Ok(())
        };
        let mut sink = Fixture {
            registry: Some(host.registry.clone()),
            ..Fixture::new(&mut emit, &servers)
        };
        let session = tmp.path().join("session");
        let task = Task::Prompt("work".into());
        let mut log = crate::execution::NativeHost::default();
        std::thread::scope(|scope| {
            let effects = crate::execution::effects::Effects::new(scope).unwrap();
            let mut turn = Turn::fixture(
                &cfg, &task, &session, &mut log, &mut sink, &flag, &clock, &effects,
            )
            .unwrap();
            turn.record(Message::text(Role::User, "work".into()))
                .unwrap();
            turn.record(Message::text(Role::Assistant, "answer".into()))
                .unwrap();
            let before = messages(&turn);
            turn.session.journal.failed = true;
            assert_eq!(compaction_error(&cfg, &mut turn).name(), "LogFailed");
            assert_eq!(messages(&turn), before);
        });
        assert!(
            events
                .iter()
                .any(|e| e["type"] == "compacted" && e["error"] == "LogFailed")
        );
        assert!(!events.iter().any(|e| e["type"] == "attempt"));
    }

    #[test]
    fn a_failed_summary_needs_no_rollback_and_preserves_the_original_error() {
        let tmp = tempdir();
        let peer = Peer::start(vec![
            b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
        ]);
        let fields = json!({"endpoint":peer.url,"model":"fixture","allow_http":true});
        let cfg = configured(&tmp.path().join("config"), fields);
        let flag = Flag::new(false);
        let clock = Clock::test(None);
        let servers = Servers::new(clock.clone());
        let host = crate::Host::new(None, clock.clone()).unwrap();
        let mut events = Vec::new();
        let mut emit = |event| {
            let restoring = matches!(&event, Event::Record(Record::Edit { .. }));
            events.push(serde_json::to_value(event).unwrap());
            if restoring {
                Err(Error::new("RestoreReportingFailed"))
            } else {
                Ok(())
            }
        };
        let mut sink = Fixture {
            registry: Some(host.registry.clone()),
            ..Fixture::new(&mut emit, &servers)
        };
        let session = tmp.path().join("session");
        let task = Task::Prompt("work".into());
        let mut log = crate::execution::NativeHost::default();
        let before = std::thread::scope(|scope| {
            let effects = crate::execution::effects::Effects::new(scope).unwrap();
            let mut turn = Turn::fixture(
                &cfg, &task, &session, &mut log, &mut sink, &flag, &clock, &effects,
            )
            .unwrap();
            turn.log(Record::Started {
                inputs: Vec::new(),
                at_ms: 1,
            })
            .unwrap();
            turn.record(Message::text(Role::User, "work".into()))
                .unwrap();
            let before = messages(&turn);
            // The observer rejects edits, but a failed summary emits none.
            let error = compaction_error(&cfg, &mut turn);
            assert_eq!(error.name(), "HttpStatus");
            assert!(!turn.session.journal.failed);
            assert_eq!(messages(&turn), before);
            before
        });
        let persisted = lh_host::session::history(&session, &flag).unwrap();
        assert_eq!(serde_json::to_value(&persisted.messages).unwrap(), before);
        assert!(events.iter().all(|event| event["type"] != "edit"));
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "compacted" && event["error"] == "HttpStatus")
        );
        assert_eq!(peer.finish().len(), 1);
    }
}
