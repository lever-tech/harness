//! The tool calls of one reply: decode the batch, then decide, record, and run
//! or skip each call in order.
use super::{Event, Turn};
use crate::{
    cancel,
    conversation::{Call, Message, OUTPUT_LIMIT, Skip, Status, ToolResult},
    error::{Error, Result},
    executor::{self, Run, ShellCall},
    file::Open,
    media::{self, Media},
    policy::{self, Action, Approval},
    session::{self, PolicyRecord, Record},
};
use std::{ffi::OsString, path::Path};

impl Turn<'_, '_> {
    /// Returns true when an `ask` call without an approver ended the turn.
    /// A call that cannot run gets an `invalid` result that says why. After
    /// the first call that stops the batch, the rest are recorded as not
    /// executed.
    pub(super) fn batch(&mut self, calls: &[Call], replaced: &[(String, String)]) -> Result<bool> {
        // Check the entire immutable batch before consulting policy or spawning anything.
        let checked: Vec<_> = (calls.iter())
            .map(|call| {
                let why = replaced.iter().find(|(id, _)| *id == call.id);
                match why {
                    Some((_, why)) => Err(why.clone()),
                    None => self.prepare(call),
                }
            })
            .collect();
        let mut halt = None;
        for (call, checked) in calls.iter().zip(&checked) {
            let stop = match checked {
                Ok(shell) => self.call(shell, halt.is_none())?,
                Err(why) => {
                    let result = ToolResult::invalid(why);
                    let text = result.headline();
                    self.answer(Message::tool(call.id.clone(), result, text))?
                }
            };
            halt = halt.or(stop);
        }
        match halt {
            None => Ok(false),
            Some(error) if error.name() == "ApprovalRequired" => Ok(true),
            Some(error) => Err(error),
        }
    }
    /// The call to run, or why it cannot run.
    fn prepare(&self, call: &Call) -> std::result::Result<ShellCall, String> {
        let args = call.arguments(!self.cfg.profile.media.is_empty())?;
        Ok(ShellCall {
            tool_call_id: call.id.clone(),
            cwd: self.cfg.cwd.clone(),
            command: args.command,
            description: args.description,
            shell: self.shell.clone(),
            timeout_s: (args.timeout_s).unwrap_or(self.cfg.file.command_timeout_s.0),
            view: args.view,
        })
    }
    /// Decide, record, and run or skip one call. Returns why the batch stops.
    fn call(&mut self, call: &ShellCall, live: bool) -> Result<Option<Error>> {
        let (decision, approval, mut stop) = if live {
            self.decide(call)
        } else {
            (None, None, None)
        };
        let skip = policy::skip_reason(decision, approval)?;
        let record = Record::Policy(PolicyRecord {
            tool_call_id: call.tool_call_id.clone(),
            command: call.command.clone(),
            cwd: call.cwd.clone(),
            decision,
            approval,
        });
        // Persist the exact per-call decision before any process can start.
        self.session.append(record.clone())?;
        let shown = self.emit(Event::Record(record));
        let id = call.tool_call_id.clone();
        let message = match skip {
            Some(Skip::ApprovalRequired) => {
                stop = Some(shown.err().unwrap_or(Error::new("ApprovalRequired")));
                skipped(id, Skip::ApprovalRequired)
            }
            Some(reason) => {
                stop = stop.or(shown.err());
                skipped(id, reason)
            }
            None => {
                let (message, error) = self.execute(call);
                stop = error.or(stop).or(shown.err());
                message
            }
        };
        let answer = self.answer(message)?;
        Ok(stop.or(answer))
    }
    /// Record a call's result. Returns why the batch stops.
    fn answer(&mut self, message: Message) -> Result<Option<Error>> {
        match self.record(message) {
            Ok(()) => Ok(None),
            // Losing the UI must stop execution, but still reconcile the rest
            // of the immutable batch as not executed in the private log.
            Err(error) if !self.session.failed => Ok(Some(error)),
            Err(error) => Err(error),
        }
    }
    /// Policy, then the approver for `ask`. Returns why the batch stops.
    fn decide(&mut self, call: &ShellCall) -> (Option<Action>, Option<Approval>, Option<Error>) {
        let flag = self.flag;
        let (allow, deny) = (&self.cfg.file.allow, &self.cfg.file.deny);
        let decision =
            match cancel::check(flag).and_then(|()| policy::evaluate(&call.command, allow, deny)) {
                Ok(decision) => decision,
                Err(error) => return (None, None, Some(error)),
            };
        let approve = self.sink.approve.as_mut();
        let Some(approve) = approve.filter(|_| decision == Action::Ask) else {
            return (Some(decision), None, None);
        };
        let (approval, stop) = match approve(call).and_then(|c| cancel::check(flag).map(|()| c)) {
            Ok(Approval::Cancelled) => (Approval::Cancelled, Some(Error::new("Cancelled"))),
            Ok(choice) => (choice, None),
            Err(error) => (Approval::Cancelled, Some(error)),
        };
        (Some(decision), Some(approval), stop)
    }
    /// Run one call. A harness error becomes a `failed` result, with the
    /// artifact if the file was made. Returns why the batch stops.
    fn execute(&mut self, call: &ShellCall) -> (Message, Option<Error>) {
        let id = call.tool_call_id.clone();
        let artifact = session::artifact(self.session.history.tool_index);
        let (dir, environment, flag) = (&self.session.dir, &self.environment, self.flag);
        let clock = self.client.clock();
        let mut stdout = Vec::new();
        let run = cancel::check(flag)
            .and_then(|()| dir.file(&artifact, Open::New))
            .and_then(|mut file| {
                let keep = self.cfg.profile.command_output_bytes.0 as usize;
                let bounds = (OUTPUT_LIMIT, keep);
                executor::execute(
                    call,
                    environment,
                    &mut file,
                    &mut stdout,
                    bounds,
                    flag,
                    clock,
                )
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
                let (mut result, text) = run.report(call, &artifact, note.as_deref());
                // A command that succeeded keeps why it gave no file.
                if result.status == Status::Exited && result.exit_code == Some(0) {
                    result.error = file.as_ref().and_then(|f| f.as_ref().err()).cloned();
                }
                let error = result.stop();
                let mut message = Message::tool(id, result, text);
                message.files.extend(file.and_then(std::result::Result::ok));
                (message, error)
            }
            // Cancelled before anything was made: the call never ran.
            Err(error) if error.name() == "Cancelled" && self.claim_artifact().is_none() => {
                (skipped(id, Skip::NotRun), Some(error))
            }
            Err(error) => {
                let result = ToolResult {
                    artifact: self.claim_artifact(),
                    error: Some(error.name().into()),
                    ..ToolResult::new(Status::Failed)
                };
                let text = result.headline();
                (Message::tool(id, result, text), Some(error))
            }
        }
    }
    /// The file a view call wrote to stdout, stored before its record; or
    /// why there is none.
    fn attach(&self, run: &Run, stdout: &[u8]) -> Result<std::result::Result<Media, String>> {
        let why = match (run.status, run.exit.and_then(|e| e.code())) {
            (Status::Exited, Some(0)) if stdout.is_empty() => "stdout was empty".into(),
            (Status::Exited, Some(0)) => {
                match media::detect(stdout, &self.cfg.profile.media, "stdout") {
                    Ok(media) => {
                        media.store(&self.session.dir, stdout)?;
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
    /// The next artifact's name if its file exists.
    pub(super) fn claim_artifact(&self) -> Option<String> {
        let artifact = session::artifact(self.session.history.tool_index);
        self.session.dir.file(&artifact, Open::Read).ok()?;
        Some(artifact)
    }
}

/// How a refused file starts, so the model sees what went wrong.
fn start(stdout: &[u8]) -> String {
    match stdout.len() {
        0 => String::new(),
        _ => format!(
            "; it starts \"{}\"",
            stdout[..stdout.len().min(128)].escape_ascii()
        ),
    }
}

/// A call that did not run: what the model reads says why, and what to do.
fn skipped(id: String, reason: Skip) -> Message {
    let result = ToolResult::skipped(reason);
    let mut text = result.headline();
    let next = match reason {
        Skip::Denied => {
            "the user's policy forbids this command: do not work around it; \
                           tell the user if the task needs it"
        }
        Skip::Declined => "do not run it another way without asking the user",
        Skip::NotRun => "the turn stopped before this call ran",
        _ => "",
    };
    if !next.is_empty() {
        text = text + "\n" + next;
    }
    Message::tool(id, result, text)
}

/// Variables a model-run command never sees: shell startup files the harness
/// already accounts for by hand, credential-agent sockets and stores, and the
/// variable a command would inherit to reach a provider or a secret.
const STRIPPED: &[&str] = &[
    "BASH_ENV",
    "ENV",
    "LH_CONFIG",
    "LH_SESSION_DIR",
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "GPG_AGENT_INFO",
    "KRB5CCNAME",
    "KRB5_CONFIG",
    "NETRC",
    "GNUPGHOME",
];

/// The tools' environment, from `vars`: no `*_API_KEY`, proxy, credential
/// agent, or shell startup file, and no variable whose value is this turn's
/// key. Only these names go: a command can still read the user's files. It
/// gains `LH_SESSION_DIR` and `LH_CONFIG`, so a sub-agent can find both.
pub(crate) fn environment(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
    (session, config): (&Path, &Path),
    key: Option<&str>,
) -> Vec<(OsString, OsString)> {
    let strip = |name: &str| {
        let upper = name.to_ascii_uppercase();
        upper.ends_with("_API_KEY")
            || upper.ends_with("_PROXY")
            || (STRIPPED.iter()).any(|stripped| upper == *stripped)
    };
    let mut environment: Vec<_> = (vars.into_iter())
        .filter(|(name, value)| {
            !name.to_str().is_some_and(strip) && key.is_none_or(|key| value != key)
        })
        .collect();
    environment.push(("LH_SESSION_DIR".into(), session.as_os_str().into()));
    environment.push(("LH_CONFIG".into(), config.as_os_str().into()));
    environment
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The environment a command gets when the harness holds `name=value`.
    fn with_var(name: &str, value: &str, key: Option<&str>) -> Vec<(OsString, OsString)> {
        let vars = [("PATH".into(), "/bin".into()), (name.into(), value.into())];
        let paths = (Path::new("/tmp/session"), Path::new("/tmp/config.json"));
        environment(vars, paths, key)
    }

    fn has(environment: &[(OsString, OsString)], name: &str) -> bool {
        (environment.iter()).any(|(key, _)| key == name)
    }

    #[test]
    fn a_refused_file_shows_how_it_starts() {
        assert_eq!(start(b""), "");
        assert_eq!(start(b"usage: x\n"), r#"; it starts "usage: x\n""#);
        assert_eq!(start(b"\x89PNG\r\n"), r#"; it starts "\x89PNG\r\n""#);
        assert_eq!(
            start(&[b'x'; 200]),
            format!("; it starts \"{}\"", "x".repeat(128))
        );
    }

    #[test]
    fn the_shell_keeps_the_users_ordinary_variables_but_no_credential() {
        assert!(has(
            &with_var("LH_TEST_ORDINARY", "kept", None),
            "LH_TEST_ORDINARY"
        ));
        // A session's own directory and config: set by the harness, never
        // inherited.
        for name in ["LH_SESSION_DIR", "LH_CONFIG"] {
            let environment = with_var(name, "/tmp/hijack", None);
            assert_eq!(
                environment[environment.len() - 2..],
                [
                    ("LH_SESSION_DIR".into(), "/tmp/session".into()),
                    ("LH_CONFIG".into(), "/tmp/config.json".into())
                ]
            );
            assert!(
                !(environment.iter()).any(|(_, value)| value == "/tmp/hijack"),
                "{name} is the harness's, not the caller's"
            );
        }
        // Credential agents and stores, startup files a caller could point
        // at a command of its own, keys, and proxies, in any case.
        let others = ["OPENROUTER_API_KEY", "https_proxy", "HTTPS_PROXY"];
        for name in STRIPPED
            .iter()
            .chain(&others)
            .filter(|n| !n.starts_with("LH_"))
        {
            assert!(
                !has(&with_var(name, "x", None), name),
                "{name} must be stripped"
            );
        }
    }

    #[test]
    fn the_turns_own_key_value_is_stripped_whatever_holds_it() {
        let stripped = with_var("LH_TEST_KEY_HOLDER", "secret-value", Some("secret-value"));
        assert!(
            !has(&stripped, "LH_TEST_KEY_HOLDER"),
            "the value of the turn's key never reaches a command"
        );
        // Another value under that name is left alone.
        let untouched = with_var("LH_TEST_KEY_HOLDER", "secret-value", Some("another-value"));
        assert!(has(&untouched, "LH_TEST_KEY_HOLDER"));
    }
}
