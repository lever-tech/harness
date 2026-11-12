//! A private same-user session authority: the socket separates OS users, not the
//! trusted host commands that run with this user's access. Uncommitted command routes
//! and view projections are bounded memory; positive prompt receipts and acknowledgments
//! follow journal sync. A lost response is never resubmitted.
#![cfg(unix)]
#![deny(unreachable_pub, clippy::pub_use)]
mod children;
mod execution;
mod live;
mod progress;
mod projection;
mod settings;
mod warming;
use lh_core::record;
use owner::Mailbox;
mod owner;
mod reaper;
mod registry;
#[cfg(test)]
mod test_support;
mod transport;
#[cfg(any(test, feature = "testing"))]
pub fn testing(root: &Path, action: impl FnOnce()) {
    transport::testing(root, action)
}

#[cfg(any(test, feature = "testing"))]
pub fn testing_maintenance(root: &Path, action: impl FnOnce(&dyn Fn())) {
    transport::testing_registry(root, |registry| action(&|| registry.maintain()))
}

use lh_core::error::{Error, Result};
use lh_engine::tools::Request;
use lh_host::clock::Clock;
use std::{os::unix::ffi::OsStrExt, path::Path, sync::Arc};

/// A question read out of the request that asks it: what the user decides on, with
/// the shell a command runs through among it.
pub fn question(
    id: u64,
    run: u64,
    request: &Request,
    child: Option<String>,
    why: String,
) -> Question {
    let (call, details) = match request {
        Request::Shell(call) => {
            let load = (call.load.as_ref())
                .map(|name| format!(" · load {name}"))
                .unwrap_or_default();
            // Where it runs is part of what is approved.
            (
                call.command.clone().unwrap_or_else(|| {
                    format!("load {:?}", call.load.as_deref().unwrap_or_default())
                }),
                format!(
                    "via {} · timeout {}s{load}{}",
                    call.shell.line(),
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
            let tool = call.tool.as_deref().unwrap_or_default();
            let text = match &call.load {
                Some(load) => format!("{} {tool} < {load:?}", call.server),
                None => {
                    let arguments = call.arguments.clone().unwrap_or_default();
                    let arguments = serde_json::Value::Object(arguments);
                    let pretty = serde_json::to_string_pretty(&arguments).unwrap_or_default();
                    format!("{} {tool}\n{pretty}", call.server)
                }
            };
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
                    load,
                } => {
                    format!(
                        "agent {name} ({}){}\n{prompt}",
                        profile.as_deref().unwrap_or_default(),
                        load.as_ref()
                            .map(|load| format!(" · load {load}"))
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

#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use lh_core::authority::Diagnostic;
use lh_core::authority::Question;
/// The authority's values, the portable core's own, re-exported so this process, the socket and a
/// view fold one vocabulary.
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use lh_core::authority::{Failure, Finished, Receipt, Returned};

/// The local diagnostics of `error`: its pretty report, and the raw path a failed turn
/// would reopen. Only the host can name a path's bytes.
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
/// The bytes of a diagnostic's report.
pub(crate) const DIAGNOSTIC_LIMIT: usize = 16 * 1024;

/// An in-process authority for evaluation, library and test hosts, not a public run. It
/// opens no socket and has no approver, so a child ask returns ApprovalRequired. Keep this
/// host alive for the entire root task and its child cleanup.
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

/// Starts an authority for a view in a test binary, which has no `__runtime` command: a
/// server thread. The real binary spawns its own `__runtime` ([`lh_host::client::spawn`])
/// even when its tests enable `testing`.
#[cfg(any(test, feature = "testing"))]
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

/// Tests reach the runtime through the calls every view makes: admission, status and
/// watch. These name the admissions tests make most.
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use crate::execution::Task;
    use lh_core::error::Result;
    use lh_host::client::{Admission, Admit, Client};
    /// Work for the run `expected`, or for no run when that is `None`.
    pub fn admit(
        client: &Client,
        task: Task,
        seen: Option<u64>,
        expected: Option<u64>,
    ) -> Result<Admission> {
        let admit = Admit {
            task,
            seen,
            expected,
            scripted: false,
            name: None,
        };
        client.admit(admit)
    }
    pub fn start(client: &Client, task: Task, seen: Option<u64>) -> Result<Admission> {
        admit(client, task, seen, client.current_run())
    }
    pub fn prompt(client: &Client, text: &str, seen: Option<u64>) -> Result<Admission> {
        start(client, Task::Prompt(text.into()), seen)
    }
    pub fn aimed(
        client: &Client,
        text: &str,
        seen: Option<u64>,
        incarnation: &str,
        run: Option<u64>,
    ) -> Result<Admission> {
        client.target(incarnation)?;
        admit(client, Task::Prompt(text.into()), seen, run)
    }
    /// A one-shot caller's admission, which owns its own output.
    pub fn scripted(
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

/// A panic on any of the runtime's threads leaves one line in a private file beside its
/// socket: where it happened, never what it held.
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
    use lh_core::tool::ShellCall;
    use lh_core::{argv::Argv, wire::Effort};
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
        let mut cfg = crate::test_support::loaded(&config_path, None);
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
            mounts: "effective mounts\nkept exactly".into(),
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
        assert_eq!(actual.shell, cfg.shell);
    }
    #[test]
    fn launch_bounds_reject_duplicate_names_nuls_counts_bytes_and_relative_paths() {
        let tmp = tempdir();
        let cfg = config_at(tmp.path());
        let good = Launch::capture(&cfg).unwrap();
        let limit = |edit: &dyn Fn(&mut Launch)| {
            let mut bad = good.clone();
            edit(&mut bad);
            assert_eq!(
                bad.validate().unwrap_err().name(),
                "RuntimeEnvironmentLimit"
            );
        };
        limit(&|bad| bad.variables.push(bad.variables[0].clone()));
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
            limit(&|bad| bad.variables = variables.clone());
        }
        limit(&|bad| bad.config = b"relative".to_vec());
        let long = vec!["x".repeat(lh_core::argv::LAUNCHER_LIMIT + 1)];
        limit(&|bad| bad.shell = Some(long.clone().try_into().unwrap()));
    }
    #[test]
    fn question_is_complete_raw_presentation_and_shows_the_launcher() {
        let request = Request::Shell(ShellCall {
            tool_call_id: "call-1".into(),
            command: Some("printf '\u{1b}'\nsecond line".into()),
            shell: Argv {
                program: "/usr/bin/ssh".into(),
                args: vec!["-T".into(), "box 1".into()],
            },
            timeout: 3,
            view: true,
            load: Some("saved".into()),
            store: None,
        });
        let question = super::question(2, 7, &request, Some("child".into()), "why\nraw".into());
        let bytes = lh_core::json::encode(&question, 4096).unwrap();
        let decoded: Question = lh_core::json::parse(&bytes).unwrap();
        assert_eq!(decoded.call, "printf '\u{1b}'\nsecond line");
        assert_eq!(decoded.why, "why\nraw");
        assert!(
            (decoded.details).starts_with("via /usr/bin/ssh -T 'box 1' · timeout 3s · load saved"),
            "{}",
            decoded.details
        );
        let prompt = "full child prompt\n".repeat(100);
        let agent = Request::Agent(lh_engine::tools::AgentCall {
            tool_call_id: "agent-1".into(),
            action: AgentAction::Send {
                name: "child".into(),
                profile: Some("fixture".into()),
                prompt: prompt.clone(),
                load: None,
            },
            store: None,
        });
        assert!(
            super::question(3, 7, &agent, None, "why".into())
                .call
                .ends_with(&prompt)
        );
    }
}

// Reuse the measurement's pure regressions in this existing test target.
// Including the example compiles its main but never calls it.
#[cfg(test)]
#[allow(dead_code)]
#[path = "../examples/perf.rs"]
mod perf_regressions;
