//! Private same-user session authority. The socket separates OS users, not
//! trusted host commands running with this user's access. Admission, replies
//! and queued input are memory-only; a lost response is never resubmitted.
mod owner;
mod reaper;
mod registry;
mod transport;

use crate::turn::Request;
use lh_core::error::{Error, Result};
use lh_host::clock::Clock;
use std::{os::unix::ffi::OsStrExt, path::Path, sync::Arc};

/// A question read out of the request that asks it: the request holds the
/// open stdin a call reads, so what it shows is worked out here, and the
/// value that carries it is portable.
pub(crate) fn question(
    id: u64,
    run: u64,
    request: &Request,
    child: Option<String>,
    why: String,
) -> Question {
    let (call, details) = match request {
        Request::Shell(call) => {
            let input = call
                .input
                .as_ref()
                .map(|input| format!(" · input {}: {} bytes", input.name, input.bytes))
                .unwrap_or_default();
            // The launcher is the session's, not news: the command, its
            // limit and what it takes are what the reader decides on.
            (
                call.command.clone(),
                format!(
                    "timeout {}s{input}{}",
                    call.timeout,
                    if call.view {
                        " · view: stdout goes to the model as a file"
                    } else {
                        ""
                    },
                ),
            )
        }
        Request::Mcp(call) => {
            let arguments = serde_json::Value::Object(call.arguments.clone().unwrap_or_default());
            let text = format!(
                "{} {}\n{}",
                call.server,
                call.tool.as_deref().unwrap_or_default(),
                serde_json::to_string_pretty(&arguments).unwrap_or_default()
            );
            let words = std::iter::once(call.program.to_string_lossy().into_owned())
                .chain(call.args.clone())
                .collect::<Vec<_>>()
                .join(" ");
            (
                text,
                format!(
                    "MCP server {}: {words} · timeout {}s",
                    call.server, call.timeout
                ),
            )
        }
        Request::Agent(call) => {
            let text = match &call.action {
                lh_core::conversation::AgentAction::Send {
                    name,
                    profile,
                    prompt,
                    input,
                } => {
                    format!(
                        "agent {name} ({}){}\n{prompt}",
                        profile.as_deref().unwrap_or_default(),
                        input
                            .as_ref()
                            .map(|input| format!(" · input {input}"))
                            .unwrap_or_default()
                    )
                }
                action => lh_core::conversation::agent_text(action),
            };
            (
                text,
                "a child: it runs its own turns with its profile's policy".into(),
            )
        }
    };
    Question {
        call,
        details,
        child,
        ..Question::new(id, run, request.tool_call_id().into(), why)
    }
}

pub(crate) use lh_core::authority::Diagnostic;
use lh_core::authority::Question;
/// The authority's values: the portable core's, re-exported so this process,
/// the socket, and a view fold one vocabulary.
pub use lh_core::authority::{Failure, Finished, Receipt, Returned};

/// `error`'s local diagnostics: its pretty report, and the raw path a failed
/// turn would reopen. Only the host can name a path's bytes.
pub(crate) fn diagnostic(error: &Error) -> Diagnostic {
    let files = error
        .facts()
        .iter()
        .find_map(|fact| match fact {
            lh_core::error::Fact::Files(path) => Some(path.as_os_str().as_bytes()),
            _ => None,
        })
        .filter(|bytes| bytes.len() <= DIAGNOSTIC_LIMIT)
        .map(Vec::from);
    Diagnostic {
        report: lh_core::text::prefix(&error.report(false), DIAGNOSTIC_LIMIT).to_owned(),
        files,
    }
}
/// Bytes of a diagnostic's report.
pub(crate) const DIAGNOSTIC_LIMIT: usize = 16 * 1024;

/// An in-process authority for evaluation/library/test hosts, not public run. It opens no socket
/// and has no approver, so a child ask returns ApprovalRequired. Keep this
/// host alive for the entire root turn and put host.spawn() in its Sink.
pub struct Host {
    registry: Arc<registry::Registry>,
    stop: Arc<lh_host::cancel::Flag>,
    maintenance: Option<std::thread::JoinHandle<()>>,
}
impl Host {
    pub fn new(sessions: Option<&Path>, clock: Clock) -> Result<Self> {
        let sessions = sessions.map(lh_host::client::canonical).transpose()?;
        let registry = registry::Registry::new(sessions, clock, false)?;
        let stop = Arc::new(lh_host::cancel::Flag::new(false));
        let (weak, stopping) = (Arc::downgrade(&registry), stop.clone());
        let wake = registry.wake.clone();
        // Maintenance runs when an owner changes or its timer falls due.
        let maintenance = std::thread::Builder::new()
            .name("runtime-local".into())
            .spawn(move || {
                while let Some(registry) = weak.upgrade() {
                    registry.maintain();
                    if stopping.load(std::sync::atomic::Ordering::Acquire) && !registry.busy() {
                        break;
                    }
                    let due = registry.due();
                    drop(registry);
                    wake.wait(None, due);
                }
            })?;
        Ok(Self {
            registry,
            stop,
            maintenance: Some(maintenance),
        })
    }
    pub fn spawn(&self) -> Arc<crate::turn::Spawn> {
        self.registry.spawn(None)
    }
}
impl Drop for Host {
    fn drop(&mut self) {
        self.registry.interrupt();
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        self.registry.wake.poke();
        if let Some(maintenance) = self.maintenance.take() {
            let _ = maintenance.join();
        }
        self.registry.drain();
    }
}

/// Starts this build's authority for a view that found none: the detached
/// `__runtime` process, or in this crate's tests a server thread, as the test
/// binary has no `__runtime` command.
#[cfg(not(test))]
pub const START: lh_host::client::Start = lh_host::client::spawn;
#[cfg(test)]
pub const START: lh_host::client::Start = |root, clock| {
    let root = root.to_owned();
    let exited = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done = exited.clone();
    std::thread::Builder::new()
        .name("runtime-test".into())
        .spawn(move || {
            let _ = transport::serve(&root, None, clock);
            done.store(true, std::sync::atomic::Ordering::Release);
        })?;
    Ok(exited)
};

/// Tests reach the runtime through the calls every view makes: admission,
/// status and watch. These name the admissions tests make most.
#[cfg(test)]
pub(crate) mod testing {
    use crate::{runtime::Receipt, turn::Task};
    use lh_core::error::Result;
    use lh_host::client::{Admission, Admit, Client};
    /// Work for the run `expected`, or for no run when that is `None`.
    pub(crate) fn admit(
        client: &Client,
        task: Task,
        seen: Option<u64>,
        expected: Option<u64>,
    ) -> Result<Receipt> {
        let admit = Admit {
            task,
            seen,
            expected,
            scripted: false,
            name: None,
        };
        Ok(client.admit(admit)?.receipt)
    }
    /// Work against the run this view last saw.
    pub(crate) fn start(client: &Client, task: Task, seen: Option<u64>) -> Result<Receipt> {
        admit(client, task, seen, client.current_run())
    }
    /// A prompt against the run this view last saw.
    pub(crate) fn prompt(client: &Client, text: &str, seen: Option<u64>) -> Result<Receipt> {
        start(client, Task::Prompt(text.into()), seen)
    }
    /// A prompt for exactly the authority `incarnation` and run `run`.
    pub(crate) fn aimed(
        client: &Client,
        text: &str,
        seen: Option<u64>,
        incarnation: &str,
        run: Option<u64>,
    ) -> Result<Receipt> {
        client.target(incarnation)?;
        admit(client, Task::Prompt(text.into()), seen, run)
    }
    /// A one-shot caller's admission, which owns its output.
    pub(crate) fn scripted(
        client: &Client,
        task: Task,
        seen: Option<u64>,
        name: Option<&str>,
    ) -> Result<Admission> {
        client.admit(Admit {
            task,
            seen,
            expected: None,
            scripted: true,
            name: name.map(str::to_owned),
        })
    }
}

/// Hidden CLI entry, dispatched before the ordinary command grammar.
pub fn main(root: &Path) -> Result<()> {
    let _signals = lh_host::cancel::Signals::install()?;
    note_panics(root)?;
    match transport::serve_signalled(root, Clock::from_env(), &lh_host::cancel::CANCELLED) {
        Err(error) if error.name() == Error::RUNTIME_INTERRUPTED => {
            Err(Error::new(Error::CANCELLED))
        }
        result => result,
    }
}

/// A panic on any of the runtime's threads leaves one line in a private
/// file beside its socket: where it happened, never what it held.
fn note_panics(root: &Path) -> Result<()> {
    let name = lh_host::client::Identity::current()?.panic_name();
    let root = root.to_owned();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let line = panic_line(std::thread::current().name(), info.location());
        let _ = note_panic(&root, &name, &line);
        previous(info);
    }));
    Ok(())
}
fn panic_line(thread: Option<&str>, location: Option<&std::panic::Location<'_>>) -> String {
    let place = location.map_or(String::new(), |l| format!(" at {}:{}", l.file(), l.line()));
    format!("InternalFailure in {}{place}", thread.unwrap_or("unnamed"))
}
fn note_panic(root: &Path, name: &str, line: &str) -> Result<()> {
    lh_host::file::replace(
        &lh_host::file::Directory::open(root)?,
        name,
        line.as_bytes(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::conversation::AgentAction;
    use lh_core::{argv::Argv, wire::Effort};
    use lh_host::executor::{Input, ShellCall};
    use lh_host::{client::Launch, config::Config, executor::Variables};
    use lh_testkit::{config, tempdir};
    use serde_json::json;
    use std::fs;
    use std::{ffi::OsString, os::unix::ffi::OsStringExt, path::PathBuf};

    fn config_at(path: &Path) -> Config {
        let config_path = path.join("config.yaml");
        fs::write(
            &config_path,
            config(
                json!({ "endpoint": "http://127.0.0.1:1/chat/completions", "model": "synthetic"}),
            )
            .to_string(),
        )
        .unwrap();
        let mut cfg = Config::load(&config_path, None).unwrap();
        cfg.variables = Arc::new(Variables::new(vec![("SYNTHETIC".into(), "only".into())]));
        cfg
    }
    #[test]
    fn a_runtime_panic_leaves_where_it_happened_in_a_private_file() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir();
        let location = std::panic::Location::caller();
        let line = panic_line(Some("runtime-owner"), Some(location));
        assert_eq!(
            line,
            format!(
                "InternalFailure in runtime-owner at {}:{}",
                location.file(),
                location.line()
            )
        );
        assert_eq!(panic_line(None, None), "InternalFailure in unnamed");
        note_panic(tmp.path(), "runtime-0123456789ab.panic", &line).unwrap();
        let path = tmp.path().join("runtime-0123456789ab.panic");
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("{line}\n"));
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    #[test]
    fn private_finished_diagnostic_roundtrips_pretty_fields_raw_first_files_path_and_original_at() {
        use lh_core::error::Fact;
        use lh_host::error::PathLabel;
        let raw = b"/synthetic/reopen-\xff".to_vec();
        let error = Error::new("SyntheticDiagnostic")
            .field("model")
            .path(Path::new("/synthetic/config.json"))
            .with(Fact::Detail("while", "loading synthetic profile".into()))
            .with(Fact::Files(PathBuf::from(OsString::from_vec(raw.clone()))))
            .with(Fact::Files("/synthetic/not-the-first".into()));
        let done = lh_core::record::Record::done(&Err(error.clone()), 13);
        let expected_done = serde_json::to_value(&done).unwrap();
        let finished = Finished {
            run: 7,
            recorded: false,
            done: Some(done),
            diagnostic: Some(diagnostic(&error)),
            outcome: None,
            error: Some(error.name().into()),
            log_end: Some(0),
            sequence: 1,
        };
        let encoded = lh_core::json::encode(&finished, 64 * 1024).unwrap();
        let actual: Finished = lh_core::json::parse(&encoded).unwrap();
        let diagnostic = actual.diagnostic.as_ref().unwrap();
        assert_eq!(diagnostic.report, error.report(false));
        assert!(diagnostic.report.contains("\n  in: field `model`"));
        assert!(
            diagnostic
                .report
                .contains("\n  while: loading synthetic profile")
        );
        assert_eq!(diagnostic.files.as_ref(), Some(&raw));
        assert_eq!(
            serde_json::to_value(actual.done.as_ref().unwrap()).unwrap(),
            expected_done
        );
        assert!(!format!("{actual:?}").contains("loading synthetic profile"));
        assert!(!format!("{actual:?}").contains("reopen"));
        assert!(!format!("{diagnostic:?}").contains("loading synthetic profile"));
    }
    #[test]
    fn private_diagnostic_bounds_pretty_utf8_report_and_never_truncates_a_reopen_path() {
        use lh_core::error::Fact;
        let error = Error::new("SyntheticDiagnostic")
            .with(Fact::Detail("while", "é".repeat(DIAGNOSTIC_LIMIT)))
            .with(Fact::Files(PathBuf::from(OsString::from_vec(vec![
                b'p';
                DIAGNOSTIC_LIMIT
                    + 1
            ]))))
            .with(Fact::Files("/must-not-substitute-a-later-path".into()));
        let diagnostic = diagnostic(&error);
        assert!(diagnostic.report.len() <= DIAGNOSTIC_LIMIT);
        assert!(diagnostic.files.is_none());
        let encoded = lh_core::json::encode(&diagnostic, 64 * 1024).unwrap();
        let actual: Diagnostic = lh_core::json::parse(&encoded).unwrap();
        assert_eq!(actual.report, diagnostic.report);
    }
    #[test]
    fn launch_preserves_effective_values_and_non_utf8_environment_without_global_mutation() {
        let tmp = tempdir();
        let mut cfg = config_at(tmp.path());
        cfg.profile.model = "effective-model".into();
        cfg.effort = Some(Effort::Low);
        cfg.prompts = lh_config::prompts::Prompts {
            instructions: "effective instructions\nkept exactly".into(),
            compact: "effective compact\nkept exactly".into(),
            resume: "effective resume\nkept exactly".into(),
            shell: "effective shell\nkept exactly".into(),
            mcp: "effective mcp\nkept exactly".into(),
            agent: "effective agent\nkept exactly".into(),
        };
        cfg.variables = Arc::new(Variables::new(vec![(
            OsString::from_vec(vec![b'K', 0xff]),
            OsString::from_vec(vec![b'V', 0xfe]),
        )]));
        let launch = Launch::capture(&cfg).unwrap();
        let wire = lh_core::json::encode(&launch, 2 * 1024 * 1024).unwrap();
        assert!(
            lh_core::json::value(&wire)
                .unwrap()
                .get("instructions")
                .is_none(),
            "instructions belong only to the config snapshot"
        );
        let decoded: Launch = lh_core::json::parse(&wire).unwrap();
        fs::remove_file(&cfg.path).unwrap(); // restore must not reread mutable config/prompt files
        let actual = decoded.load().unwrap();
        assert_eq!(actual.profile.model, cfg.profile.model);
        assert_eq!(actual.reasoning_effort(), Some(Effort::Low));
        assert_eq!(actual.effort, cfg.effort);
        assert_eq!(
            actual.prompts, cfg.prompts,
            "all six resolved prompts survive the launch snapshot"
        );
        assert_eq!(actual.variables.as_slice(), cfg.variables.as_slice());
        let here = std::env::current_dir().unwrap();
        assert_eq!(actual.variables.directory(), Some(here.as_path()));
    }
    #[test]
    fn launch_bounds_reject_duplicate_names_nuls_counts_bytes_and_relative_paths() {
        let tmp = tempdir();
        let cfg = config_at(tmp.path());
        let good = Launch::capture(&cfg).unwrap();
        let mut bad = good.clone();
        bad.variables.push(bad.variables[0].clone());
        assert_eq!(
            bad.validate().unwrap_err().name(),
            "RuntimeEnvironmentLimit"
        );
        for variables in [
            vec![(b"A=B".to_vec(), vec![])],
            vec![(b"A".to_vec(), vec![0])],
            vec![(
                b"A".to_vec(),
                vec![b'v'; lh_core::conversation::PROMPT_LIMIT],
            )],
            (0..4097)
                .map(|n| (format!("K{n}").into_bytes(), vec![]))
                .collect(),
        ] {
            let mut bad = good.clone();
            bad.variables = variables;
            assert_eq!(
                bad.validate().unwrap_err().name(),
                "RuntimeEnvironmentLimit"
            );
        }
        let mut bad = good.clone();
        bad.config = b"relative".to_vec();
        assert_eq!(
            bad.validate().unwrap_err().name(),
            "RuntimeEnvironmentLimit"
        );
        let mut bad = good;
        bad.directory = b"relative".to_vec();
        assert_eq!(
            bad.validate().unwrap_err().name(),
            "RuntimeEnvironmentLimit"
        );
    }
    #[test]
    fn question_is_complete_raw_presentation_but_never_serializes_open_stdin() {
        let tmp = tempdir();
        let path = tmp.path().join("input");
        fs::write(&path, "SYNTHETIC-PRIVATE-FILE-BODY").unwrap();
        let file = Arc::new(fs::File::open(&path).unwrap());
        let request = Request::Shell(ShellCall {
            tool_call_id: "call-1".into(),
            command: "printf '\u{1b}'\nsecond line".into(),
            environment: Argv {
                program: "/bin/sh".into(),
                args: vec!["-c".into()],
            },
            timeout: 3,
            view: true,
            input: Some(Input {
                name: "saved".into(),
                bytes: 27,
                file: file.clone(),
            }),
            output: None,
        });
        let question = super::question(2, 7, &request, Some("child".into()), "why\nraw".into());
        let bytes = lh_core::json::encode(&question, 4096).unwrap();
        let decoded: Question = lh_core::json::parse(&bytes).unwrap();
        assert_eq!(decoded.call, "printf '\u{1b}'\nsecond line");
        assert_eq!(decoded.why, "why\nraw");
        assert!(decoded.details.contains("input saved: 27 bytes"));
        assert!(
            !String::from_utf8(bytes)
                .unwrap()
                .contains("PRIVATE-FILE-BODY")
        );
        assert_eq!(
            Arc::strong_count(&file),
            2,
            "DTO must not clone or retain the execution file"
        );
        let prompt = "full child prompt\n".repeat(100);
        let agent = Request::Agent(crate::turn::AgentCall {
            tool_call_id: "agent-1".into(),
            action: AgentAction::Send {
                name: "child".into(),
                profile: Some("fixture".into()),
                prompt: prompt.clone(),
                input: None,
            },
            output: None,
        });
        assert!(
            super::question(3, 7, &agent, None, "why".into())
                .call
                .ends_with(&prompt)
        );
    }
}
