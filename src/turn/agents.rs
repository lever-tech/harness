//! The children a turn starts with `agent`: sessions of their own in the
//! parent's `agents` directory, admitted through the host's same session
//! authority as directly opened views, with each child's profile and policy. A
//! message returns at once; `wait` reads how they stand from their logs, so
//! a child the user drives from another window reads the same.
use super::{AgentCall, ChildStart, Task, Turn, Work};
use crate::queue::Queue;
use lh_core::conversation::{
    AgentAction, AgentArguments, CAPTURE_FAILED, Call, CallKind, Function, Message, OUTPUT_LIMIT,
    PROMPT_LIMIT, Role, Status, Tool,
};
use lh_core::error::{Error, Fact, Result};
use lh_core::{history::History, record::Outcome, record::Record};
use lh_host::{
    cancel::{self, Flag},
    error::PathLabel,
    executor::Run,
    file::Open,
    session,
};
use std::{
    collections::HashMap,
    io::{Read, Seek, SeekFrom, Write},
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::ExitStatus,
    sync::{
        Arc,
        atomic::Ordering,
        mpsc::{self, Receiver, Sender},
    },
    time::Duration,
};

/// How often a wait looks again, in real time.
const TICK: Duration = Duration::from_millis(100);
/// A wait reads the logs of children another window drives every this
/// many looks: every few seconds.
const POLL: u32 = 20;

/// The turn retains work handles, not engines or MCP sets. The authority
/// publishes an outcome at session idle; no parent join is needed to publish it.
pub(super) struct Agents {
    running: HashMap<String, Running>,
    failed: HashMap<String, String>,
    link: Arc<Flag>,
    sender: Sender<String>,
    ended: Receiver<String>,
    pub(super) stuck: bool,
}
struct Running {
    work: Work,
    reported: bool,
}
impl Default for Agents {
    fn default() -> Self {
        let (sender, ended) = mpsc::channel();
        Self {
            running: HashMap::new(),
            failed: HashMap::new(),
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
            let Some(result) = running.work.outcome() else {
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
    fn live(&self) -> impl Iterator<Item = &String> {
        self.running
            .iter()
            .filter(|(_, running)| running.work.running())
            .map(|(name, _)| name)
    }
    pub(super) fn finish(&mut self, flag: &Flag) {
        while self.live().next().is_some() && cancel::check(flag).is_ok() {
            let _ = self.ended.recv_timeout(TICK);
            self.reap();
        }
        self.reap();
    }
    pub(super) fn stop(&mut self) {
        self.link.store(true, Ordering::Release);
        for running in self.running.values() {
            running.work.stop();
        }
        // Only the host reconciles sessions. No registry/machine lock is
        // held by this wait, and maintenance never joins an unfinished parent.
        while self.live().next().is_some() {
            let _ = self.ended.recv_timeout(TICK);
            self.reap();
        }
        self.reap();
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
        self.agents.live().any(|live| live == name) || session::locked(&self.child(name))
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
            AgentAction::Wait { names, timeout } => {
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
                let timeout = *timeout;
                return Ok(call(AgentAction::Wait { names, timeout }));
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
        if session::locked(&self.child(name)) {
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
        if !lh_core::text::valid(&prompt, PROMPT_LIMIT) {
            return Err(over());
        }
        Ok(send(Some(profile), &prompt))
    }
    /// Run one `agent` call. What it gives is saved and read like a
    /// command's output. Returns why the batch stops.
    pub(super) fn agent(&mut self, call: &AgentCall) -> (Message, Option<Error>) {
        let id = call.tool_call_id.clone();
        let number = self.session.history.tool_index;
        let artifact = lh_core::conversation::artifact(number);
        let clock = self.client.clock().clone();
        let started = clock.moment();
        let file = cancel::check(self.flag)
            .and_then(|()| self.session.journal.dir.file(&artifact, Open::New));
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
            AgentAction::Wait { names, timeout } => self.wait(names, *timeout),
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
        if file
            .write_all(&bytes[..bytes.len().min(OUTPUT_LIMIT)])
            .is_err()
        {
            return self.failed(id, Error::new(CAPTURE_FAILED));
        }
        let keep = self.cfg.profile.command_output_bytes.0 as usize;
        let mut run = Run::of(ended, bytes, (OUTPUT_LIMIT, keep));
        run.elapsed_ms = clock.since_moment(started);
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
        let cfg = configuration(self.cfg, &path, profile, &self.environment);
        let cfg = match cfg {
            Ok(cfg) => cfg,
            Err(error) => return Ok((format!("{name} could not start: {error}\n"), true)),
        };
        let origin = cfg.file.tracing.then(|| lh_core::trace::Origin {
            turn: self.session.history.turns,
            tool_call_id: call.into(),
            parent_bytes: self.session.bytes(),
        });
        self.agents.reap();
        self.agents.failed.remove(name);
        // The parent's session holds its children's.
        lh_host::file::create_dir(&self.path.join("agents"))?;
        let sender = self.agents.sender.clone();
        let label = name.to_owned();
        let on_end = Arc::new(move || {
            let _ = sender.send(label.clone());
        });
        let work = match (self.sink.spawn)(ChildStart {
            cfg,
            interactive: self.sink.approve.is_some(),
            path,
            task: Task::Prompt(prompt.into()),
            origin,
            label: name.into(),
            link: self.agents.link.clone(),
            on_end,
        }) {
            Ok(work) => work,
            Err(error) => return Ok((format!("{name} could not start: {error}\n"), true)),
        };
        self.agents.running.insert(
            name.into(),
            Running {
                work,
                reported: false,
            },
        );
        // Logged only after authority admission; a refused child has no record.
        self.log(Record::Child {
            name: name.into(),
            profile: profile.into(),
        })?;
        let text = format!(
            "{name} ({profile}) is on it; {{\"wait\": [\"{name}\"]}} waits for its answer\n"
        );
        Ok((text, false))
    }
    /// Wait until one of `names` is idle, for at most `timeout`: how each
    /// stands. One child's answer is enough to act on, so a wait that still
    /// has children running says which, and the model calls `wait` again when
    /// it wants theirs. Never fails for a child; a cancel stops the wait.
    fn wait(&mut self, names: &[String], timeout: Option<u32>) -> Result<(String, bool)> {
        let clock = self.client.clock().clone();
        let deadline = timeout.map(|s| clock.now() + Duration::from_secs(s.into()));
        let (mut looks, mut external) = (0, Vec::new());
        // Which children ran when the wait began: the ones whose finishing
        // ends it. A child that was done before the wait is read, not waited
        // on: it would end every wait at once.
        let mut started: Vec<bool> = Vec::new();
        let mut finished: Option<String> = None;
        loop {
            self.agents.reap();
            cancel::check(self.flag)?;
            // A child another window drives is read from its log, now and then.
            if looks % POLL == 0 {
                external = (names.iter())
                    .map(|name| {
                        !self
                            .agents
                            .running
                            .get(name)
                            .is_some_and(|running| running.work.running())
                            && session::locked(&self.child(name))
                    })
                    .collect();
            }
            let runs: Vec<bool> = (names.iter().zip(&external))
                .map(|(name, external)| {
                    *external
                        || self
                            .agents
                            .running
                            .get(name)
                            .is_some_and(|running| running.work.running())
                })
                .collect();
            if started.is_empty() {
                started = runs.clone();
            }
            if !runs.iter().any(|runs| *runs) {
                break;
            }
            // A child of the wait is done: the model reads it now, and calls
            // `wait` for the others when it wants them.
            if let Some(name) = (names.iter().zip(started.iter().zip(&runs)))
                .find(|(_, (started, runs))| **started && !**runs)
                .map(|(name, _)| name)
            {
                if (runs.iter()).any(|runs| *runs) {
                    finished = Some(name.clone());
                }
                break;
            }
            // A prompt the user sent goes in at once: the wait ends with how
            // the children stand, and they keep running.
            if self.sink.queued.is_some_and(Queue::waiting) {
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
        let mut text = sections.join("\n\n") + "\n";
        if let Some(name) = finished {
            let running: Vec<String> = (names.iter())
                .filter(|other| self.running(other))
                .map(|other| format!("\"{other}\""))
                .collect();
            let wait = format!("{{\"wait\": [{}]}}", running.join(", "));
            text =
                format!("{name} is done; the others still run: {wait} waits for them\n\n") + &text;
        }
        Ok((text, false))
    }
    /// How the child `name` stands, in a line, then its last answer when it
    /// is idle.
    fn section(&self, name: &str) -> Result<String> {
        let path = self.child(name);
        let Some(child) = self.session.history.children.get(name) else {
            return Err(Error::new("UnknownChild").with(Fact::Detail("child", name.into())));
        };
        let head = format!("{name} ({})", child.profile);
        let here = self
            .agents
            .running
            .get(name)
            .is_some_and(|running| running.work.running());
        // A child that just started may not have written its log yet.
        let history = match session::history(&path, &Flag::new(false)) {
            Ok(history) => history,
            Err(_) if here => return Ok(format!("{head}: running")),
            Err(error) if error.name() == Error::FILE_NOT_FOUND => {
                return Ok(format!("{head}: not started"));
            }
            Err(error) => return Ok(format!("{head}: unreadable: {error}")),
        };
        let busy = here || session::locked(&path);
        let reopen = lh_core::text::shell_word(&session::id::argument(self.sink.sessions, &path));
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
            parts.push(format!("now: {}", lh_core::text::prefix(&command, 200)));
        }
        if let Some(running) = self.agents.running.get(name)
            && let Some(since) = running.work.parent_end()
        {
            let typed = typed_since(&path, since)?;
            if typed > 0 {
                parts.push(format!("the user sent it {}", plural(typed, "message")));
            }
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
        if let Some(running) = self
            .agents
            .running
            .get(name)
            .filter(|running| running.work.running())
        {
            running.work.stop();
            while self
                .agents
                .running
                .get(name)
                .is_some_and(|running| running.work.running())
            {
                let _ = self.agents.ended.recv_timeout(TICK);
                self.agents.reap();
            }
            self.agents.reap();
            return (format!("{name} stopped\n"), false);
        }
        match session::locked(&self.child(name)) {
            true => (
                format!("{name} runs in another window; only the user can stop it there\n"),
                true,
            ),
            false => (format!("{name} is idle: nothing to stop\n"), false),
        }
    }
}

/// A child keeps the launcher it saved, or starts with its parent's.
/// Reloading its profile must not replace the parent's submitting variables
/// with the shared runtime's startup environment.
fn configuration(
    parent: &lh_host::config::Config,
    path: &Path,
    profile: &str,
    environment: &lh_core::argv::Argv,
) -> Result<lh_host::config::Config> {
    let mut cfg = match super::resume(&parent.path, path, Some(profile), true)? {
        Some(cfg) => same_endpoint(path, cfg)?,
        None => {
            let mut cfg = lh_host::config::Config::load(&parent.path, Some(profile))?;
            cfg.profile.environment.clone_from(environment);
            cfg
        }
    };
    cfg.variables = parent.variables.clone();
    // A child works under the same gate its parent does, and no config edit
    // can lift one the user did not lift here.
    cfg.auto = parent.auto;
    Ok(cfg)
}

/// `cfg`, if the child at `path` still has its newest frame's endpoint. A
/// turn refuses another (`EndpointChanged`) until the change is applied, so a
/// child is not started for one either.
fn same_endpoint(path: &Path, cfg: lh_host::config::Config) -> Result<lh_host::config::Config> {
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
        Ok(Tool::Mcp(args)) => lh_core::conversation::mcp_text(&args),
        Ok(Tool::Agent(args)) => lh_core::conversation::agent_text(&args.action),
        Err(_) => call.function.name.clone(),
    })
}

fn plural(count: u64, word: &str) -> String {
    let s = if count == 1 { "" } else { "s" };
    format!("{count} {word}{s}")
}

/// Count durable typed messages, not turns or the compacted active history.
/// The caller first loaded this same log through the strict session reader.
fn typed_since(path: &Path, since: u64) -> Result<u64> {
    const LIMIT: usize = 64 * 1024 * 1024;
    let mut file = std::fs::File::open(path.join(lh_host::session::LOG))?;
    file.seek(SeekFrom::Start(since))?;
    let mut bytes = Vec::new();
    file.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > LIMIT {
        return Err(Error::new("HistoryLimit"));
    }
    let mut typed = 0;
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        if !line.ends_with(b"\n") {
            break;
        }
        if let Record::Message { message } = lh_core::json::parse(line)?
            && message.role == Role::User
            && message.prompt.is_none()
        {
            typed += 1;
        }
    }
    Ok(typed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::argv::Argv;
    use lh_core::{record::Header, record::Settings};
    use lh_host::{clock::Clock, config::Config, executor::Variables, session::Session};
    use lh_testkit::{tempdir, write};
    use serde_json::json;

    #[test]
    fn typed_message_count_uses_durable_records_after_the_parent_prompt() {
        let tmp = tempdir();
        let mut bytes = Vec::new();
        let append = |bytes: &mut Vec<u8>, record: Record| {
            bytes.extend(serde_json::to_vec(&record).unwrap());
            bytes.push(b'\n');
        };
        for text in ["an older user message", "the parent's prompt"] {
            append(
                &mut bytes,
                Record::Message {
                    message: Message::text(Role::User, text.into()),
                },
            );
        }
        let since = bytes.len() as u64;
        append(&mut bytes, Record::Started { at_ms: 0 });
        for text in ["queued in the same turn", "queued\nmultiline input"] {
            append(
                &mut bytes,
                Record::Message {
                    message: Message::text(Role::User, text.into()),
                },
            );
        }
        for prompt in [
            lh_core::conversation::Prompt::Compact,
            lh_core::conversation::Prompt::Resume,
        ] {
            let mut message = Message::text(Role::User, "not typed input".into());
            message.prompt = Some(prompt);
            append(&mut bytes, Record::Message { message });
        }
        append(
            &mut bytes,
            Record::Edit {
                messages: vec![lh_core::record::Entry::New(Box::new(Message::text(
                    Role::User,
                    "history edit, not a Message record".into(),
                )))],
            },
        );
        append(
            &mut bytes,
            Record::Message {
                message: Message::text(Role::Assistant, "reply".into()),
            },
        );
        append(&mut bytes, Record::done(&Ok(Outcome::Completed), 0));
        // A concurrent append is not durable until its complete line exists.
        bytes.extend(br#"{"type":"message","message":{"role":"user","content":"partial"#);
        std::fs::write(tmp.path().join("conversation.jsonl"), bytes).unwrap();
        assert_eq!(typed_since(tmp.path(), since).unwrap(), 2);
    }

    #[test]
    fn parent_and_child_fetches_are_scrubbed_from_both_tools_after_child_reload() {
        use crate::turn::{Event, Sink};
        use lh_host::mcp::Servers;
        use lh_testkit::{Peer, call, chat, mcp_command, response};
        use std::ffi::OsStr;

        if !Path::new("/bin/sh").is_file() {
            eprintln!("skipping: /bin/sh is not available");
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
            "turn::tools::tests::environment_server",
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
        parent.variables = Arc::new(Variables::new(vec![
            ("HOME".into(), tmp.path().into()),
            ("XDG_CONFIG_HOME".into(), tmp.path().into()),
            ("XDG_STATE_HOME".into(), tmp.path().into()),
            ("XDG_CACHE_HOME".into(), tmp.path().into()),
            ("PATH".into(), "/bin:/usr/bin".into()),
            (
                "PARENT_HOLDER".into(),
                "synthetic-parent-context-key".into(),
            ),
            ("PARENT_ALIAS".into(), "synthetic-parent-context-key".into()),
            ("CHILD_HOLDER".into(), "synthetic-child-context-key".into()),
            ("CHILD_ALIAS".into(), "synthetic-child-context-key".into()),
            ("ORDINARY".into(), "kept".into()),
        ]));
        let clock = Clock::test(None);
        let flag = Flag::new(false);
        let servers = Servers::new(clock.clone());
        let check_tools = |cfg: &Config, session: &Path| {
            let host = crate::runtime::Host::new(Some(tmp.path()), clock.clone()).unwrap();
            let mut results = Vec::new();
            {
                let mut emit = |event| {
                    if let Event::Record(Record::Message { message }) = event
                        && message.role == Role::Tool
                    {
                        results.push(message);
                    }
                    Ok(())
                };
                let mut sink = Sink {
                    faulted: false,
                    warming: None,
                    origin: None,
                    spawn: host.spawn(),
                    live: None,
                    incarnation: None,
                    wake: None,
                    run: 0,
                    emit: &mut emit,
                    approve: None,
                    servers: &servers,
                    sessions: Some(tmp.path()),

                    queued: None,
                    seen: None,
                    done_at: None,
                    end: None,
                };
                let outcome = crate::turn::run(
                    cfg,
                    &Task::Prompt("go".into()),
                    session,
                    &mut None,
                    None,
                    &mut sink,
                    &flag,
                    &clock,
                )
                .unwrap();
                assert_eq!(outcome, Outcome::Completed);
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
        crate::turn::api_key(&parent, parent_key, &flag, &clock).unwrap();
        let child_path = tmp.path().join("child");
        let child =
            configuration(&parent, &child_path, "child", &parent.profile.environment).unwrap();
        assert!(Arc::ptr_eq(&parent.variables, &child.variables));
        assert!(
            child
                .variables
                .fetched(OsStr::new("synthetic-parent-context-key"))
        );
        // The child's turn fetches a different key; its tools must also hide
        // the parent's key under ordinary, explicitly passed names.
        check_tools(&child, &child_path);
        assert!(
            parent
                .variables
                .fetched(OsStr::new("synthetic-child-context-key"))
        );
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
        write(
            &path,
            lh_testkit::config(json!({
                "endpoint": "http://127.0.0.1:1/model", "model": "fixture"
            })),
        );
        let mut cfg = Config::load(&path, None).unwrap();
        cfg.variables = Arc::new(Variables::new(Vec::new()));
        let clock = lh_host::clock::Clock::test(None);
        let servers = lh_host::mcp::Servers::new(clock.clone());
        let queue = Queue::default();
        let flag = Flag::new(false);
        let mut emit = |_| Ok(());
        let mut sink = super::super::Sink {
            faulted: false,
            warming: None,
            origin: None,
            spawn: Arc::new(|_| Err(Error::new("UnexpectedChild"))),
            live: None,
            incarnation: None,
            wake: None,
            run: 0,
            emit: &mut emit,
            approve: None,
            servers: &servers,
            sessions: None,
            queued: Some(&queue),
            seen: None,
            done_at: None,
            end: None,
        };
        let seed = Task::Prompt("seed".into());
        let mut log = None;
        let mut turn = Turn::open(
            &cfg,
            &seed,
            &tmp.path().join("session"),
            &mut log,
            &mut sink,
            &flag,
            &clock,
        )
        .unwrap();
        turn.log(Record::Child {
            name: "child".into(),
            profile: "fixture".into(),
        })
        .unwrap();
        let work = Work::new();
        turn.agents.running.insert(
            "child".into(),
            Running {
                work: work.clone(),
                reported: false,
            },
        );
        queue.push("typed during the wait").unwrap();
        // Without the early end, this wait runs until the child ends. The
        // watchdog ends the child after the hang bound, so a regression fails
        // instead of hanging.
        let (stop, stopped) = mpsc::channel::<()>();
        let dog = {
            let work = work.clone();
            std::thread::spawn(move || {
                if stopped.recv_timeout(lh_testkit::HANG) == Err(mpsc::RecvTimeoutError::Timeout) {
                    work.finish(Ok(Outcome::Completed));
                }
            })
        };
        let (text, failed) = turn.wait(&["child".into()], None).unwrap();
        assert!(!failed);
        assert_eq!(text, "child (fixture): running\n");
        assert!(work.running(), "the wait ends, the child does not");
        assert_eq!(
            queue.claim().as_deref(),
            Some("typed during the wait"),
            "the prompt is still waiting for the turn's next pause"
        );
        work.finish(Ok(Outcome::Completed));
        drop(stop);
        lh_testkit::joined(dog);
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
        session
            .start(
                Header {
                    environment: environment.clone(),
                    created_ms: 42,
                },
                crate::turn::frame(&child, &[]),
            )
            .unwrap();
        session
            .append(Record::Settings(Settings {
                name: None,
                profile: "child".into(),
                effort: None,
                environment: None,
            }))
            .unwrap();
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
        // A reloaded profile names its own launcher, and the session keeps
        // the one its header recorded.
        assert_eq!(resumed.profile.environment.program, Path::new("bash"));
        let (header, _) = session::list::recorded(&child_path).unwrap();
        assert_eq!(header.environment, environment);
        assert!(Arc::ptr_eq(&resumed.variables, &parent.variables));
        assert!(!Arc::ptr_eq(&resumed.variables, &child.variables));
    }
}
