//! The children a turn starts with `agent`: sessions of their own in the
//! parent's `agents` directory, admitted through the host's same session
//! authority as directly opened views, with each child's profile and policy. A
//! message returns at once; `wait` reads how they stand from their logs, so
//! a child the user drives from another window reads the same.
use super::{AgentCall, ChildStart, Task, Turn};
use lh_core::conversation::{AgentAction, AgentArguments, Message, PROMPT_LIMIT, Status};
use lh_core::error::{Error, Fact, Result};
use lh_core::record::Outcome;
#[cfg(test)]
use lh_core::{
    conversation::{Call, CallKind, Function, Role},
    record::Record,
};
use lh_host::{
    cancel::{self, Flag},
    error::PathLabel,
    file::Open,
    session,
};
use std::{
    collections::HashMap,
    io::Read,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::ExitStatus,
    sync::{
        Arc,
        atomic::Ordering,
        mpsc::{self, Receiver, Sender},
    },
};

/// The turn retains work handles, not engines or MCP sets. The authority
/// publishes an outcome at session idle; no parent join is needed to publish it.
pub(super) struct Agents {
    running: HashMap<String, Running>,
    failed: HashMap<String, String>,
    spending: HashMap<String, (u64, session::spending::Spending)>,
    spending_read: u64,
    link: Arc<Flag>,
    sender: Sender<String>,
    ended: Receiver<String>,
    pub(super) stuck: bool,
}
struct Running {
    owner: Arc<crate::owner::Session>,
    interval: u64,
    reported: bool,
    /// A stop reached it running; the next `stop` call reports it once.
    stopped: bool,
}
impl Default for Agents {
    fn default() -> Self {
        let (sender, ended) = mpsc::channel();
        Self {
            running: HashMap::new(),
            failed: HashMap::new(),
            spending: HashMap::new(),
            spending_read: 0,
            link: Arc::new(Flag::new(false)),
            sender,
            ended,
            stuck: false,
        }
    }
}
impl Agents {
    fn reap(&mut self) {
        while self.ended.try_recv().is_ok() {}
        for (name, running) in &mut self.running {
            if running.reported {
                continue;
            }
            let Some(result) = running.owner.child_outcome(running.interval) else {
                continue;
            };
            running.reported = true;
            match result {
                Ok(Outcome::ApprovalRequired) => self.stuck = true,
                Err(error) if error.name() != Error::CANCELLED => {
                    self.failed.insert(name.clone(), error.to_string());
                }
                _ => {}
            }
        }
    }
    pub(super) fn owner(&self, name: &str) -> Option<&Arc<crate::owner::Session>> {
        self.running.get(name).map(|running| &running.owner)
    }
    fn live(&self) -> impl Iterator<Item = &String> {
        self.running
            .iter()
            .filter(|(_, running)| running.owner.child_running(running.interval))
            .map(|(name, _)| name)
    }
    pub(super) fn stop(&mut self) {
        self.link.store(true, Ordering::Release);
        for running in self.running.values() {
            running.owner.stop_child_interval(running.interval);
        }
        // Child owners, not this reporting handle, retain unfinished native
        // work. Never join a child from a parent's drop or effect worker.
        self.reap();
    }
}
impl Drop for Agents {
    fn drop(&mut self) {
        self.stop();
    }
}

impl<'a, 'b: 'scope, 'scope> Turn<'a, 'b, 'scope> {
    /// Where the child `name` keeps its session.
    fn child(&self, name: &str) -> PathBuf {
        self.path.join("agents").join(name)
    }
    /// The child `name` runs a turn, here or in another window.
    pub(super) fn probe_children(
        &mut self,
        names: &[String],
        dispatches: &[(String, lh_core::record::Dispatch)],
    ) -> Result<super::effects::Pending<Result<lh_engine::ChildActivity>>> {
        self.agents.reap();
        let mut activity = lh_engine::ChildActivity {
            running: self.agents.live().cloned().collect(),
            approval_required: self.agents.stuck,
            ..Default::default()
        };
        let paths: Vec<_> = names
            .iter()
            .filter(|name| !activity.running.contains(*name))
            .map(|name| (name.clone(), self.child(name)))
            .collect();
        let queries: Vec<_> = dispatches
            .iter()
            .map(|(name, dispatch)| (self.child(name), dispatch.clone()))
            .collect();
        let registry = self.start.registry.clone();
        let wake = self.channels.mailbox.as_ref().map(|m| m.probe_wake());
        self.effects.task(
            move || {
                use lh_core::projection::{Read, Reply};
                // Whether the child says yes; a child with no session says no.
                let says = |path: &Path, read: Read| {
                    let busy = matches!(read, Read::Busy);
                    match (registry.as_ref())
                        .ok_or(Error::new(Error::FILE_NOT_FOUND))
                        .and_then(|r| r.read(path, read))
                    {
                        Ok(Reply::Busy(yes)) if busy => Ok(yes),
                        Ok(Reply::Delegated(yes)) if !busy => Ok(yes),
                        Ok(_) => Err(Error::new("ProjectionReply")),
                        Err(error) if error.name() == Error::FILE_NOT_FOUND => Ok(false),
                        Err(error) => Err(error),
                    }
                };
                for (name, path) in paths {
                    if says(&path, Read::Busy)? {
                        activity.external.insert(name);
                    }
                }
                for (path, dispatch) in queries {
                    let read = Read::Delegated {
                        dispatch: dispatch.clone(),
                    };
                    if says(&path, read)? {
                        activity.delegated.insert(dispatch);
                    }
                }
                Ok(activity)
            },
            wake,
        )
    }
    pub(super) fn stop_child(&mut self, name: &str) {
        if let Some(running) = self.agents.running.get_mut(name) {
            running.stopped |= running.owner.child_running(running.interval);
            running.owner.stop_child_interval(running.interval);
        }
    }
    /// The `agent` call `args` makes, checked against the children and the
    /// profiles this one may start; or why it cannot run.
    pub(super) fn agent_call(
        &self,
        id: &str,
        args: &AgentArguments,
    ) -> std::result::Result<AgentCall, String> {
        // The engine resolved all child policy from asynchronous activity.
        // This adapter only opens the saved input it selected.
        let mut call = AgentCall {
            tool_call_id: id.into(),
            action: args.action.clone(),
            output: args.output.clone(),
        };
        if let AgentAction::Send {
            prompt,
            input: Some(input),
            ..
        } = &mut call.action
        {
            let opened = self.input(input)?;
            let over = || {
                format!(
                    "input {input:?} makes the prompt over {} KiB",
                    PROMPT_LIMIT / 1024
                )
            };
            let left = PROMPT_LIMIT
                .checked_sub(prompt.len())
                .and_then(|n| n.checked_sub(2))
                .ok_or_else(over)?;
            if opened.bytes > left as u64 {
                return Err(over());
            }
            // Metadata alone cannot bound a concurrently growing saved file.
            let mut text = String::new();
            (&*opened.file)
                .take(left as u64 + 1)
                .read_to_string(&mut text)
                .map_err(|_| format!("input {input:?} is not text"))?;
            if text.len() > left {
                return Err(over());
            }
            prompt.push_str("\n\n");
            prompt.push_str(&text);
            if !lh_core::text::valid(prompt, PROMPT_LIMIT) {
                return Err(over());
            }
        }
        Ok(call)
    }
    pub(super) fn agent_job(&mut self, call: &AgentCall) -> Result<AgentJob<'scope>> {
        Ok(AgentJob {
            agents: std::mem::take(&mut self.agents),
            cfg: self.cfg.clone(),
            environment: self.environment.clone(),
            path: self.path.clone(),
            children: self
                .session
                .history
                .children
                .iter()
                .map(|(name, child)| (name.clone(), child.profile.clone()))
                .collect(),
            dir: lh_host::file::Directory::open(self.session.journal.dir.path())?,
            number: self
                .session
                .history
                .call_artifact(&call.tool_call_id)
                .expect("durable allow"),
            dispatch: lh_core::record::Dispatch {
                turn: self.session.history.turns,
                tool_call_id: call.tool_call_id.clone(),
                parent_bytes: self.decision_end.expect("durable batch fence"),
            },
            spawned: None,
            finished: None,
            registry: self.start.registry.clone(),
            parent: self.start.parent.clone(),
            interactive: self
                .channels
                .mailbox
                .as_ref()
                .is_some_and(|m| m.interactive()),
            sessions: self.channels.sessions.map(Path::to_path_buf),
            flag: self.flag.clone(),
            clock: self.clock.clone(),
        })
    }
}

/// Effect-only child resources. The parent resolves artifact/provenance and
/// child profiles on its session thread; completion returns facts, not writes.
pub(super) struct AgentJob<'a> {
    agents: Agents,
    cfg: lh_host::config::Config,
    environment: lh_core::argv::Argv,
    path: PathBuf,
    children: std::collections::BTreeMap<String, String>,
    dir: lh_host::file::Directory,
    number: usize,
    dispatch: lh_core::record::Dispatch,
    spawned: Option<Spawned>,
    /// The child a wait ended on while the others still run.
    pub(super) finished: Option<String>,
    registry: Option<Arc<crate::registry::Registry>>,
    parent: Option<crate::registry::Parent>,
    interactive: bool,
    sessions: Option<PathBuf>,
    flag: super::ActiveFlag<'a>,
    clock: lh_host::clock::Clock,
}
pub(super) struct Spawned {
    pub(crate) name: String,
    pub(crate) profile: String,
    pub(crate) dispatch: lh_core::record::Dispatch,
}
impl AgentJob<'_> {
    pub(super) fn run(mut self, call: &AgentCall) -> super::tools::ToolCompletion {
        let result = self.agent(call);
        super::tools::ToolCompletion {
            result,
            agents: Some(std::mem::take(&mut self.agents)),
            spawned: self.spawned.take(),
        }
    }
    fn child(&self, name: &str) -> PathBuf {
        self.path.join("agents").join(name)
    }
    fn failed(&self, id: String, error: Error) -> (Message, Option<Error>) {
        lh_host::executor::output_failed(&self.dir, self.number, id, error)
    }
    /// Run one `agent` call. What it gives is saved and read like a
    /// command's output. Returns why the batch stops.
    pub(super) fn agent(&mut self, call: &AgentCall) -> (Message, Option<Error>) {
        let id = call.tool_call_id.clone();
        let number = self.number;
        let artifact = lh_core::conversation::artifact(number);
        let clock = self.clock.clone();
        let started = clock.moment();
        let file = cancel::check(&self.flag).and_then(|()| self.dir.file(&artifact, Open::New));
        // Its policy record expects it to run: a cancel from here on fails it.
        let mut file = match file {
            Ok(file) => file,
            Err(error) => return self.failed(id, error),
        };
        let given = match &call.action {
            AgentAction::Send {
                name,
                profile,
                prompt,
                ..
            } => self.send(name, profile.as_deref().unwrap_or_default(), prompt),
            AgentAction::Wait { names, .. } => self.report(names),
            AgentAction::Stop { name } => Ok(self.halt(name)),
        };
        let ended = |code: i32| (Status::Exited, None, Some(ExitStatus::from_raw(code << 8)));
        let (ended, text) = match given {
            Ok((text, failed)) => (ended(failed as i32), text),
            Err(error) if error.name() == Error::CANCELLED => {
                ((Status::Cancelled, None, None), String::new())
            }
            Err(error) => return self.failed(id, error),
        };
        let bytes = text.as_bytes();
        let keep = self.cfg.profile.command_output_bytes.0 as usize;
        let mut run = match lh_host::executor::capture(&mut file, ended, bytes, keep) {
            Ok(run) => run,
            Err(error) => return self.failed(id, error),
        };
        run.elapsed_ms = clock.since_moment(started);
        let limit = self.cfg.file.command_timeout_s.0;
        let (result, text) = run.report((call.output.as_deref(), limit), number, None);
        let stop = result.stop();
        (Message::tool(id, result, text), stop)
    }
    /// Start the child `name` on `prompt`, or give it its next message;
    /// what the model reads, and whether it failed.
    fn send(&mut self, name: &str, profile: &str, prompt: &str) -> Result<(String, bool)> {
        let path = self.child(name);
        let facts = self
            .registry
            .as_ref()
            .ok_or(Error::new(Error::FILE_NOT_FOUND))?
            .facts(&path);
        let cfg = match facts {
            Ok(facts) => configuration_from(&self.cfg, profile, &self.environment, Some(&facts)),
            Err(error) if error.name() == Error::FILE_NOT_FOUND => {
                configuration_from(&self.cfg, profile, &self.environment, None)
            }
            Err(error) => Err(error),
        };
        let cfg = match cfg {
            Ok(cfg) => cfg,
            Err(error) => return Ok((format!("{name} could not start: {error}\n"), true)),
        };
        let origin = self.dispatch.clone();
        self.agents.reap();
        self.agents.failed.remove(name);
        // The parent's session holds its children's.
        lh_host::file::create_dir(&self.path.join("agents"))?;
        let sender = self.agents.sender.clone();
        let label = name.to_owned();
        let on_end = Arc::new(move || {
            let _ = sender.send(label.clone());
        });
        let work = match self
            .registry
            .as_ref()
            .ok_or(Error::new("RuntimeUnavailable"))?
            .start(
                ChildStart {
                    cfg,
                    interactive: self.interactive,
                    path,
                    task: Task::Prompt(prompt.into()),
                    origin,
                    label: name.into(),
                    link: self.agents.link.clone(),
                    on_end,
                },
                self.parent.clone(),
            ) {
            Ok(work) => work,
            Err(error) => return Ok((format!("{name} could not start: {error}\n"), true)),
        };
        self.agents.running.insert(
            name.into(),
            Running {
                owner: work.0,
                interval: work.1,
                reported: false,
                stopped: false,
            },
        );
        // The engine appends Child after receiving this native admission fact.
        self.spawned = Some(Spawned {
            dispatch: self.dispatch.clone(),
            name: name.into(),
            profile: profile.into(),
        });
        let text = format!(
            "{name} ({profile}) is on it; {{\"wait\": [\"{name}\"]}} waits for its answer\n"
        );
        Ok((text, false))
    }
    /// A snapshot report only: wait completion was decided by the engine.
    /// A wait that ended on one child says how to wait for the rest.
    fn report(&mut self, names: &[String]) -> Result<(String, bool)> {
        self.agents.reap();
        let mut text = String::new();
        if let Some(name) = &self.finished {
            let live: std::collections::BTreeSet<_> = self.agents.live().collect();
            let running: Vec<_> = (names.iter())
                .filter(|other| live.contains(other))
                .map(|other| format!("\"{other}\""))
                .collect();
            text = format!(
                "{name} is done; the others still run: {{\"wait\": [{}]}} waits for them\n\n",
                running.join(", ")
            );
        }
        for (index, name) in names.iter().enumerate() {
            let section = self.section(name)?;
            if index > 0 {
                text.push_str("\n\n");
            }
            let left = lh_core::conversation::OUTPUT_LIMIT.saturating_sub(text.len());
            if section.len() > left {
                text.push_str(lh_core::text::prefix(&section, left));
                text.push_str("\n[output truncated]\n");
                break;
            }
            text.push_str(&section);
        }
        text.push('\n');
        Ok((text, false))
    }
    /// How the child `name` stands, in a line, then its last answer when it
    /// is idle.
    fn section(&mut self, name: &str) -> Result<String> {
        let path = self.child(name);
        let Some(child) = self.children.get(name) else {
            return Err(Error::new("UnknownChild").with(Fact::Detail("child", name.into())));
        };
        let head = format!("{name} ({child})");
        let here = self
            .agents
            .running
            .get(name)
            .is_some_and(|running| running.owner.child_running(running.interval));
        // A child that just started may not have written its log yet.
        let facts = match self
            .registry
            .as_ref()
            .ok_or(Error::new(Error::FILE_NOT_FOUND))
            .and_then(|registry| registry.facts(&path))
        {
            Ok(facts) => facts,
            Err(_) if here => return Ok(format!("{head}: running")),
            Err(error) if error.name() == Error::FILE_NOT_FOUND => {
                return Ok(format!("{head}: not started"));
            }
            Err(error) => return Ok(format!("{head}: unreadable: {error}")),
        };
        let busy = here || facts.run.is_some();
        let reopen =
            lh_core::text::shell_word(&session::id::argument(self.sessions.as_deref(), &path));
        let state = match (&facts.ended, self.agents.failed.get(name)) {
            _ if here => "running".into(),
            _ if busy => "running in another window".into(),
            (_, Some(why)) => format!("failed: {why}"),
            _ if facts.open => "interrupted".into(),
            (Some(Ok(Outcome::Completed)), _) => "done".into(),
            (Some(Ok(Outcome::ApprovalRequired)), _) => {
                format!("needs approval: the user can give it in `lh --session {reopen}`")
            }
            (Some(Err(error)), _) if error == "Cancelled" => "stopped".into(),
            (Some(Err(error)), _) => format!("failed: {error}"),
            (None, _) => "not started".into(),
        };
        let mut parts = vec![state, plural(facts.turns, "turn")];
        let mut cost = facts.usage.clone();
        cost.spent(&facts.warming);
        // Same bounded totals cache as the terminal. The root's facts came
        // from the existing owner above; no second root fold or unbounded
        // directory vector hides inside this wait/report path.
        // Bounded per-command report cache, not one growing tree per child
        // name ever mentioned. Eviction loses only a cache, never owner facts.
        if !self.agents.spending.contains_key(name) && self.agents.spending.len() == 32 {
            let oldest = self
                .agents
                .spending
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(name, _)| name.clone())
                .expect("full cache");
            self.agents.spending.remove(&oldest);
        }
        self.agents.spending_read = self.agents.spending_read.wrapping_add(1);
        let (touched, spending) = self
            .agents
            .spending
            .entry(name.to_owned())
            .or_insert_with(|| (0, session::spending::Spending::new(&path)));
        *touched = self.agents.spending_read;
        let snapshot = spending.update(&self.flag, |parts| {
            if parts.is_empty() {
                return Ok(facts.clone());
            }
            let mut descendant = path.clone();
            for part in parts {
                descendant = descendant.join("agents").join(part);
            }
            self.registry
                .as_ref()
                .ok_or(Error::new(Error::FILE_NOT_FOUND))?
                .facts(&descendant)
        });
        cost.spent(&snapshot.total);
        cost.complete &= snapshot.total.complete;
        parts.extend(cost.cost());
        if busy && let Some(command) = &facts.current {
            parts.push(format!("now: {}", lh_core::text::prefix(command, 200)));
        }
        if let Some(running) = self.agents.running.get(name)
            && let Some(since) = running.owner.child_parent_end(running.interval)
        {
            let typed = typed_since(&path, since)?;
            if typed > 0 {
                parts.push(format!("the user sent it {}", plural(typed, "message")));
            }
        }
        let mut section = format!("{head}: {}", parts.join(" · "));
        if !busy
            && let Some(reply) = self
                .registry
                .as_ref()
                .ok_or(Error::new(Error::FILE_NOT_FOUND))?
                .last_reply(&path, facts)?
            && let Some(reply) = reply.content.filter(|reply| !reply.is_empty())
        {
            section = section + "\n" + &reply;
        }
        Ok(section)
    }
    /// Stop the child `name`'s turn; what the model reads, and whether it
    /// failed.
    fn halt(&mut self, name: &str) -> (String, bool) {
        self.agents.reap();
        if let Some(running) = self
            .agents
            .running
            .get(name)
            .filter(|running| running.owner.child_running(running.interval))
        {
            running.owner.stop_child_interval(running.interval);
            self.agents.reap();
            return (format!("{name} still stopping\n"), false);
        }
        let busy = self.registry.as_ref().map_or_else(
            || {
                Ok(lh_core::projection::Reply::Busy(session::locked(
                    &self.child(name),
                )))
            },
            |registry| registry.read(&self.child(name), lh_core::projection::Read::Busy),
        );
        match busy {
            Err(error) => (format!("{}\n", error.name()), true),
            Ok(lh_core::projection::Reply::Busy(busy)) => match busy {
                true => (
                    format!("{name} runs in another window; only the user can stop it there\n"),
                    true,
                ),
                false
                    if (self.agents.running.get_mut(name))
                        .is_some_and(|running| std::mem::take(&mut running.stopped)) =>
                {
                    (format!("{name} stopped\n"), false)
                }
                false => (format!("{name} is idle: nothing to stop\n"), false),
            },
            Ok(_) => unreachable!("activity reply"),
        }
    }
}

/// A child keeps the launcher it saved, or starts with its parent's.
/// Reloading its profile must not replace the parent's submitting variables
/// with the shared runtime's startup environment.
fn configuration_from(
    parent: &lh_host::config::Config,
    profile: &str,
    environment: &lh_core::argv::Argv,
    facts: Option<&lh_core::projection::Facts>,
) -> Result<lh_host::config::Config> {
    let mut cfg = lh_host::config::Config::load(&parent.path, Some(profile))?;
    if let Some(facts) = facts {
        cfg = lh_host::view::continued(cfg, facts.settings.as_ref().and_then(|s| s.effort))?;
        cfg.profile.environment = facts
            .settings
            .as_ref()
            .and_then(|s| s.environment.clone())
            .or_else(|| facts.header.as_ref().map(|h| h.environment.clone()))
            .ok_or(Error::new("InvalidSession"))?;
        if facts
            .endpoint
            .as_ref()
            .is_some_and(|endpoint| endpoint != &cfg.profile.endpoint)
        {
            return Err(Error::new("EndpointChanged")
                .field("endpoint")
                .path(&cfg.path));
        }
    } else {
        cfg.profile.environment.clone_from(environment);
    }
    cfg.variables = parent.variables.clone();
    cfg.auto = parent.auto;
    Ok(cfg)
}
#[cfg(test)]
fn configuration(
    parent: &lh_host::config::Config,
    path: &Path,
    profile: &str,
    environment: &lh_core::argv::Argv,
) -> Result<lh_host::config::Config> {
    let host = crate::Host::new(None, lh_host::clock::Clock::test(None))?;
    let facts = match host.registry.facts(path) {
        Ok(facts) => Some(facts),
        Err(error) if error.name() == Error::FILE_NOT_FOUND => None,
        Err(error) => return Err(error),
    };
    configuration_from(parent, profile, environment, facts.as_ref())
}

fn plural(count: u64, word: &str) -> String {
    let s = if count == 1 { "" } else { "s" };
    format!("{count} {word}{s}")
}

/// Count from the exact parent-delivery boundary under a captured end.
fn typed_since(path: &Path, since: u64) -> Result<u64> {
    session::typed_since(path, since)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::without_shell;
    use lh_core::argv::Argv;
    use lh_core::{record::Header, record::Settings};
    use lh_host::{clock::Clock, config::Config, executor::Variables, session::Session};
    use lh_testkit::{tempdir, write};
    use serde_json::json;

    /// The call `id` of the agent tool with `arguments`.
    fn agent(id: &str, arguments: String) -> Call {
        let function = Function {
            name: "agent".into(),
            arguments,
        };
        Call {
            id: id.into(),
            kind: CallKind::Function,
            function,
        }
    }
    /// The engine for `cfg`'s settings.
    fn engine(settings: lh_engine::settings::EngineSettings) -> lh_engine::Engine {
        lh_engine::Engine::open(settings, lh_host::file::sha256, b"fixture")
    }

    /// Literal result/profile/byte facts, through the native readiness and
    /// checked journal paths; no provider or actual child execution is needed.
    #[test]
    fn batch_profiles_are_first_established_and_missing_profiles_are_call_invalid() {
        use lh_core::{conversation::Skip, policy::Action, record::PolicyRecord};
        use lh_engine::host::Host;
        let tmp = tempdir();
        let config = tmp.path().join("config.json");
        write(
            &config,
            json!({
                "default":"parent", "endpoint":"http://127.0.0.1:1/model",
                "proxy_env":false, "policy":{"agent":"allow"},
                "profiles":{
                    "parent":{"model":"parent","agents":["A","B"]},
                    "A":{"model":"a"}, "B":{"model":"b"}
                }
            }),
        );
        let cfg = Config::load(&config, None).unwrap();
        let path = tmp.path().join("session");
        let clock = Clock::test(None);
        let servers = lh_host::mcp::Servers::new(clock.clone());
        let spawned = Arc::new(std::sync::Mutex::new(Vec::new()));
        let registry = crate::registry::Registry::new(None, clock.clone(), false).unwrap();
        *registry.start_child.lock().unwrap() = Some(Box::new({
            let spawned = spawned.clone();
            let registry = Arc::downgrade(&registry);
            move |start| {
                let owner = registry.upgrade().unwrap().session(&start.path)?;
                spawned
                    .lock()
                    .unwrap()
                    .push((start.cfg.name.clone(), start.origin));
                let work = owner.fixture_child();
                owner.finish_child(work.1, Ok(Outcome::Completed));
                Ok(work)
            }
        }));
        let mut emit = |_| Ok(());
        let mut sink = super::super::Fixture {
            registry: Some(registry.clone()),
            ..super::super::Fixture::new(&mut emit, &servers)
        };
        let flag = Flag::new(false);
        let mut native = crate::execution::NativeHost::default();
        std::thread::scope(|scope| {
            let effects = crate::execution::effects::Effects::new(scope).unwrap();
            let task = Task::Prompt("work".into());
            let mut turn = Turn::fixture(
                &cfg,
                &task,
                &path,
                &mut native,
                &mut sink,
                &flag,
                &clock,
                &effects,
            )
            .unwrap();
            turn.log(Record::Started {
                at_ms: 1,
                inputs: Vec::new(),
            })
            .unwrap();
            turn.record(Message::text(Role::User, "work".into()))
                .unwrap();
            let call = |id: &str, args: serde_json::Value| agent(id, args.to_string());
            let calls = vec![
                call("missing", json!({"name":"new","prompt":"work"})),
                call("first", json!({"name":"w","profile":"A","prompt":"one"})),
                call("conflict", json!({"name":"w","profile":"B","prompt":"two"})),
                call("omitted", json!({"name":"w","prompt":"three"})),
            ];
            let mut assistant = Message::text(Role::Assistant, String::new());
            assistant.tool_calls = calls.clone();
            turn.record(assistant).unwrap();
            let mut settings = lh_engine::settings::EngineSettings::of(&cfg);
            settings.auto = true;
            let driver = lh_engine::Engine::open(settings, lh_host::file::sha256, b"profiles");
            let batch = driver.batch(&mut turn, &mut lh_engine::Run::default(), &calls, &[]);
            assert!(!batch.unwrap());
            let messages = &turn.session.history.messages;
            let answer = |id: &str| {
                let message = messages
                    .iter()
                    .find(|m| m.tool_call_id.as_deref() == Some(id));
                message.unwrap().result.as_ref().unwrap()
            };
            for (id, why) in [
                ("missing", "new is a new child: give its profile"),
                ("conflict", "w runs profile \"A\": leave profile out"),
            ] {
                assert_eq!(answer(id).reason, Some(Skip::Invalid));
                let message = messages
                    .iter()
                    .find(|m| m.tool_call_id.as_deref() == Some(id));
                assert!(message.unwrap().content.as_ref().unwrap().contains(why));
            }
            assert_eq!(answer("first").status, Status::Exited);
            assert_eq!(answer("omitted").status, Status::Exited);
            assert!(!turn.session.history.children.contains_key("new"));
            assert_eq!(turn.session.history.children["w"].profile, "A");
            let bytes = std::fs::read(path.join(session::LOG)).unwrap();
            let (mut offset, mut policy_end) = (0, 0);
            let (mut profiles, mut children) = (Vec::new(), Vec::new());
            for line in bytes.split_inclusive(|b| *b == b'\n') {
                offset += line.len() as u64;
                let value: serde_json::Value = serde_json::from_slice(line).unwrap();
                if value["type"] == "policy" {
                    profiles.push((value["tool_call_id"].clone(), value["agent"].clone()));
                    policy_end = offset;
                }
                if value["type"] == "child" {
                    children.push(serde_json::from_value::<Record>(value).unwrap());
                }
            }
            let pairs = [("first", "A"), ("conflict", "B"), ("omitted", "A")];
            let expected = pairs
                .iter()
                .map(|(id, profile)| (json!(id), json!(profile)));
            assert_eq!(profiles, expected.collect::<Vec<_>>());
            assert_eq!(children.len(), 2);
            let spawned = spawned.lock().unwrap();
            assert_eq!(spawned.len(), 2);
            for (profile, origin) in spawned.iter() {
                assert_eq!(profile, "A");
                assert_eq!(origin.parent_bytes, policy_end);
            }
            for child in children {
                let Record::Child { dispatch, .. } = child else {
                    unreachable!()
                };
                assert_eq!(dispatch.unwrap().parent_bytes, policy_end);
            }
            // Independent native cutover regression: a durable admission
            // after the next fence must not change that batch's provenance.
            let next = call("next", json!({"name":"w","prompt":"four"}));
            let mut assistant = Message::text(Role::Assistant, String::new());
            assistant.tool_calls.push(next);
            turn.record(assistant).unwrap();
            turn.write(Record::Policy(PolicyRecord {
                tool_call_id: "next".into(),
                agent: Some("A".into()),
                command: None,
                mcp: None,
                decision: Some(Action::Allow),
                rule: None,
                why: None,
                approval: None,
            }))
            .unwrap();
            Host::sync_decisions(&mut turn).unwrap();
            let boundary = turn.session.journal.durable_end();
            let (client, text) = ("0000000000000001".into(), "admitted after policy".into());
            let origin = lh_core::record::InputOrigin::View;
            let accepted = Record::Accepted {
                input: 1,
                client,
                id: 1,
                text,
                at_ms: 2,
                origin,
            };
            turn.write(accepted).unwrap();
            assert!(turn.session.journal.durable_end() > boundary);
            let (name, profile, prompt) = ("w".into(), Some("A".into()), "four".into());
            let action = AgentAction::Send {
                name,
                profile,
                prompt,
                input: None,
            };
            let call = AgentCall {
                tool_call_id: "next".into(),
                action,
                output: None,
            };
            let dispatch = turn.agent_job(&call).unwrap().dispatch;
            assert_eq!((dispatch.parent_bytes, dispatch.turn), (boundary, 1));
            assert_eq!(dispatch.tool_call_id, "next");
        });
    }

    #[test]
    fn typed_message_count_uses_durable_records_after_the_parent_prompt() {
        let tmp = tempdir();
        use lh_core::conversation::Prompt;
        let mut bytes = Vec::new();
        let append = |bytes: &mut Vec<u8>, record: Record| {
            bytes.extend(serde_json::to_vec(&record).unwrap());
            bytes.push(b'\n');
        };
        let said = |message| Record::Message {
            input: None,
            message,
        };
        let user = |text: &str| said(Message::text(Role::User, text.into()));
        for text in ["an older user message", "the parent's prompt"] {
            append(&mut bytes, user(text));
        }
        let since = bytes.len() as u64;
        append(
            &mut bytes,
            Record::Started {
                inputs: Vec::new(),
                at_ms: 0,
            },
        );
        for text in ["queued in the same turn", "queued\nmultiline input"] {
            append(&mut bytes, user(text));
        }
        for prompt in [Prompt::Compact, Prompt::Resume] {
            let mut message = Message::text(Role::User, "not typed input".into());
            message.prompt = Some(prompt);
            append(&mut bytes, said(message));
        }
        let edited = Message::text(Role::User, "history edit, not a Message record".into());
        let messages = vec![lh_core::record::Entry::New(Box::new(edited))];
        append(
            &mut bytes,
            Record::Edit {
                frame: None,
                messages,
            },
        );
        append(
            &mut bytes,
            said(Message::text(Role::Assistant, "reply".into())),
        );
        append(&mut bytes, Record::done(&Ok(Outcome::Completed), 0));
        // A concurrent append is not durable until its complete line exists.
        bytes.extend(br#"{"type":"message","message":{"role":"user","content":"partial"#);
        std::fs::write(tmp.path().join("conversation.jsonl"), bytes).unwrap();
        assert_eq!(typed_since(tmp.path(), since).unwrap(), 2);
    }

    #[test]
    fn parent_and_child_fetches_are_scrubbed_from_both_tools_after_child_reload() {
        use crate::execution::{Event, Fixture};
        use lh_host::mcp::Servers;
        use lh_testkit::{Peer, call, chat, mcp_command, response};
        use std::ffi::OsStr;

        if without_shell() {
            return;
        }
        let tmp = tempdir();
        let shell = r#"[ -z "${PARENT_HOLDER+x}${PARENT_ALIAS+x}${CHILD_HOLDER+x}${CHILD_ALIAS+x}" ] &&
            [ "$ORDINARY" = kept ] && printf bounded-context-ok"#;
        let replies = (0..3)
            .flat_map(|n| {
                let calls = json!([
                    call(0, &format!("shell-{n}"), shell),
                    {"index":1,"id":format!("mcp-{n}"),"type":"function","function":{
                        "name":"mcp","arguments":r#"{"server":"fake","tool":"env","arguments":{}}"#}}
                ]);
                [response(&chat(Some(calls))), response(&chat(None))]
            })
            .collect();
        let peer = Peer::start(replies);
        let command = mcp_command(
            "execution::tools::tests::environment_server",
            &tmp.path().join("received"),
            &tmp.path().join("clock"),
            "2025-06-18",
        );
        let path = tmp.path().join("config.json");
        let mut file = json!({
            "default":"parent", "endpoint":format!("{}/model", peer.url),
            "proxy_env":false,
            "policy":{"shell":"allow","mcp":"allow"}, "mcp":["fake"],
            "mcp_servers":{"fake":{"command":command,
                "env":["PARENT_HOLDER","PARENT_ALIAS","CHILD_HOLDER","CHILD_ALIAS"]}},
            "profiles":{
                "parent":{"model":"parent","agents":["child"],
                    "environment":["/bin/sh","-c"],
                    "api_key_command":"printf '%s' \"$PARENT_HOLDER\""},
                "child":{"model":"child","api_key_command":"printf '%s' \"$CHILD_HOLDER\""}
            }
        });
        write(&path, file.clone());
        let mut parent = Config::load(&path, None).unwrap();
        let homes = [
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_STATE_HOME",
            "XDG_CACHE_HOME",
        ];
        let mut variables: Vec<_> = homes.map(|name| (name.into(), tmp.path().into())).into();
        let (parent_secret, child_secret) = (
            "synthetic-parent-context-key",
            "synthetic-child-context-key",
        );
        variables.extend([
            ("PATH".into(), "/bin:/usr/bin".into()),
            ("PARENT_HOLDER".into(), parent_secret.into()),
            ("PARENT_ALIAS".into(), parent_secret.into()),
            ("CHILD_HOLDER".into(), child_secret.into()),
            ("CHILD_ALIAS".into(), child_secret.into()),
            ("ORDINARY".into(), "kept".into()),
        ]);
        parent.variables = Arc::new(Variables::new(variables));
        let clock = Clock::test(None);
        let flag = Flag::new(false);
        let servers = Servers::new(clock.clone());
        let check_tools = |cfg: &Config, session: &Path| {
            let host = crate::Host::new(Some(tmp.path()), clock.clone()).unwrap();
            let mut results = Vec::new();
            {
                let mut emit = |event| {
                    if let Event::Record(Record::Message {
                        input: None,
                        message,
                    }) = event
                        && message.role == Role::Tool
                    {
                        results.push(message);
                    }
                    Ok(())
                };
                let mut sink = Fixture {
                    registry: Some(host.registry.clone()),
                    sessions: Some(tmp.path()),
                    ..Fixture::new(&mut emit, &servers)
                };
                let (task, mut host) = (
                    Task::Prompt("go".into()),
                    crate::execution::NativeHost::default(),
                );
                let outcome = crate::execution::run_fixture(
                    cfg, &task, session, &mut host, None, &mut sink, &flag, &clock,
                );
                assert_eq!(outcome.unwrap(), Outcome::Completed);
            }
            assert_eq!(results.len(), 2);
            for result in &results {
                assert_eq!(result.result.as_ref().unwrap().exit_code, Some(0));
            }
            assert!(
                results[0]
                    .content
                    .as_ref()
                    .unwrap()
                    .contains("bounded-context-ok")
            );
            let content = results[1].content.as_ref().unwrap();
            let (_, text) = content.split_once("\n\n").unwrap();
            let environment: serde_json::Value = serde_json::from_str(text).unwrap();
            assert_eq!(environment["ORDINARY"], "kept");
            for name in [
                "PARENT_HOLDER",
                "PARENT_ALIAS",
                "CHILD_HOLDER",
                "CHILD_ALIAS",
            ] {
                assert!(environment.get(name).is_none(), "{name} survived in MCP");
            }
        };
        let parent_key = parent.profile.api_key_command.as_deref().unwrap();
        lh_host::auth::api_key(&parent, parent_key, &flag, &clock).unwrap();
        let child_path = tmp.path().join("child");
        let child =
            configuration(&parent, &child_path, "child", &parent.profile.environment).unwrap();
        assert!(Arc::ptr_eq(&parent.variables, &child.variables));
        assert!(child.variables.fetched(OsStr::new(parent_secret)));
        // The child's turn fetches a different key; its tools must also hide
        // the parent's key under ordinary, explicitly passed names.
        check_tools(&child, &child_path);
        assert!(parent.variables.fetched(OsStr::new(child_secret)));
        check_tools(&parent, &tmp.path().join("parent"));

        // Reloading with no own key must still hide both remembered values.
        file["profiles"]["child"]["api_key_command"] = serde_json::Value::Null;
        write(&path, file);
        let reloaded =
            configuration(&parent, &child_path, "child", &parent.profile.environment).unwrap();
        assert!(Arc::ptr_eq(&parent.variables, &reloaded.variables));
        assert!(reloaded.profile.api_key_command.is_none());
        check_tools(&reloaded, &child_path);
        assert_eq!(peer.finish().len(), 6);
    }

    #[test]
    fn a_prompt_sent_during_a_wait_ends_it_and_the_children_keep_running() {
        let tmp = tempdir();
        let path = tmp.path().join("config.json");
        let fields = json!({"endpoint": "http://127.0.0.1:1/model", "model": "fixture"});
        write(&path, lh_testkit::config(fields));
        let mut cfg = Config::load(&path, None).unwrap();
        cfg.variables = Arc::new(Variables::new(Vec::new()));
        cfg.profile.agents = vec![cfg.name.clone()];
        let clock = lh_host::clock::Clock::test(None);
        let servers = lh_host::mcp::Servers::new(clock.clone());
        let commands = super::super::FixtureCommands::default();
        let flag = Flag::new(false);
        let mut emit = |_| Ok(());
        let mut sink = super::super::Fixture {
            commands: Some(&commands),
            ..super::super::Fixture::new(&mut emit, &servers)
        };
        let seed = Task::Prompt("seed".into());
        let mut log = crate::execution::NativeHost::default();
        std::thread::scope(|scope| {
            let effects = crate::execution::effects::Effects::new(scope).unwrap();
            let session = tmp.path().join("session");
            let mut turn = Turn::fixture(
                &cfg, &seed, &session, &mut log, &mut sink, &flag, &clock, &effects,
            )
            .unwrap();
            turn.log(Record::Started {
                at_ms: 0,
                inputs: Vec::new(),
            })
            .unwrap();
            turn.record(Message::text(Role::User, "seed".into()))
                .unwrap();
            let (name, profile) = ("child".into(), "fixture".into());
            turn.log(Record::Child {
                dispatch: None,
                name,
                profile,
            })
            .unwrap();
            let owner = crate::owner::Session::new(
                path.join("agents/child"),
                tmp.path().join("sessions"),
                clock.clone(),
            );
            let work = owner.fixture_child();
            let (owner, interval) = (work.0.clone(), work.1);
            let running = Running {
                owner,
                interval,
                reported: false,
                stopped: false,
            };
            turn.agents.running.insert("child".into(), running);
            commands.push("new user input").unwrap();
            // Without the early end, this wait runs until the child ends. The
            // watchdog ends the child after the hang bound, so a regression fails
            // instead of hanging.
            let (stop, stopped) = mpsc::channel::<()>();
            let dog = {
                let work = work.clone();
                std::thread::spawn(move || {
                    if stopped.recv_timeout(lh_testkit::HANG)
                        == Err(mpsc::RecvTimeoutError::Timeout)
                    {
                        work.0.finish_child(work.1, Ok(Outcome::Completed));
                    }
                })
            };
            let call = agent("fixture-wait", r#"{"wait":["child"]}"#.into());
            let tool_calls = vec![call.clone()];
            turn.record(Message {
                tool_calls,
                ..Message::text(Role::Assistant, String::new())
            })
            .unwrap();
            let engine = engine(lh_engine::settings::EngineSettings::of(&cfg));
            engine
                .batch(&mut turn, &mut lh_engine::Run::default(), &[call], &[])
                .unwrap();
            let report = turn.session.history.messages.last().unwrap();
            assert_eq!(report.role, Role::Tool);
            assert!(
                report
                    .content
                    .as_ref()
                    .unwrap()
                    .contains("child (fixture): running")
            );
            assert!(
                work.0.child_running(work.1),
                "the wait ends, the child does not"
            );
            let mut pending = turn.session.history.inputs.pending();
            let kept = pending.any(|input| input.text.as_ref() == "new user input");
            assert!(kept, "waiting does not consume admission");
            work.0.finish_child(work.1, Ok(Outcome::Completed));
            drop(stop);
            lh_testkit::joined(dog);
        })
    }

    #[test]
    fn new_and_reloaded_children_inherit_the_parent_variables_not_the_runtime_environment() {
        let tmp = tempdir();
        let path = tmp.path().join("config.json");
        let mut file = json!({
            "default": "parent",
            "profiles": {
                "parent": {"endpoint":"http://127.0.0.1:1/model", "model":"parent",
                    "agents":["child"], "environment": ["/unused/config-launcher"]},
                "child": {"endpoint":"http://127.0.0.1:1/model", "model":"child"}
            }
        });
        write(&path, file.clone());
        let mut parent = Config::load(&path, None).unwrap();
        parent.variables = Arc::new(Variables::new(vec![
            ("PATH".into(), "/parent/bin".into()),
            ("SSH_AUTH_SOCK".into(), "/parent/agent".into()),
        ]));
        let environment = Argv::try_from(vec!["/saved/launcher".into(), "-c".into()]).unwrap();
        let child_path = tmp.path().join("child");
        let child = configuration(&parent, &child_path, "child", &environment).unwrap();
        assert_eq!(child.profile.environment, environment);
        assert!(Arc::ptr_eq(&child.variables, &parent.variables));

        let (mut session, _) = Session::open(&child_path).unwrap();
        let header = Header {
            environment: environment.clone(),
            created_ms: 42,
        };
        session
            .start(header, crate::execution::frame(&child, &[]))
            .unwrap();
        let profile = "child".into();
        let settings = Settings {
            name: None,
            profile,
            effort: None,
            environment: None,
        };
        session.append(Record::Settings(settings)).unwrap();
        drop(session);

        // A changed profile really reloads, but neither its default launcher
        // nor the runtime's ambient variables may replace inherited context.
        file["profiles"]["child"]["model"] = json!("reloaded-child");
        write(&path, file);
        parent.variables = Arc::new(Variables::new(vec![
            ("PATH".into(), "/next-parent/bin".into()),
            ("VIRTUAL_ENV".into(), "/next-parent/venv".into()),
        ]));
        let changed_default = Argv::try_from(vec!["/different/launcher".into()]).unwrap();
        let resumed = configuration(&parent, &child_path, "child", &changed_default).unwrap();
        assert_eq!(resumed.profile.model, "reloaded-child");
        // A reloaded profile cannot replace the launcher the header recorded.
        assert_eq!(resumed.profile.environment, environment);
        let (header, _) = session::list::recorded(&child_path).unwrap();
        assert_eq!(header.environment, environment);
        assert!(Arc::ptr_eq(&resumed.variables, &parent.variables));
        assert!(!Arc::ptr_eq(&resumed.variables, &child.variables));
    }
}
