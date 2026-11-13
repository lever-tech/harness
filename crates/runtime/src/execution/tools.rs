//! Native execution of engine-approved tools: open what `load` names, discover allowed
//! MCP tools, run effects and capture their results.
use super::{AgentCall, McpCall, Turn};
use lh_core::conversation::{
    AgentArguments, Message, OUTPUT_LIMIT, SERVER_FAILED, Status, ToolResult,
};
use lh_core::{
    error::{Error, Result},
    media::Media,
};
#[cfg(test)]
use lh_engine::tools::Request;
use lh_host::{
    cancel::{self, Flag},
    executor::{self, Input, Run},
    file::Open,
    mcp::{self, Failure, Launch},
    media::{self, Store},
};
use serde_json::{Map, Value};
use std::{
    ffi::OsString,
    os::unix::process::ExitStatusExt,
    process::ExitStatus,
    sync::Arc,
    time::{Duration, Instant},
};

use lh_core::tool::ShellCall;
impl<'a, 'b: 'scope, 'scope> Turn<'a, 'b, 'scope> {
    /// What `load` `name` reads, opened: a stored output or an attachment in the
    /// session's directory, else `MOUNT/PATH`, a file under a mount, wherever the
    /// shell runs.
    pub(super) fn load(&self, name: &str) -> std::result::Result<Input, String> {
        let unreadable = |error: Error| format!("load \"{name}\" cannot be read: {}", error.name());
        let file = match lh_core::conversation::mounted(name) {
            Some((mount, path)) => {
                let root = (self
                    .cfg
                    .file
                    .mounts
                    .get(mount)
                    .filter(|mount| mount.model == lh_config::layer::ModelAccess::Read))
                .ok_or_else(|| format!("no mount is named \"{mount}\""))?;
                lh_host::file::regular(&root.dir.join(path)).map_err(unreadable)?
            }
            None => {
                let history = &self.session.history;
                let file = (history.load(name))
                    .ok_or_else(|| format!("nothing to load is named \"{name}\""))?;
                (self.session.journal.dir)
                    .file(&file, Open::Read)
                    .map_err(unreadable)?
            }
        };
        let bytes = (file.metadata())
            .map_err(|error| unreadable(Error::from(error)))?
            .len();
        Ok(Input {
            name: name.into(),
            bytes,
            file: Arc::new(file),
        })
    }
    /// The arguments `load` `name` holds: one JSON object, at most what an
    /// output may hold.
    fn arguments(&self, name: &str) -> std::result::Result<Map<String, Value>, String> {
        let input = self.load(name)?;
        let bytes = lh_host::file::read_all(&*input.file, OUTPUT_LIMIT)
            .map_err(|error| format!("load \"{name}\" cannot be read: {}", error.name()))?;
        match lh_core::json::strict(&bytes) {
            Ok(Value::Object(arguments)) => Ok(arguments),
            _ => Err(format!(
                "load \"{name}\" must hold the arguments as one JSON object"
            )),
        }
    }
    /// Owned execution data only, with no History, journal, view controller or callbacks.
    fn executor(&self, id: &str) -> Result<Executor<'scope>> {
        Ok(Executor {
            cfg: self.cfg.clone(),
            clock: self.clock.clone(),
            dir: lh_host::file::Directory::open(self.session.journal.dir.path())?,
            flag: self.flag.clone(),
            servers: self.channels.servers,
            number: self
                .session
                .history
                .call_artifact(id)
                .expect("durable allow"),
        })
    }
    pub(super) fn next_operation(&mut self) -> Result<u64> {
        self.operation = (self.operation.checked_add(1)).ok_or(Error::new("EffectIdLimit"))?;
        Ok(self.operation)
    }
    /// Starts `run` on the effect thread as the next effect; its end wakes the mailbox,
    /// if any.
    pub(super) fn task<T: Send + 'scope>(
        &self,
        run: impl FnOnce() -> T + Send + 'scope,
    ) -> Result<super::effects::Pending<T>> {
        let wake = self.channels.mailbox.as_ref().map(|m| m.effect_wake());
        self.effects.task(run, wake)
    }
    pub(super) fn start_shell(
        &mut self,
        call: &ShellCall,
    ) -> Result<std::result::Result<ToolEffect, String>> {
        let input = match call.load.as_deref().map(|name| self.load(name)).transpose() {
            Ok(input) => input,
            Err(why) => return Ok(Err(why)),
        };
        let call = call.clone();
        let mut executor = self.executor(&call.tool_call_id)?;
        let run = move || ToolCompletion::native(executor.execute(&call, input.as_ref()));
        Ok(Ok(self.task(run)?))
    }
    pub(super) fn start_mcp(
        &mut self,
        call: &McpCall,
    ) -> Result<std::result::Result<ToolEffect, String>> {
        let mut call = call.clone();
        if let Some(name) = &call.load {
            match self.arguments(name) {
                Ok(arguments) => call.arguments = Some(arguments),
                Err(why) => return Ok(Err(why)),
            }
        }
        let mut executor = self.executor(&call.tool_call_id)?;
        let effect = self.task(move || {
            let started = executor.clock.now();
            if let Some(why) = executor.unknown(&call) {
                let result = ToolResult {
                    error: Some("UnknownTool".into()),
                    ..ToolResult::new(Status::Failed)
                };
                return ToolCompletion::native((
                    Message::tool(call.tool_call_id.clone(), result, format!("not run: {why}")),
                    None,
                ));
            }
            let checking = executor.clock.since(started);
            ToolCompletion::native(executor.serve(&call, checking))
        })?;
        Ok(Ok(effect))
    }
    pub(super) fn start_child(
        &mut self,
        call: &AgentCall,
        finished: Option<&str>,
    ) -> Result<std::result::Result<ToolEffect, String>> {
        let args = AgentArguments {
            action: call.action.clone(),
            store: call.store.clone(),
        };
        let call = match self.agent_call(&call.tool_call_id, &args) {
            Ok(call) => call,
            Err(why) => return Ok(Err(why)),
        };
        let mut job = self.agent_job(&call)?;
        job.finished = finished.map(str::to_owned);
        Ok(Ok(self.task(move || job.run(&call))?))
    }
    /// A finished tool's result, after the session thread took its children.
    pub(super) fn tool_done(
        &mut self,
        completion: ToolCompletion,
    ) -> Result<(Message, Option<Error>)> {
        if let Some(agents) = completion.agents {
            self.agents = agents;
        }
        if let Some(child) = completion.spawned {
            self.log(lh_core::record::Record::Child {
                dispatch: Some(child.dispatch),
                name: child.name,
                profile: child.profile,
            })?;
        }
        let (mut message, error) = completion.result;
        let stops = error.is_some();
        let failure = error.or_else(|| {
            message
                .result
                .as_ref()
                .and_then(|result| result.error.as_deref())
                .map(|name| Error::new(lh_core::error::intern(name).unwrap_or("ToolFailed")))
        });
        let error = failure.map(|error| {
            // Generated failure explanations, never captured tool output.
            let error = if matches!(error.name(), "UnknownTool" | "ServerFailed") {
                let cause = message.content.as_deref().unwrap_or_default();
                error.with(lh_core::error::Fact::Detail(
                    "cause",
                    lh_core::diagnostic::line(cause, 1024),
                ))
            } else {
                error
            };
            let summary =
                lh_core::diagnostic::Diagnostic::of(&error, self.clock.wall_ms()).summary();
            message.content = Some(format!(
                "{summary}\n{}",
                message.content.take().unwrap_or_default()
            ));
            self.diagnose(error)
        });
        let stop = error.filter(|_| stops);
        Ok((message, stop))
    }
    #[cfg(test)]
    fn execute(&mut self, call: &ShellCall, input: Option<&Input>) -> (Message, Option<Error>) {
        self.executor(&call.tool_call_id)
            .unwrap()
            .execute(call, input)
    }
    /// What commands run with: the environment lh started with, whole.
    pub(super) fn variables(&self) -> Vec<(OsString, OsString)> {
        self.cfg.variables.as_slice().to_vec()
    }
}

pub(super) struct ToolCompletion {
    pub(crate) result: (Message, Option<Error>),
    pub(crate) agents: Option<super::agents::Agents>,
    pub(crate) spawned: Option<super::agents::Spawned>,
}
impl ToolCompletion {
    fn native(result: (Message, Option<Error>)) -> Self {
        Self {
            result,
            agents: None,
            spawned: None,
        }
    }
}
pub(super) type ToolEffect = super::effects::Pending<ToolCompletion>;
/// Profile filtering borrows the one immutable server catalog, so it never mutates a
/// shared catalog or copies descriptions and schemas.
fn visible<'a>(
    cfg: &'a lh_host::config::Config,
    server: &'a str,
    tools: &'a [mcp::Tool],
) -> impl Iterator<Item = &'a mcp::Tool> {
    tools
        .iter()
        .filter(move |tool| cfg.profile.shows(server, &tool.name))
}

struct Executor<'a> {
    cfg: lh_host::config::Config,
    dir: lh_host::file::Directory,
    flag: super::ActiveFlag<'a>,
    clock: lh_host::clock::Clock,
    servers: &'a lh_host::mcp::Servers,
    number: usize,
}
impl Executor<'_> {
    /// How the server of `call` starts: in the config's directory, with the commands'
    /// variables.
    fn launch<'c>(&'c self, call: &'c McpCall) -> Launch<'c> {
        Launch {
            program: &call.program,
            args: &call.args,
            environment: self.cfg.variables.as_slice().to_vec(),
            directory: self.cfg.path.parent(),
            logs: Some(&self.dir),
        }
    }
    /// The shared catalog of `call`'s server, as listed before unless `fresh`; callers inspect
    /// only its borrowed visible definitions.
    fn tools(
        &self,
        call: &McpCall,
        fresh: bool,
        until: (Instant, &Flag),
    ) -> std::result::Result<Arc<mcp::Catalog>, Failure> {
        let (server, launch) = (&call.server, self.launch(call));
        self.servers.tools(server, &launch, fresh, until)
    }
    /// Why `call` names a tool its server does not list, if it does. A server that cannot
    /// list its tools, or lists more than lh keeps, is no evidence against the call: it
    /// runs, and says why itself. A cancelled call says nothing, because the policy step
    /// stops the batch.
    fn unknown(&self, call: &McpCall) -> Option<String> {
        let tool = call.tool.as_deref()?;
        let clock = &self.clock;
        let deadline = clock.now() + Duration::from_secs(call.timeout.into());
        let server = &call.server;
        match self.tools(call, false, (deadline, &self.flag)) {
            Ok(catalog) if visible(&self.cfg, server, &catalog.tools).any(|t| t.name == tool) => {
                None
            }
            // A catalog that left tools out is no evidence either: a name it
            // does not hold may be one of those, so the call goes out.
            Ok(catalog) if catalog.dropped > 0 => None,
            Ok(_) => Some(format!(
                "server {server:?} has no tool {tool:?}; list them with {{\"server\":{server:?}}}"
            )),
            Err(_) => None,
        }
    }
    /// Runs one `mcp` call: list, describe, or call, in what is left of the time limit after
    /// `checking` its tool. What it gives is saved and read like a command's output, and a tool's
    /// error reads like exit 1. It answers why the batch stops.
    fn serve(&mut self, call: &McpCall, checking: Duration) -> (Message, Option<Error>) {
        let id = call.tool_call_id.clone();
        let number = self.number;
        let artifact = lh_core::conversation::artifact(number);
        let clock = self.clock.clone();
        let started = clock.now();
        let limit = Duration::from_secs(call.timeout.into());
        let deadline = started + limit.saturating_sub(checking);
        let until = (deadline, &*self.flag);
        let file = cancel::check(&self.flag).and_then(|()| self.dir.file(&artifact, Open::New));
        // Its policy record expects it to run: a cancel from here on fails it.
        let mut file = match file {
            Ok(file) => file,
            Err(error) => return self.failed(id, error),
        };
        let server = &call.server;
        let given = match (&call.tool, &call.arguments) {
            (None, _) => self.tools(call, true, until).map(|catalog| {
                (
                    mcp::listing(visible(&self.cfg, server, &catalog.tools), catalog.dropped),
                    false,
                )
            }),
            (Some(tool), None) => self.tools(call, false, until).map(|catalog| {
                match visible(&self.cfg, server, &catalog.tools).find(|t| t.name == *tool) {
                    Some(tool) => (mcp::describe(tool), false),
                    // A catalog that left tools out holds no schema for one
                    // it never kept: the call, not the description, decides.
                    None => match catalog.dropped {
                        0 => (
                            format!("server {server:?} no longer lists tool {tool:?}\n"),
                            true,
                        ),
                        dropped => (
                            format!(
                                "server {server:?} lists more tools than lh keeps ({dropped} \
                                 left out), so tool {tool:?} has no description here; call it \
                                 with arguments\n"
                            ),
                            true,
                        ),
                    },
                }
            }),
            (Some(tool), Some(arguments)) => {
                let launch = self.launch(call);
                (self.servers.call(server, &launch, (tool, arguments), until))
                    .map(|result| mcp::content(&result))
            }
        };
        let bytes = match &given {
            Ok((text, _)) => text.as_bytes(),
            Err(Failure::Oversized(bytes)) => bytes.as_slice(),
            Err(_) => b"",
        };
        let exit = |code: i32| Some(ExitStatus::from_raw(code << 8));
        let (ended, note) = match &given {
            Ok((_, false)) => ((Status::Exited, None, exit(0)), None),
            Ok((_, true)) => ((Status::Exited, None, exit(1)), None),
            Err(Failure::Timeout) => ((Status::Timeout, None, None), None),
            Err(Failure::Cancelled) => ((Status::Cancelled, None, None), None),
            // Its answer was past the limit lh keeps: the start is saved, and
            // the server is still running, so the headline alone would say
            // something was stopped that never was.
            Err(Failure::Oversized(_)) => (
                (Status::Limit, Some("OutputLimit"), None),
                Some(format!(
                    "its answer was past the {} MiB lh keeps: the start is saved, and the \
                     rest was skipped; the server is still running",
                    OUTPUT_LIMIT / (1024 * 1024)
                )),
            ),
            Err(Failure::Incompatible(kind)) => (
                (Status::Failed, Some(SERVER_FAILED), None),
                Some(format!("server {server:?}: {}", kind.message())),
            ),
            Err(Failure::Failed(why)) => (
                (Status::Failed, Some(SERVER_FAILED), None),
                Some(format!("server {server:?}: {why}")),
            ),
        };
        let keep = self.cfg.profile.command_output_bytes.0 as usize;
        let mut run = match executor::capture(&mut file, ended, bytes, keep) {
            Ok(run) => run,
            Err(error) => return self.failed(id, error),
        };
        run.elapsed_ms = (clock.since(started) + checking).as_millis() as u64;
        let (result, text) = run.report(
            (call.store.as_deref(), call.timeout),
            number,
            note.as_deref(),
        );
        let stop = result.stop();
        (Message::tool(id, result, text), stop)
    }
    pub(super) fn failed(&self, id: String, error: Error) -> (Message, Option<Error>) {
        executor::output_failed(&self.dir, self.number, id, error)
    }
    /// Runs one call, turning a harness error into a `failed` result with the artifact if the
    /// file was made, and answers why the batch stops.
    fn execute(&mut self, call: &ShellCall, input: Option<&Input>) -> (Message, Option<Error>) {
        let id = call.tool_call_id.clone();
        let artifact = lh_core::conversation::artifact(self.number);
        let variables = &self.variables()[..];
        let (dir, flag) = (&self.dir, &self.flag);
        let clock = &self.clock;
        let mut stdout = Vec::new();
        let run = cancel::check(flag)
            .and_then(|()| dir.file(&artifact, Open::New))
            .and_then(|mut file| {
                let keep = self.cfg.profile.command_output_bytes.0 as usize;
                let bounds = (OUTPUT_LIMIT, keep);
                if call.command.is_none() {
                    let input = input.expect("a direct read has load");
                    executor::read(&input.file, &mut file, &mut stdout, call.view, keep, flag)
                } else {
                    let call = (call, input.map(|input| &*input.file));
                    executor::execute(call, variables, &mut file, &mut stdout, bounds, flag, clock)
                }
            })
            .and_then(|run| match call.view {
                true => self.attach(&run, &stdout).map(|file| (run, Some(file))),
                false => Ok((run, None)),
            });
        match run {
            Ok((run, file)) => {
                let note = file.as_ref().map(|file| match file {
                    Ok(media) => format!("attached: {}", media.label()),
                    Err(why) => format!("no file attached: {why}{}", start(&stdout)),
                });
                let number = self.number;
                let (mut result, text) = run.report(
                    (call.store.as_deref(), call.timeout),
                    number,
                    note.as_deref(),
                );
                // A command that succeeded keeps why it gave no file.
                if result.status == Status::Exited && result.exit_code == Some(0) {
                    result.error = file.as_ref().and_then(|f| f.as_ref().err()).cloned();
                }
                let error = result.stop();
                let mut message = Message::tool(id, result, text);
                message.files.extend(file.and_then(std::result::Result::ok));
                (message, error)
            }
            // Its policy record expects it to run: a cancel before the spawn
            // fails it.
            Err(error) => self.failed(id, error),
        }
    }
    /// The file a view call wrote to stdout, stored before its record, or why there is none.
    fn attach(&self, run: &Run, stdout: &[u8]) -> Result<std::result::Result<Media, String>> {
        let why = match (run.status, run.exit.and_then(|e| e.code())) {
            (Status::Exited, Some(0)) if stdout.is_empty() => "stdout was empty".into(),
            (Status::Exited, Some(0)) => {
                match media::detect(stdout, &self.cfg.profile.media, "stdout") {
                    Ok(media) => {
                        media.store(&self.dir, stdout)?;
                        return Ok(Ok(media));
                    }
                    Err(why) => why,
                }
            }
            (Status::Exited, _) => "the command failed".into(),
            (Status::Timeout, _) => "the command timed out".into(),
            _ => "the command stopped".into(),
        };
        Ok(Err(why))
    }
    /// What commands run with: the environment lh started with, whole.
    pub(super) fn variables(&self) -> Vec<(OsString, OsString)> {
        self.cfg.variables.as_slice().to_vec()
    }
}

/// How much of a refused file's stdout the model reads.
const STDOUT_SLICE: usize = 4096;
/// How a refused file starts, so the model sees what went wrong: a command may print its
/// error to stdout.
fn start(stdout: &[u8]) -> String {
    match stdout.len() {
        0 => String::new(),
        _ => format!(
            "; it starts \"{}\"",
            stdout[..stdout.len().min(STDOUT_SLICE)].escape_ascii()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::super::Event;
    use super::*;
    use crate::test_support::without_shell;
    use lh_core::{conversation::AgentAction, policy::Action, record::Record};
    use serde_json::{Value, json};

    /// The shipped MCP fixture, run only by this test's absolute launcher.
    #[test]
    fn environment_server() {
        lh_testkit::mcp_server();
    }

    #[test]
    fn profile_visibility_borrows_the_shared_catalog_without_mutating_it() {
        use lh_testkit::{config, tempdir, write};
        let tmp = tempdir();
        let path = tmp.path().join("config.json");
        let profile = |offered: &str| {
            let fake = json!({"fake": {"command": ["/nonexistent/server"]}});
            let endpoint = "http://127.0.0.1:1/model";
            let fields = json!({"endpoint": endpoint, "model": "fixture", "mcp": [offered], "mcp_servers": fake});
            write(&path, config(fields));
            crate::test_support::loaded(&path, None)
        };
        let selected = profile("fake echo");
        let all = profile("fake");
        let tool = |name: &str| mcp::Tool {
            name: name.into(),
            description: format!("{name} description"),
            input_schema: json!({"type":"object","properties":{"input":{"type":"string"}}}),
            output_schema: Some(json!({"type":"object"})),
            schema_dropped: false,
        };
        let catalog = mcp::Catalog {
            tools: Arc::new([tool("echo"), tool("hidden")]),
            dropped: 0,
        };
        let shown: Vec<_> = visible(&selected, "fake", &catalog.tools).collect();
        assert_eq!(shown.len(), 1);
        assert!(std::ptr::eq(shown[0], &catalog.tools[0]));
        assert!(std::ptr::eq(
            &shown[0].input_schema,
            &catalog.tools[0].input_schema
        ));
        let listing = mcp::listing(visible(&selected, "fake", &catalog.tools), catalog.dropped);
        assert_eq!(listing, "echo: echo description\n");
        assert!(visible(&selected, "fake", &catalog.tools).all(|tool| tool.name != "hidden"));
        assert_eq!(visible(&all, "fake", &catalog.tools).count(), 2);
        let trimmed = "filtering one profile must not trim another's catalog";
        assert_eq!(catalog.tools.len(), 2, "{trimmed}");
    }

    #[test]
    fn shell_policy_and_reused_mcp_servers_get_each_submitting_environment_whole() {
        use crate::execution::{Fixture, Task};
        use lh_host::{clock::Clock, mcp::Servers};
        use lh_testkit::{config, mcp_command, tempdir, write};

        if without_shell() {
            return;
        }
        let tmp = tempdir();
        let clock = Clock::test(None);
        let servers = Servers::new(clock.clone());
        let received = tmp.path().join("received");
        let command = mcp_command(
            "execution::tools::tests::environment_server",
            &received,
            &tmp.path().join("clock"),
            "2025-06-18",
        );
        for view in ["a", "b"] {
            let policy = format!(
                r#"[ "$PATH" = /{view}/bin ] &&
                [ "$VIRTUAL_ENV" = /{view}/venv ] &&
                [ "$SSH_AUTH_SOCK" = /{view}/agent ] &&
                [ "$LH_TEST_TOKEN" = synthetic-tools-key-{view} ]"#
            );
            let path = tmp.path().join("config.json");
            write(
                &path,
                config(json!({
                    "endpoint": "http://127.0.0.1:1/model", "model": "fixture",
                    "api_key_command": "printf '%s' \"$LH_TEST_TOKEN\"",
                    "proxy_env": false,
                    "policy": {"shell": ["/bin/sh", "-c", policy]},
                    "mcp": ["fake"],
                    "mcp_servers": {"fake": {"command": command}}
                })),
            );
            let mut cfg = crate::test_support::loaded(&path, None);
            let homes = [
                "HOME",
                "XDG_CONFIG_HOME",
                "XDG_STATE_HOME",
                "XDG_CACHE_HOME",
            ];
            let mut variables: Vec<_> = homes.map(|name| (name.into(), tmp.path().into())).into();
            variables.extend(
                [
                    ("PATH", format!("/{view}/bin")),
                    ("VIRTUAL_ENV", format!("/{view}/venv")),
                    ("SSH_AUTH_SOCK", format!("/{view}/agent")),
                    ("OPENAI_API_KEY", format!("synthetic-provider-{view}")),
                    ("LINEAR_API_KEY", format!("synthetic-server-{view}")),
                    ("LH_TEST_TOKEN", format!("synthetic-tools-key-{view}")),
                    ("http_proxy", "http://proxy.invalid:1".into()),
                ]
                .map(|(name, value)| (name.into(), value.into())),
            );
            cfg.variables = Arc::new(executor::Variables::new(variables));
            let host = crate::Host::new(Some(tmp.path()), clock.clone()).unwrap();
            let mut emit = |_| Ok(());
            let mut sink = Fixture {
                registry: Some(host.registry.clone()),
                sessions: Some(tmp.path()),
                ..Fixture::new(&mut emit, &servers)
            };
            let task = Task::Prompt("go".into());
            let session = tmp.path().join(format!("session-{view}"));
            let flag = Flag::new(false);
            let mut log = crate::execution::NativeHost::default();
            std::thread::scope(|scope| {
                let effects = crate::execution::effects::Effects::new(scope).unwrap();
                let mut turn = Turn::fixture(
                    &cfg, &task, &session, &mut log, &mut sink, &flag, &clock, &effects,
                )
                .unwrap();
                use lh_core::conversation::{Call, Role};
                let request = shell(&turn, "printf '%s|%s' \"$PATH\" \"$VIRTUAL_ENV\"");
                let decided =
                    lh_engine::synthetic::decision(&engine(turn.cfg), &mut turn, &request);
                assert_eq!(decided.0, Some(Action::Allow), "view {view}");
                assert!(decided.2.is_none());
                let Request::Shell(shell) = request else {
                    unreachable!()
                };
                turn.record(Message::text(Role::User, "fixture".into()))
                    .unwrap();
                let mut assistant = Message::text(Role::Assistant, String::new());
                let arguments = json!({"command": shell.command}).to_string();
                assistant
                    .tool_calls
                    .push(Call::shell(shell.tool_call_id.clone(), arguments));
                turn.record(assistant).unwrap();
                turn.write(Record::Policy(lh_core::record::PolicyRecord {
                    layer: 0,
                    tool_call_id: shell.tool_call_id.clone(),
                    command: shell.command.clone(),
                    mcp: None,
                    agent: None,
                    decision: Some(Action::Allow),
                    rule: None,
                    why: None,
                    approval: None,
                    loads: Vec::new(),
                }))
                .unwrap();
                turn.session.sync_decisions().unwrap();
                let (message, stop) = turn.execute(&shell, None);
                assert!(stop.is_none());
                let result = message.result.unwrap();
                assert_eq!((result.status, result.exit_code), (Status::Exited, Some(0)));
                let text = message.content.unwrap();
                assert!(
                    text.contains(&format!("/{view}/bin|/{view}/venv")),
                    "{text}"
                );

                let server = cfg.file.mcp_servers.get("fake").unwrap();
                let lh_config::layer::McpTransport::Stdio(command) = &server.transport else {
                    panic!("stdio fixture");
                };
                let call = McpCall {
                    tool_call_id: "mcp".into(),
                    server: "fake".into(),
                    program: command.program.clone(),
                    args: command.args.clone(),
                    tool: Some("env".into()),
                    arguments: Some(serde_json::Map::new()),
                    load: None,
                    timeout: 60,
                    store: None,
                };
                let executor = turn.executor("shell").unwrap();
                let launch = executor.launch(&call);
                let until = (clock.now() + Duration::from_secs(60), &flag);
                let arguments = serde_json::Map::new();
                let result = servers
                    .call("fake", &launch, ("env", &arguments), until)
                    .unwrap();
                let (text, failed) = mcp::content(&result);
                assert!(!failed);
                let environment: Value = serde_json::from_str(&text).unwrap();
                for (name, value) in [
                    ("PATH", format!("/{view}/bin")),
                    ("VIRTUAL_ENV", format!("/{view}/venv")),
                    ("SSH_AUTH_SOCK", format!("/{view}/agent")),
                    ("LINEAR_API_KEY", format!("synthetic-server-{view}")),
                    ("OPENAI_API_KEY", format!("synthetic-provider-{view}")),
                    ("LH_TEST_TOKEN", format!("synthetic-tools-key-{view}")),
                    ("http_proxy", "http://proxy.invalid:1".into()),
                ] {
                    assert_eq!(environment[name], value, "{name}");
                }
            })
        }
        let received = std::fs::read_to_string(received).unwrap();
        let initialize =
            |line: &&str| serde_json::from_str::<Value>(line).unwrap()["method"] == "initialize";
        let restarted = "a changed launch environment restarts the MCP process";
        assert_eq!(
            received.lines().filter(initialize).count(),
            2,
            "{restarted}"
        );
    }

    #[test]
    fn a_cancel_after_the_policy_record_skips_the_call_and_the_log_loads() {
        use crate::execution::{self as turn, Fixture, Task};
        use lh_host::{clock::Clock, mcp::Servers};
        use lh_testkit::{Peer, call, chat, config, records, response, tempdir, write};
        use serde_json::json;
        use std::sync::atomic::Ordering;
        let mcp = json!({"index": 0, "id": "mcp", "type": "function",
            "function": {"name": "mcp", "arguments": r#"{"server":"fake"}"#}});
        for calls in [json!([call(0, "shell", "true")]), json!([mcp])] {
            let tmp = tempdir();
            let peer = Peer::start(vec![response(&chat(Some(calls)))]);
            let path = tmp.path().join("config.json");
            let endpoint = format!("{}/model", peer.url);
            let file = json!({"endpoint": endpoint, "model": "fixture", "allow_http": true,
                "policy": {"shell": {"true": "allow"}}, "mcp": ["fake"],
                "mcp_servers": {"fake": {"command": ["/nonexistent/server"]}}});
            write(&path, config(file));
            let cfg = crate::test_support::loaded(&path, None);
            // The user cancels as the call's policy record is shown, before
            // it runs.
            let flag = Flag::new(false);
            let mut emit = |event| {
                if let Event::Record(Record::Policy(_)) = event {
                    flag.store(true, Ordering::Relaxed);
                }
                Ok(())
            };
            let (clock, servers) = (Clock::test(None), Servers::new(Clock::test(None)));
            let host = crate::Host::new(Some(tmp.path()), clock.clone()).unwrap();
            let sink = &mut Fixture {
                registry: Some(host.registry.clone()),
                sessions: Some(tmp.path()),
                ..Fixture::new(&mut emit, &servers)
            };
            let session = tmp.path().join("session");
            let task = Task::Prompt("go".into());
            let mut native = turn::NativeHost::default();
            let outcome = turn::run_fixture(
                &cfg,
                &task,
                &session,
                &mut native,
                None,
                sink,
                &flag,
                &clock,
            );
            assert_eq!(outcome.err().map(|error| error.name()), Some("Cancelled"));
            lh_host::session::history(&session, &Flag::new(false)).unwrap();
            let log = records(&session.join("conversation.jsonl"));
            let result = log.iter().find_map(|r| r["message"]["result"].as_object());
            let result = result.unwrap();
            // Its allow stays durable; the result says it never ran.
            assert_eq!(
                (&result["status"], &result["reason"]),
                (&json!("skipped"), &json!("not_run"))
            );
        }
    }

    #[test]
    fn ten_model_steps_share_one_connection() {
        use crate::execution::{self as turn, Fixture, Task};
        use lh_host::{clock::Clock, mcp::Servers};
        use lh_testkit::{call, chat, config, read_request, tempdir, write};
        use serde_json::json;
        use std::{io::Write, net::TcpListener, thread};
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let endpoint = format!("http://{}/model", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
            for step in 0..10 {
                read_request(&mut socket);
                let body = chat((step < 9).then(|| json!([call(0, &format!("c{step}"), "true")])));
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                socket.write_all((head + &body).as_bytes()).unwrap();
            }
            listener.set_nonblocking(true).unwrap();
            listener.accept().err().map(|error| error.kind())
        });
        let tmp = tempdir();
        let path = tmp.path().join("config.json");
        let file = json!({"endpoint": endpoint, "model": "fixture", "allow_http": true,
            "policy": {"shell": {"true": "allow"}}});
        write(&path, config(file));
        let cfg = crate::test_support::loaded(&path, None);
        let flag = Flag::new(false);
        let mut emit = |_| Ok(());
        let (clock, servers) = (Clock::test(None), Servers::new(Clock::test(None)));
        let host = crate::Host::new(Some(tmp.path()), clock.clone()).unwrap();
        let sink = &mut Fixture {
            registry: Some(host.registry.clone()),
            sessions: Some(tmp.path()),
            ..Fixture::new(&mut emit, &servers)
        };
        let session = tmp.path().join("session");
        let task = Task::Prompt("go".into());
        let mut native = turn::NativeHost::default();
        let outcome = turn::run_fixture(
            &cfg,
            &task,
            &session,
            &mut native,
            None,
            sink,
            &flag,
            &clock,
        );
        assert_eq!(outcome.err().map(|error| error.name()), None);
        let again = server.join().unwrap();
        assert_eq!(
            again,
            Some(std::io::ErrorKind::WouldBlock),
            "a second connection"
        );
    }

    fn with_turn(
        tmp: &std::path::Path,
        file: Value,
        launcher: &str,
        check: impl FnOnce(&mut Turn),
    ) {
        use crate::execution::{Fixture, NativeHost, Task};
        use lh_host::{clock::Clock, mcp::Servers};
        let path = tmp.join("config.json");
        lh_testkit::write(&path, lh_testkit::config(file));
        let mut cfg = crate::test_support::loaded(&path, None);
        cfg.shell = Some(vec![launcher.into(), "-c".into()].try_into().unwrap());
        let clock = Clock::test(None);
        let servers = Servers::new(clock.clone());
        let host = crate::Host::new(Some(tmp), clock.clone()).unwrap();
        let mut emit = |_| Ok(());
        let mut sink = Fixture {
            registry: Some(host.registry.clone()),
            sessions: Some(tmp),
            ..Fixture::new(&mut emit, &servers)
        };
        let (task, flag) = (Task::Prompt("go".into()), Flag::new(false));
        let mut log = NativeHost::default();
        let session = tmp.join("session");
        std::thread::scope(|scope| {
            let effects = crate::execution::effects::Effects::new(scope).unwrap();
            let mut turn = Turn::fixture(
                &cfg, &task, &session, &mut log, &mut sink, &flag, &clock, &effects,
            )
            .unwrap();
            check(&mut turn);
        })
    }
    fn engine(cfg: &lh_host::config::Config) -> lh_engine::Engine {
        let settings = lh_engine::settings::EngineSettings::of(cfg);
        lh_engine::Engine::open(settings, lh_host::file::sha256, b"fixture")
    }
    fn shell(turn: &Turn, command: &str) -> Request {
        Request::Shell(ShellCall {
            tool_call_id: "shell".into(),
            command: Some(command.into()),
            shell: turn.shell.clone(),
            timeout: 60,
            load: None,
            store: None,
            view: false,
        })
    }

    #[test]
    fn program_rules_see_the_launcher_and_the_childs_name_and_prompt() {
        // This denies a command through `ssh`, and a message to `kid` saying `hi`.
        let judge = r#"read -r call; case "$call" in
            *'"shell":["ssh",'*|*'"name":"kid"'*'"prompt":"hi"'*) exit 2;; esac"#;
        let judge = json!(["/bin/sh", "-c", judge]);
        for (launcher, expected) in [("/bin/sh", Action::Allow), ("ssh", Action::Deny)] {
            let tmp = lh_testkit::tempdir();
            let file = json!({"endpoint": "http://127.0.0.1:1/model", "model": "fixture",
                "policy": {"shell": {".*": judge}, "agent": {".*": judge}}});
            with_turn(tmp.path(), file, launcher, |turn| {
                let request = shell(turn, "true");
                let engine = engine(turn.cfg);
                let decided = lh_engine::synthetic::decision(&engine, turn, &request);
                assert_eq!(decided.0, Some(expected), "{launcher}");
                // The launcher is every call's: through `ssh`, both are denied.
                for (prompt, expected) in [("hi", Action::Deny), ("hello", expected)] {
                    let (name, profile) = ("kid".into(), Some("fixture".into()));
                    let action = AgentAction::Send {
                        name,
                        profile,
                        prompt: prompt.into(),
                        load: None,
                    };
                    let send = AgentCall {
                        tool_call_id: "agent".into(),
                        action,
                        store: None,
                    };
                    let decided =
                        lh_engine::synthetic::decision(&engine, turn, &Request::Agent(send));
                    assert_eq!(decided.0, Some(expected), "{prompt}");
                }
            });
        }
    }

    #[test]
    fn direct_reads_share_artifacts_aliases_media_truncation_and_output_cap() {
        use lh_core::conversation::{Call, Role};
        let tmp = lh_testkit::tempdir();
        let root = tmp.path().join("data");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("plain"), "hello").unwrap();
        std::fs::create_dir(root.join("directory")).unwrap();
        let long = format!("HEAD\n{}\nTAIL\n", "middle".repeat(1500));
        std::fs::write(root.join("long"), &long).unwrap();
        let mut cap = std::fs::File::create(root.join("cap")).unwrap();
        std::io::copy(
            &mut std::io::Read::take(std::io::repeat(b'x'), OUTPUT_LIMIT as u64 + 1),
            &mut cap,
        )
        .unwrap();
        // A structural PNG, with the same deliberately synthetic chunks as media tests.
        let chunk = |kind: &[u8], bytes: &[u8]| {
            [
                &(bytes.len() as u32).to_be_bytes()[..],
                kind,
                bytes,
                &[0; 4],
            ]
            .concat()
        };
        let png = [
            b"\x89PNG\r\n\x1a\n".to_vec(),
            chunk(b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]),
            chunk(b"IDAT", b"x"),
            chunk(b"IEND", b""),
        ]
        .concat();
        std::fs::write(root.join("photo.png"), &png).unwrap();
        let file = json!({"endpoint":"http://127.0.0.1:1/model", "model":"fixture",
            "mounts":{"data":"data"}, "media":["image/png"], "command_output_bytes":1024,
            // If policy were consulted it would run this missing program and ask.
            "policy":{"shell":["/nonexistent/policy"]}});
        with_turn(tmp.path(), file, "/nonexistent/shell", |turn| {
            let mut user = Message::text(Role::User, "fixture".into());
            let mut image = media::detect(&png, &turn.cfg.profile.media, "fixture").unwrap();
            image.name = Some("attached.png".into());
            image.store(&turn.session.journal.dir, &png).unwrap();
            user.files.push(image);
            turn.record(user).unwrap();
            let arguments = [
                json!({"load":"data/plain"}),
                json!({"load":"data/plain", "store":"saved"}),
                json!({"load":"saved"}),
                json!({"load":"1"}),
                json!({"load":"data/photo.png", "view":true}),
                json!({"load":"attached.png", "view":true}),
                json!({"load":"data/long"}),
                json!({"load":"data/cap"}),
                json!({"load":"data/../plain"}),
                json!({"load":"data/photo.png", "view":false}),
                json!({"load":"data/absent"}),
                json!({"load":"data/directory"}),
            ];
            let calls: Vec<_> = arguments
                .into_iter()
                .enumerate()
                .map(|(n, arguments)| Call::shell(format!("c{n}"), arguments.to_string()))
                .collect();
            let mut assistant = Message::text(Role::Assistant, String::new());
            assistant.tool_calls = calls.clone();
            turn.record(assistant).unwrap();
            let engine = engine(turn.cfg);
            assert!(
                !engine
                    .batch(turn, &mut lh_engine::Run::default(), &calls, &[])
                    .unwrap()
            );
            let history = &turn.session.history;
            let result = |n| {
                history
                    .messages
                    .iter()
                    .find(|m| m.tool_call_id.as_deref() == Some(&format!("c{n}")))
                    .unwrap()
            };
            for n in [0, 2, 3] {
                assert_eq!(result(n).content.as_deref(), Some("exit 0\n\nhello"));
            }
            let stored = result(1).content.as_deref().unwrap();
            assert!(
                stored.contains("stored as \"saved\": 5 bytes, 0 lines"),
                "{stored}"
            );
            assert!(!stored.contains("hello"));
            for n in [4, 5] {
                assert_eq!(result(n).files.len(), 1);
                assert_eq!(result(n).files[0].bytes, png.len());
            }
            let truncated = result(6).content.as_deref().unwrap();
            assert!(truncated.contains("omitted; load \"6\""), "{truncated}");
            assert!(truncated.contains("HEAD") && truncated.contains("TAIL"));
            let artifact = history.load("6").unwrap();
            assert_eq!(
                std::fs::read_to_string(turn.session.journal.dir.path().join(artifact)).unwrap(),
                long
            );
            assert_eq!(result(7).result.as_ref().unwrap().status, Status::Limit);
            assert_eq!(
                result(7).result.as_ref().unwrap().output_bytes,
                OUTPUT_LIMIT
            );
            assert_eq!(
                std::fs::metadata(
                    turn.session
                        .journal
                        .dir
                        .path()
                        .join(history.load("7").unwrap())
                )
                .unwrap()
                .len(),
                OUTPUT_LIMIT as u64
            );
            assert!(
                result(8)
                    .content
                    .as_deref()
                    .unwrap()
                    .starts_with("not run:")
            );
            assert!(
                result(10)
                    .content
                    .as_deref()
                    .unwrap()
                    .contains("FileNotFound")
            );
            assert!(
                result(11)
                    .content
                    .as_deref()
                    .unwrap()
                    .contains("NotRegularFile")
            );
            assert!(
                history
                    .tail
                    .iter()
                    .filter_map(|r| match r {
                        Record::Policy(p) => Some(p),
                        _ => None,
                    })
                    .all(|p| p.rule.is_none() && p.why.is_none() && p.approval.is_none())
            );
        });
    }

    #[test]
    fn user_only_mounts_are_indistinguishable_from_missing_mounts_on_every_tool() {
        use lh_core::conversation::{AgentAction, AgentArguments};
        let tmp = lh_testkit::tempdir();
        std::fs::create_dir(tmp.path().join("private")).unwrap();
        std::fs::write(
            tmp.path().join("private/secret.md"),
            "---\ndescription: Secret skill.\n---\nsecret",
        )
        .unwrap();
        for mounts in [
            json!({"private":{"dir":"private","model":"none"}}),
            json!({}),
        ] {
            let file =
                json!({"endpoint":"http://127.0.0.1:1/model", "model":"fixture", "mounts":mounts});
            with_turn(tmp.path(), file, "/nonexistent/shell", |turn| {
                assert!(turn.cfg.prompts.mounts.is_empty());
                let frame = turn.session.history.frame.as_ref().unwrap();
                assert!(
                    !frame
                        .tools
                        .iter()
                        .any(|t| t.to_string().contains("Secret skill")
                            || t.to_string().contains("private"))
                );
                let Request::Shell(mut shell) = shell(turn, "cat") else {
                    unreachable!()
                };
                shell.load = Some("private/secret.md".into());
                let want = "no mount is named \"private\"";
                for command in [Some("cat".into()), None] {
                    shell.command = command;
                    assert_eq!(turn.start_shell(&shell).unwrap().err().unwrap(), want);
                }
                let mcp = McpCall {
                    tool_call_id: "mcp".into(),
                    server: "fake".into(),
                    program: "/nonexistent".into(),
                    args: vec![],
                    tool: Some("echo".into()),
                    arguments: None,
                    load: Some("private/secret.md".into()),
                    timeout: 60,
                    store: None,
                };
                assert_eq!(turn.start_mcp(&mcp).unwrap().err().unwrap(), want);
                let args = AgentArguments {
                    action: AgentAction::Send {
                        name: "kid".into(),
                        profile: Some("test".into()),
                        prompt: "go".into(),
                        load: Some("private/secret.md".into()),
                    },
                    store: None,
                };
                assert_eq!(turn.agent_call("agent", &args).err().unwrap(), want);
                assert!(
                    turn.load("private").is_err(),
                    "a mount directory cannot be loaded"
                );
            });
        }
    }

    #[test]
    fn a_refused_file_shows_how_it_starts() {
        assert_eq!(start(b""), "");
        assert_eq!(start(b"usage: x\n"), r#"; it starts "usage: x\n""#);
        assert_eq!(start(b"\x89PNG\r\n"), r#"; it starts "\x89PNG\r\n""#);
        let error = format!("error: {}", "x".repeat(STDOUT_SLICE));
        let expected = format!("; it starts \"{}\"", &error[..STDOUT_SLICE]);
        assert_eq!(start(error.as_bytes()), expected);
    }
}
