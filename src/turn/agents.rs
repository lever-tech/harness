//! The children a turn starts with `agent`: sessions of their own in the
//! parent's `agents` directory, each run on a thread of its own with its
//! profile's model, policy and MCP servers, in the parent's directory. A
//! message returns at once; `wait` reads how they stand from their logs, so
//! a child the user drives from another window reads the same.
use super::{AgentCall, Approve, Ask, Request, Sink, Task, Turn};
use crate::{
    cancel::{self, Flag},
    clock::Clock,
    conversation::{
        AgentAction, AgentArguments, CAPTURE_FAILED, Call, CallKind, Function, Message,
        OUTPUT_LIMIT, PROMPT_LIMIT, Role, Status, Tool,
    },
    error::{Error, Fact, Result},
    executor::Run,
    file::Open,
    mcp::Servers,
    session::{self, History, Outcome, Record},
};
use std::{
    collections::HashMap,
    io::{Read, Write},
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::ExitStatus,
    sync::{
        Arc,
        atomic::Ordering,
        mpsc::{self, Receiver, Sender},
    },
    thread::JoinHandle,
    time::Duration,
};

/// How often a wait looks again, in real time.
const TICK: Duration = Duration::from_millis(100);
/// A wait reads the logs of children another window drives every this
/// many looks: every few seconds.
const POLL: u32 = 20;

/// The children of one turn that run in this process.
pub(super) struct Agents {
    running: HashMap<String, Running>,
    /// Each child's MCP servers, kept between its turns until the parent's
    /// turn ends.
    servers: HashMap<String, Arc<Servers>>,
    /// Why a child's last turn here failed, where its log may not say.
    failed: HashMap<String, String>,
    /// A child's thread sends its name as its turn ends, to wake a wait.
    sender: Sender<String>,
    ended: Receiver<String>,
    /// A child needed an approval no one could give.
    pub(super) stuck: bool,
}
struct Running {
    flag: Arc<Flag>,
    thread: JoinHandle<Result<Outcome>>,
}
impl Default for Agents {
    fn default() -> Self {
        let (sender, ended) = mpsc::channel();
        Self {
            running: HashMap::new(),
            servers: HashMap::new(),
            failed: HashMap::new(),
            sender,
            ended,
            stuck: false,
        }
    }
}
impl Agents {
    /// Joins the children whose turns ended.
    fn reap(&mut self) {
        while self.ended.try_recv().is_ok() {}
        let ended: Vec<String> = (self.running.iter())
            .filter(|(_, running)| running.thread.is_finished())
            .map(|(name, _)| name.clone())
            .collect();
        for name in ended {
            self.join(&name);
        }
    }
    /// The children that still run here.
    fn live(&self) -> impl Iterator<Item = &String> {
        (self.running.iter())
            .filter(|(_, running)| !running.thread.is_finished())
            .map(|(name, _)| name)
    }
    fn join(&mut self, name: &str) {
        let Some(running) = self.running.remove(name) else {
            return;
        };
        let result = (running.thread.join()).unwrap_or_else(|_| Err(Error::new("ChildPanicked")));
        match result {
            Ok(Outcome::ApprovalRequired) => self.stuck = true,
            Err(error) if error.name() != "Cancelled" => {
                self.failed.insert(name.into(), error.to_string());
            }
            _ => {}
        }
    }
    /// Waits for every child here to end, unless `flag` stops the wait.
    pub(super) fn finish(&mut self, flag: &Flag) {
        while self.live().next().is_some() && cancel::check(flag).is_ok() {
            let _ = self.ended.recv_timeout(TICK);
        }
    }
    /// Stops every child, waits for each to end, and stops their servers.
    pub(super) fn stop(&mut self) {
        for running in self.running.values() {
            running.flag.store(true, Ordering::Relaxed);
        }
        let names: Vec<String> = self.running.keys().cloned().collect();
        for name in names {
            self.join(&name);
        }
        while self.ended.try_recv().is_ok() {}
        self.servers.clear();
    }
}
impl Drop for Agents {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Turn<'_, '_> {
    /// Where the child `name` keeps its session.
    fn child(&self, name: &str) -> PathBuf {
        self.path.join("agents").join(name)
    }
    /// The child `name` runs a turn, here or in another window.
    fn running(&self, name: &str) -> bool {
        self.agents.live().any(|live| live == name) || session::busy(&self.child(name))
    }
    /// The turn would end, but children still run: a `wait` for them, as
    /// if the model had called it, recorded. `None` when all are idle.
    pub(super) fn waiting(&mut self) -> Result<Option<Call>> {
        self.agents.reap();
        let names: Vec<String> = (self.session.history.children.keys())
            .filter(|name| self.running(name))
            .cloned()
            .collect();
        if names.is_empty() {
            return Ok(None);
        }
        let messages = &self.session.history.messages;
        let taken = |id: &str| (messages.iter()).any(|m| m.tool_calls.iter().any(|c| c.id == id));
        let id = (1..).map(|n| format!("lh-wait-{n}")).find(|id| !taken(id));
        let call = Call {
            id: id.unwrap(),
            kind: CallKind::Function,
            function: Function {
                name: "agent".into(),
                arguments: serde_json::json!({ "wait": names }).to_string(),
            },
        };
        self.record(Message {
            content: None,
            tool_calls: vec![call.clone()],
            ..Message::text(Role::Assistant, String::new())
        })?;
        Ok(Some(call))
    }
    /// The `agent` call `args` makes, checked against the children and the
    /// profiles this one may start; or why it cannot run.
    pub(super) fn agent_call(
        &self,
        id: &str,
        args: &AgentArguments,
        live: bool,
    ) -> std::result::Result<AgentCall, String> {
        let children = &self.session.history.children;
        let call = |action| AgentCall {
            tool_call_id: id.into(),
            action,
            description: args.description.clone(),
            output: args.output.clone(),
        };
        let known = |name: &String| match children.contains_key(name) {
            true => Ok(()),
            false => Err(
                match children.keys().cloned().collect::<Vec<_>>().as_slice() {
                    [] => format!("no child is named {name:?}: none has been started"),
                    names => format!(
                        "no child is named {name:?}; the children are {}",
                        names.join(", ")
                    ),
                },
            ),
        };
        let (name, profile, prompt, input) = match &args.action {
            AgentAction::Send {
                name,
                profile,
                prompt,
                input,
            } => (name, profile, prompt, input),
            AgentAction::Wait { names, timeout_s } => {
                if live {
                    names.iter().try_for_each(known)?;
                    if children.is_empty() {
                        return Err(
                            "no child has been started: there is nothing to wait for".into()
                        );
                    }
                }
                let names = match names.is_empty() {
                    true => children.keys().cloned().collect(),
                    false => names.clone(),
                };
                let timeout_s = *timeout_s;
                return Ok(call(AgentAction::Wait { names, timeout_s }));
            }
            AgentAction::Stop { name } => {
                if live {
                    known(name)?;
                }
                return Ok(call(args.action.clone()));
            }
        };
        let child = children.get(name);
        let send = |profile: Option<&String>, prompt: &str| {
            call(AgentAction::Send {
                name: name.clone(),
                profile: profile.cloned(),
                prompt: prompt.into(),
                input: input.clone(),
            })
        };
        let profile = profile.as_ref().or(child.map(|child| &child.profile));
        if !live {
            return Ok(send(profile, prompt));
        }
        // Names are exact in lh, but a case-folding disk stores both in one
        // directory: a child is never started under a name that folds to another.
        if child.is_none()
            && let Some(existing) = children.keys().find(|key| key.eq_ignore_ascii_case(name))
        {
            return Err(format!(
                "{name} differs only in case from {existing}: use {existing}, or another name"
            ));
        }
        let allowed = &self.cfg.profile.agents;
        let profiles = match allowed.as_slice() {
            [] => "no profile is available now".into(),
            names => format!("the profiles are {}", names.join(", ")),
        };
        let profile = match (profile, child) {
            (Some(given), Some(child)) if *given != child.profile => {
                return Err(format!(
                    "{name} runs profile {:?}: leave profile out",
                    child.profile
                ));
            }
            (Some(profile), _) => profile,
            (None, _) => {
                return Err(format!(
                    "{name} is a new child: give its profile; {profiles}"
                ));
            }
        };
        if !allowed.contains(profile) {
            return Err(format!(
                "profile {profile:?} cannot be started here; {profiles}"
            ));
        }
        if self.agents.live().any(|live| live == name) {
            return Err(format!(
                "{name} is still on its last message: wait for it, or stop it"
            ));
        }
        if session::busy(&self.child(name)) {
            return Err(format!(
                "{name} is busy: the user is talking to it in another window; wait for it"
            ));
        }
        let cap = self.cfg.profile.max_running_agents.0 as usize;
        if self.agents.live().count() >= cap {
            return Err(format!(
                "{} already running, the most this profile allows: wait for one first",
                plural(cap as u64, "child")
            ));
        }
        let Some(input) = input else {
            return Ok(send(Some(profile), prompt));
        };
        let opened = self.input(input)?;
        let over = || {
            format!(
                "input {input:?} makes the prompt over {} KiB",
                PROMPT_LIMIT / 1024
            )
        };
        if opened.bytes > (PROMPT_LIMIT - prompt.len()) as u64 {
            return Err(over());
        }
        let mut text = String::new();
        if (&*opened.file).read_to_string(&mut text).is_err() {
            return Err(format!("input {input:?} is not text"));
        }
        let prompt = format!("{prompt}\n\n{text}");
        if !crate::text::valid(&prompt, PROMPT_LIMIT) {
            return Err(over());
        }
        Ok(send(Some(profile), &prompt))
    }
    /// Run one `agent` call. What it gives is saved and read like a
    /// command's output. Returns why the batch stops.
    pub(super) fn agent(&mut self, call: &AgentCall) -> (Message, Option<Error>) {
        let id = call.tool_call_id.clone();
        let number = self.session.history.tool_index;
        let artifact = crate::conversation::artifact(number);
        let clock = self.client.clock().clone();
        let started = clock.now();
        let file =
            cancel::check(self.flag).and_then(|()| self.session.dir.file(&artifact, Open::New));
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
            } => self.send(name, profile.as_deref().unwrap_or_default(), prompt, &id),
            AgentAction::Wait { names, timeout_s } => self.wait(names, *timeout_s),
            AgentAction::Stop { name } => Ok(self.halt(name)),
        };
        let ended = |code: i32| (Status::Exited, None, Some(ExitStatus::from_raw(code << 8)));
        let (ended, text) = match given {
            Ok((text, failed)) => (ended(failed as i32), text),
            Err(error) if error.name() == "Cancelled" => {
                ((Status::Cancelled, None, None), String::new())
            }
            Err(error) => return self.failed(id, error),
        };
        let bytes = text.as_bytes();
        if file
            .write_all(&bytes[..bytes.len().min(OUTPUT_LIMIT)])
            .is_err()
        {
            return self.failed(id, Error::new(CAPTURE_FAILED));
        }
        let keep = self.cfg.profile.command_output_bytes.0 as usize;
        let mut run = Run::of(ended, bytes, (OUTPUT_LIMIT, keep));
        run.elapsed_ms = clock.since(started).as_millis() as u64;
        let limit = self.cfg.file.command_timeout_s.0;
        let (result, text) = run.report((call.output.as_deref(), limit), number, None);
        let stop = result.stop();
        (Message::tool(id, result, text), stop)
    }
    /// Start the child `name` on `prompt`, or give it its next message;
    /// what the model reads, and whether it failed.
    fn send(
        &mut self,
        name: &str,
        profile: &str,
        prompt: &str,
        call: &str,
    ) -> Result<(String, bool)> {
        let path = self.child(name);
        let config = &self.cfg.path;
        // A child goes on as its session began; a new one starts where its
        // parent's commands run.
        let cfg = match super::resume(config, &path, Some(profile), true) {
            Ok(Some(cfg)) => same_endpoint(&path, cfg),
            Ok(None) => crate::config::Config::load(config, Some(profile)).map(|mut cfg| {
                cfg.cwd.clone_from(&self.cwd);
                cfg.file.environment.clone_from(&self.environment);
                cfg
            }),
            Err(error) => Err(error),
        };
        let cfg = match cfg {
            Ok(cfg) => cfg,
            Err(error) => return Ok((format!("{name} could not start: {error}\n"), true)),
        };
        let origin = cfg.file.tracing.then(|| crate::session::Origin {
            turn: self.session.history.turns,
            tool_call_id: call.into(),
            parent_bytes: self.session.bytes(),
        });
        self.agents.reap();
        self.agents.failed.remove(name);
        // The parent's session holds its children's.
        crate::file::create_dir(&self.path.join("agents"))?;
        let clock = self.client.clock().clone();
        let servers = (self.agents.servers.entry(name.into()))
            .or_insert_with(|| Arc::new(Servers::new(clock.clone())))
            .clone();
        let flag = Arc::new(Flag::new(false));
        let ask = self.sink.ask.clone();
        let (sender, label, prompt) = (
            self.agents.sender.clone(),
            name.to_owned(),
            prompt.to_owned(),
        );
        let child = flag.clone();
        let sessions = self.sink.sessions.map(Path::to_owned);
        let thread = std::thread::Builder::new()
            .name(format!("agent {name}"))
            .spawn(move || {
                let result = run(
                    &cfg,
                    &path,
                    sessions.as_deref(),
                    &prompt,
                    (&label, ask, origin),
                    &servers,
                    &child,
                    &clock,
                );
                let _ = sender.send(label);
                result
            })?;
        let running = Running { flag, thread };
        self.agents.running.insert(name.into(), running);
        // Logged once the thread runs: a child that never started has no record.
        self.log(Record::Child {
            name: name.into(),
            profile: profile.into(),
        })?;
        let text = format!(
            "{name} ({profile}) is on it; {{\"wait\": [\"{name}\"]}} waits for its answer\n"
        );
        Ok((text, false))
    }
    /// Wait until `names` are idle, for at most `timeout_s`: how each
    /// stands. Never fails for a child; a cancel stops the wait.
    fn wait(&mut self, names: &[String], timeout_s: Option<u32>) -> Result<(String, bool)> {
        let clock = self.client.clock().clone();
        let deadline = timeout_s.map(|s| clock.now() + Duration::from_secs(s.into()));
        let (mut looks, mut external) = (0, false);
        loop {
            self.agents.reap();
            cancel::check(self.flag)?;
            // A child another window drives is read from its log, now and then.
            if looks % POLL == 0 {
                external = (names.iter()).any(|name| {
                    !self.agents.running.contains_key(name) && session::busy(&self.child(name))
                });
            }
            let here = names
                .iter()
                .any(|name| self.agents.running.contains_key(name));
            if !here && !external {
                break;
            }
            if deadline.is_some_and(|deadline| clock.now() >= deadline) {
                break;
            }
            looks += 1;
            let _ = self.agents.ended.recv_timeout(TICK);
        }
        let sections = (names.iter())
            .map(|name| self.section(name))
            .collect::<Result<Vec<_>>>()?;
        Ok((sections.join("\n\n") + "\n", false))
    }
    /// How the child `name` stands, in a line, then its last answer when it
    /// is idle.
    fn section(&self, name: &str) -> Result<String> {
        let path = self.child(name);
        let Some(child) = self.session.history.children.get(name) else {
            return Err(Error::new("UnknownChild").with(Fact::Detail("child", name.into())));
        };
        let head = format!("{name} ({})", child.profile);
        let here = self.agents.running.contains_key(name);
        // A child that just started may not have written its log yet.
        let history = match session::history(&path, &Flag::new(false)) {
            Ok(history) => history,
            Err(_) if here => return Ok(format!("{head}: running")),
            Err(error) if error.name() == "FileNotFound" => {
                return Ok(format!("{head}: not started"));
            }
            Err(error) => return Ok(format!("{head}: unreadable: {error}")),
        };
        let busy = here || session::busy(&path);
        let reopen = crate::text::shell_word(&session::argument(self.sink.sessions, &path));
        let state = match (&history.ended, self.agents.failed.get(name)) {
            _ if here => "running".into(),
            _ if busy => "running in another window".into(),
            (_, Some(why)) => format!("failed: {why}"),
            _ if history.open => "interrupted".into(),
            (Some(Ok(Outcome::Completed)), _) => "done".into(),
            (Some(Ok(Outcome::ApprovalRequired)), _) => {
                format!("needs approval: the user can give it in `lh --session {reopen}`")
            }
            (Some(Err(error)), _) if error == "Cancelled" => "stopped".into(),
            (Some(Err(error)), _) => format!("failed: {error}"),
            (None, _) => "not started".into(),
        };
        let mut parts = vec![state, plural(history.turns, "turn")];
        let mut cost = history.usage.clone();
        cost.spent(&session::spent(&path, &Flag::new(false)));
        parts.extend(cost.cost());
        if busy && let Some(command) = current(&history) {
            parts.push(format!("now: {}", crate::text::prefix(&command, 200)));
        }
        let typed = history.turns.saturating_sub(child.sent);
        if typed > 0 {
            parts.push(format!("the user sent it {}", plural(typed, "message")));
        }
        let mut section = format!("{head}: {}", parts.join(" · "));
        let reply = (history.messages.last())
            .filter(|message| message.role == Role::Assistant && !busy)
            .and_then(|message| message.content.as_deref());
        if let Some(reply) = reply.filter(|reply| !reply.is_empty()) {
            section = section + "\n" + reply;
        }
        Ok(section)
    }
    /// Stop the child `name`'s turn; what the model reads, and whether it
    /// failed.
    fn halt(&mut self, name: &str) -> (String, bool) {
        self.agents.reap();
        if let Some(running) = self.agents.running.get(name) {
            running.flag.store(true, Ordering::Relaxed);
            self.agents.join(name);
            return (format!("{name} stopped\n"), false);
        }
        match session::busy(&self.child(name)) {
            true => (
                format!("{name} runs in another window; only the user can stop it there\n"),
                true,
            ),
            false => (format!("{name} is idle: nothing to stop\n"), false),
        }
    }
}

/// `cfg`, if the child at `path` still has its newest frame's endpoint. A
/// turn refuses another (`EndpointChanged`) until the change is applied, so a
/// child is not started for one either.
fn same_endpoint(path: &Path, cfg: crate::config::Config) -> Result<crate::config::Config> {
    let history = session::history(path, &Flag::new(false))?;
    let frame = history.frame.as_ref();
    if frame.is_some_and(|frame| frame.endpoint != cfg.profile.endpoint) {
        return Err(Error::new("EndpointChanged")
            .field("endpoint")
            .path(&cfg.path));
    }
    Ok(cfg)
}

/// The call a child runs now: the first without a result.
fn current(history: &History) -> Option<String> {
    let id = history.transcript.pending().front()?;
    let message = (history.messages.iter().rev()).find(|m| m.role == Role::Assistant)?;
    let call = message.tool_calls.iter().find(|call| call.id == *id)?;
    Some(match call.tool(true, true, true) {
        Ok(Tool::Shell(args)) => args.command,
        Ok(Tool::Mcp(args)) => crate::conversation::mcp_text(&args),
        Ok(Tool::Agent(args)) => crate::conversation::agent_text(&args.action),
        Err(_) => call.function.name.clone(),
    })
}

fn plural(count: u64, word: &str) -> String {
    let s = if count == 1 { "" } else { "s" };
    format!("{count} {word}{s}")
}

/// One turn of a child, on its own thread: nothing to show, and its
/// approvals, and its children's, go to the user labeled with its name.
#[allow(clippy::too_many_arguments)]
fn run(
    cfg: &crate::config::Config,
    path: &Path,
    sessions: Option<&Path>,
    prompt: &str,
    (label, ask, origin): (&str, Option<Arc<Ask>>, Option<crate::session::Origin>),
    servers: &Servers,
    flag: &Flag,
    clock: &Clock,
) -> Result<Outcome> {
    let mut emit = |_| Ok(());
    let mut approve =
        (ask.clone()).map(|ask| move |request: &Request, why: &str| ask(label, request, why, flag));
    let nested = ask.map(|ask| {
        let label = label.to_owned();
        Arc::new(
            move |sub: &str, request: &Request, why: &str, flag: &Flag| {
                ask(&format!("{label}/{sub}"), request, why, flag)
            },
        ) as Arc<Ask>
    });
    let mut sink = Sink {
        origin,
        emit: &mut emit,
        approve: approve.as_mut().map(|approve| approve as &mut Approve),
        servers,
        sessions,
        ask: nested,
        queued: None,
        seen: None,
    };
    let task = Task::Prompt(prompt.into());
    super::run(cfg, &task, path, None, &mut sink, flag, clock)
}
