//! The tool calls of one reply: decode the batch, then decide, record, and run
//! or skip each call in order.
use super::{Event, Turn};
use crate::{
    cancel,
    conversation::{Call, Message, OUTPUT_LIMIT, RUN_LIMIT, Status, ToolResult},
    error::{Error, Result},
    executor::{self, ShellCall},
    file::Open,
    policy::{self, Action, Approval, Decision},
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
        let checked: Vec<_> = (calls.iter().enumerate())
            .map(|(index, call)| {
                let why = replaced.iter().find(|(id, _)| *id == call.id);
                match why {
                    Some((_, why)) => Err(why.clone()),
                    None => self.prepare(index, call),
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
                    self.answer(&call.id, result, text)?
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
    fn prepare(&self, index: usize, call: &Call) -> std::result::Result<ShellCall, String> {
        if index >= RUN_LIMIT {
            return Err(format!("more than {RUN_LIMIT} calls in one reply"));
        }
        let args = call.arguments()?;
        Ok(ShellCall {
            tool_call_id: call.id.clone(),
            cwd: self.cfg.cwd.clone(),
            command: args.command,
            description: args.description,
            shell: self.shell.clone(),
            timeout_s: (args.timeout_s).unwrap_or(self.cfg.file.command_timeout_s.0),
        })
    }
    /// Decide, record, and run or skip one call. Returns why the batch stops.
    fn call(&mut self, call: &ShellCall, live: bool) -> Result<Option<Error>> {
        let (decision, approval, mut stop) = if live {
            self.decide(call)
        } else {
            (None, None, None)
        };
        let skip = policy::skip_reason(decision.as_ref().map(|d| d.action), approval)?;
        let record = Record::Policy(PolicyRecord {
            tool_call_id: call.tool_call_id.clone(),
            command: call.command.clone(),
            cwd: call.cwd.clone(),
            decision: decision.clone(),
            approval,
        });
        self.debug(&record);
        // Persist the exact per-call decision before any process can start.
        self.session.append(record)?;
        let (result, text) = match skip {
            Some(Status::ApprovalRequired) => {
                let event = Event::ApprovalRequired {
                    tool_call_id: call.tool_call_id.clone(),
                    command: call.command.clone(),
                    cwd: call.cwd.clone(),
                    shell: call.shell.clone(),
                    decision: decision.clone().unwrap(),
                };
                stop = Some(
                    self.emit(event)
                        .err()
                        .unwrap_or(Error::new("ApprovalRequired")),
                );
                skipped(Status::ApprovalRequired)
            }
            Some(status) => skipped(status),
            None => {
                let (result, text, error) = self.execute(call);
                stop = error;
                (result, text)
            }
        };
        let answer = self.answer(&call.tool_call_id, result, text)?;
        Ok(stop.or(answer))
    }
    /// Record a call's result. Returns why the batch stops.
    fn answer(&mut self, id: &str, result: ToolResult, text: String) -> Result<Option<Error>> {
        match self.record(Message::tool(id.into(), result, text), None) {
            Ok(()) => Ok(None),
            // Losing the UI must stop execution, but still reconcile the rest
            // of the immutable batch as not executed in the private log.
            Err(error) if !self.session.failed => Ok(Some(error)),
            Err(error) => Err(error),
        }
    }
    /// Policy, then the approver for `ask`. Returns why the batch stops.
    fn decide(&mut self, call: &ShellCall) -> (Option<Decision>, Option<Approval>, Option<Error>) {
        let flag = self.flag;
        let decision = match cancel::check(flag).and_then(|()| self.policy.evaluate(&call.command))
        {
            Ok(decision) => decision,
            Err(error) => return (None, None, Some(error)),
        };
        let approve = self.sink.approve.as_mut();
        let Some(approve) = approve.filter(|_| decision.action == Action::Ask) else {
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
    fn execute(&mut self, call: &ShellCall) -> (ToolResult, String, Option<Error>) {
        let artifact = session::artifact(self.session.history.tool_index);
        let (dir, environment, flag) = (&self.session.dir, &self.environment, self.flag);
        let run = cancel::check(flag)
            .and_then(|()| dir.file(&artifact, Open::New))
            .and_then(|mut file| {
                let keep = self.cfg.profile.command_output_bytes.0 as usize;
                executor::execute(call, environment, &mut file, (OUTPUT_LIMIT, keep), flag)
            });
        match run {
            Ok(run) => {
                let (result, text) = run.report(call, &artifact);
                let error = result.status.error();
                (result, text, error)
            }
            Err(error) => {
                let result = ToolResult {
                    artifact: self.claim_artifact(),
                    error: Some(error.name().into()),
                    ..ToolResult::new(Status::Failed)
                };
                let text = result.headline();
                (result, text, Some(error))
            }
        }
    }
    /// The next artifact's name if its file exists.
    pub(super) fn claim_artifact(&self) -> Option<String> {
        let artifact = session::artifact(self.session.history.tool_index);
        self.session.dir.file(&artifact, Open::Read).ok()?;
        Some(artifact)
    }
}

/// A call that did not run: what the model reads says why, and what to do.
fn skipped(status: Status) -> (ToolResult, String) {
    let result = ToolResult::new(status);
    let mut text = result.headline();
    let next = match status {
        Status::Denied => {
            "the user's policy forbids this command: do not work around it; \
                           tell the user if the task needs it"
        }
        Status::Declined => "do not run it another way without asking the user",
        Status::NotRun => "the turn stopped before this call ran",
        _ => "",
    };
    if !next.is_empty() {
        text = text + "\n" + next;
    }
    (result, text)
}

/// Variables a model-run command never sees: shell startup files the harness
/// already accounts for by hand, credential-agent sockets and stores, and the
/// variable a command would inherit to reach a provider or a secret.
const STRIPPED: &[&str] = &[
    "BASH_ENV",
    "ENV",
    "LH_SESSION_DIR",
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "GPG_AGENT_INFO",
    "KRB5CCNAME",
    "KRB5_CONFIG",
    "NETRC",
    "GNUPGHOME",
];

/// The tools' environment: no API keys, proxies, credentials an agent might
/// join, or shell startup files, and no variable that holds this turn's key.
/// A model-run command inherits nothing it could use to reach a provider or a
/// secret store on the user's behalf.
pub(super) fn environment(session: &Path, key: Option<&str>) -> Vec<(OsString, OsString)> {
    let strip = |name: &str| {
        let upper = name.to_ascii_uppercase();
        upper.ends_with("_API_KEY")
            || upper.ends_with("_PROXY")
            || (STRIPPED.iter()).any(|stripped| upper == *stripped)
    };
    let mut environment: Vec<_> = std::env::vars_os()
        .filter(|(name, value)| {
            !name.to_str().is_some_and(strip) && key.is_none_or(|key| value != key)
        })
        .collect();
    environment.push(("LH_SESSION_DIR".into(), session.as_os_str().into()));
    environment
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Set `name=value` for the duration of one test, then put it back. The
    /// environment is process-wide, so each case uses a name of its own and
    /// no two cases share one.
    fn with_var(name: &str, value: &str, check: impl FnOnce(&[(OsString, OsString)])) {
        // SAFETY: single-threaded test setup for a variable no other test reads.
        unsafe { std::env::set_var(name, value) };
        let environment = environment(Path::new("/tmp/session"), None);
        check(&environment);
        // SAFETY: as above, undoing the set.
        unsafe { std::env::remove_var(name) };
    }

    fn has(environment: &[(OsString, OsString)], name: &str) -> bool {
        (environment.iter()).any(|(key, _)| key == name)
    }

    #[test]
    fn the_shell_keeps_the_users_ordinary_variables_but_no_credential() {
        with_var("LH_TEST_ORDINARY", "kept", |environment| {
            assert!(has(environment, "LH_TEST_ORDINARY"));
        });
        // A session's own directory: set by the harness, never inherited.
        with_var("LH_SESSION_DIR", "/tmp/hijack", |environment| {
            assert!(
                !(environment.iter())
                    .any(|(key, value)| key == "LH_SESSION_DIR" && value == "/tmp/hijack"),
                "the session directory is the harness's, not the caller's"
            );
        });
        // Credential-agent sockets and stores: a command must not join them.
        for name in [
            "SSH_AUTH_SOCK",
            "SSH_AGENT_PID",
            "GPG_AGENT_INFO",
            "KRB5CCNAME",
            "KRB5_CONFIG",
            "NETRC",
            "GNUPGHOME",
        ] {
            with_var(name, "x", |environment| {
                assert!(!has(environment, name), "{name} must be stripped");
            });
        }
        // Startup files a caller could point at a command of its own.
        for name in ["BASH_ENV", "ENV"] {
            with_var(name, "/tmp/startup", |environment| {
                assert!(!has(environment, name), "{name} must be stripped");
            });
        }
        // Keys, proxies, and the turn's own key, in any case.
        for name in ["OPENROUTER_API_KEY", "https_proxy", "HTTPS_PROXY"] {
            with_var(name, "x", |environment| {
                assert!(!has(environment, name), "{name} must be stripped");
            });
        }
    }

    #[test]
    fn the_turns_own_key_value_is_stripped_whatever_holds_it() {
        // SAFETY: a unique name no other test reads.
        unsafe { std::env::set_var("LH_TEST_KEY_HOLDER", "secret-value") };
        let stripped = super::environment(Path::new("/tmp/session"), Some("secret-value"));
        assert!(
            !has(&stripped, "LH_TEST_KEY_HOLDER"),
            "the value of the turn's key never reaches a command"
        );
        // The same value under no name at all is left alone.
        let untouched = super::environment(Path::new("/tmp/session"), Some("another-value"));
        assert!(has(&untouched, "LH_TEST_KEY_HOLDER"));
        // SAFETY: as above, undoing the set.
        unsafe { std::env::remove_var("LH_TEST_KEY_HOLDER") };
    }
}
