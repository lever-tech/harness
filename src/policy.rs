//! Program rules, run: a rule may name a program that decides about a call.
//! The rules themselves are `lh_core::policy`'s.
use lh_core::{
    argv::Argv,
    error::{Error, Result},
};
use lh_core::{
    conversation::{REASON_LIMIT, Status},
    policy::Action,
    text,
};
use lh_host::{
    cancel::Flag,
    clock::Clock,
    executor::{self, Streams},
    file::{self, Directory, Open},
};
use serde_json::Value;
use std::{
    ffi::OsString,
    io::{Seek, Write},
    process::Command,
    time::Duration,
};

/// How long a program rule may take to decide.
pub const PROGRAM_TIMEOUT: Duration = Duration::from_secs(10);
/// Bytes of a program's stderr lh reads; past them, it asks.
const STDERR_LIMIT: usize = 64 * 1024;

/// What a program rule decided about one call, and why when it did not
/// allow it: the program's reason for a deny, else lh's for an ask.
pub struct Ruling {
    pub action: Action,
    pub why: Option<String>,
}
/// Asks `program` about a call: `input` on its stdin, in `dir` with only
/// `variables`. Exit 0 allows and 2 denies, with the start of stderr as the
/// reason; anything else asks, as does a program that does not start, dies,
/// or takes longer than `PROGRAM_TIMEOUT`. Its stdout is ignored.
pub fn consult(
    program: &Argv,
    input: &Value,
    (dir, variables): (&Directory, &[(OsString, OsString)]),
    flag: &Flag,
    clock: &Clock,
) -> Result<Ruling> {
    // Bounded upstream: a call's arguments are at most ARGUMENT_LIMIT bytes.
    // Stdin is a file, so a program that reads none of it is never waited
    // on; it is gone from the directory before the program starts.
    let name = format!("policy-{}.json", file::random()?);
    let mut stdin = dir.file(&name, Open::New)?;
    let written = (serde_json::to_writer(&mut stdin, input).map_err(Error::from)).and_then(|()| {
        stdin
            .flush()
            .and_then(|()| stdin.rewind())
            .map_err(Error::from)
    });
    dir.remove(&name)?;
    written?;
    let mut command = Command::new(&program.program);
    command
        .args(&program.args)
        .current_dir(dir.path())
        .env_clear()
        .envs(variables.iter().cloned());
    let run = executor::supervise(
        (command, Some(stdin)),
        Streams::Stderr,
        &mut std::io::sink(),
        (STDERR_LIMIT, 4 * REASON_LIMIT),
        PROGRAM_TIMEOUT,
        flag,
        clock,
    )?;
    let ask = |why: String| Ruling {
        action: Action::Ask,
        why: Some(format!("its program {why}")),
    };
    let code = run.exit.and_then(|exit| exit.code());
    Ok(match (run.status, code) {
        (Status::Exited, Some(0)) => Ruling {
            action: Action::Allow,
            why: None,
        },
        (Status::Exited, Some(2)) => {
            // A log holds no NUL, so the reason holds none either.
            let reason = String::from_utf8_lossy(&run.head).replace('\0', "\u{fffd}");
            let reason = text::prefix(reason.trim(), REASON_LIMIT).trim_end();
            Ruling {
                action: Action::Deny,
                why: (!reason.is_empty()).then(|| reason.into()),
            }
        }
        (Status::Exited, Some(code)) => ask(format!("exited {code}")),
        (Status::Cancelled, _) => return Err(Error::new(Error::CANCELLED)),
        (Status::Timeout, _) => ask(format!(
            "did not decide within {}s",
            PROGRAM_TIMEOUT.as_secs()
        )),
        (Status::Limit, _) => ask(format!(
            "wrote more than {} KiB to stderr",
            STDERR_LIMIT / 1024
        )),
        (Status::Failed, _) if run.spawn_error.is_some() => ask(format!(
            "{} did not start: {}",
            program.program.display(),
            run.spawn_error.unwrap_or_default()
        )),
        _ => ask("died".into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_testkit::tempdir;

    /// A program rule running `script` with `sh`, and the session-like
    /// directory it runs in.
    fn consulted(script: &str, clock: &Clock) -> Ruling {
        let dir = tempdir();
        let program = Argv::try_from(["/bin/sh", "-c", script].map(String::from).to_vec());
        let input = serde_json::json!({"tool": "shell", "text": "ls", "profile": "fixture"});
        let variables = [("PATH".into(), "/bin:/usr/bin".into())];
        let open = Directory::open(dir.path()).unwrap();
        let ruling = consult(
            &program.unwrap(),
            &input,
            (&open, &variables),
            &Flag::default(),
            clock,
        );
        // The input is gone before the program starts.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        ruling.unwrap()
    }
    #[test]
    fn a_program_rule_decides_by_its_exit() {
        let clock = Clock::test(None);
        let ruling = consulted(
            r#"read -r line; case $line in *'"text":"ls"'*) exit 0;; esac; exit 1"#,
            &clock,
        );
        assert_eq!((ruling.action, ruling.why), (Action::Allow, None));
        let reason = "x".repeat(2000);
        let ruling = consulted(&format!("echo out; echo '  {reason}' >&2; exit 2"), &clock);
        assert_eq!(ruling.action, Action::Deny);
        // The reason is the first KiB of stderr, trimmed.
        assert_eq!(ruling.why.unwrap(), "x".repeat(REASON_LIMIT - 2));
        let ruling = consulted("exit 2", &clock);
        assert_eq!((ruling.action, ruling.why), (Action::Deny, None));
        let ruling = consulted(r"printf 'a\000b' >&2; exit 2", &clock);
        assert_eq!(ruling.why.unwrap(), "a\u{fffd}b");
        let ruling = consulted("exit 1", &clock);
        assert_eq!(ruling.action, Action::Ask);
        assert_eq!(ruling.why.unwrap(), "its program exited 1");
        let ruling = consulted("kill -KILL $$", &clock);
        assert_eq!(
            (ruling.action, ruling.why.unwrap().as_str()),
            (Action::Ask, "its program died")
        );
        let missing = Argv::try_from(vec!["/nonexistent/lh-policy".to_owned()]).unwrap();
        let dir = tempdir();
        let open = Directory::open(dir.path()).unwrap();
        let ruling = consult(
            &missing,
            &Value::Null,
            (&open, &[]),
            &Flag::default(),
            &clock,
        )
        .unwrap();
        assert_eq!(ruling.action, Action::Ask);
        assert!(
            ruling
                .why
                .unwrap()
                .contains("/nonexistent/lh-policy did not start")
        );
    }
    #[test]
    fn a_program_that_takes_too_long_asks() {
        // The program moves the test clock past the limit, then spins in the
        // shell: it looks nothing up, so no host's PATH decides the outcome.
        let dir = tempdir();
        let file = dir.path().join("clock");
        let clock = Clock::test(Some(file.clone()));
        let late = format!(
            "echo {} > '{}'; while :; do :; done",
            PROGRAM_TIMEOUT.as_millis() + 1000,
            file.display()
        );
        let ruling = consulted(&late, &clock);
        assert_eq!(ruling.action, Action::Ask);
        assert_eq!(ruling.why.unwrap(), "its program did not decide within 10s");
    }
}
