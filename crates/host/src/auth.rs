//! Credentials: the key an `api_key_command` prints. A ChatGPT login is one
//! such command, `lh auth token`.
pub mod chatgpt;

use crate::{
    cancel::Flag,
    clock::Clock,
    executor::{self, Variables},
};
use crate::{config::Config, error::PathLabel};
use lh_core::error::{Error, Fact, Result};
use std::{path::Path, process::Command, time::Duration};

/// The exit code of `lh auth token` that asks for a new login.
pub const RELOGIN: u8 = 5;
/// Whether `command` is `lh auth token`, with any options: only its exit
/// code `RELOGIN` asks for a login, since another program's 5 means its own.
pub fn login(command: &str) -> bool {
    let mut words = command.split_whitespace();
    let lh = words
        .next()
        .is_some_and(|program| program == "lh" || program.ends_with("/lh"));
    lh && words.next() == Some("auth") && words.next() == Some("token")
}
/// A bearer token: printable ASCII without spaces, at most 8 KiB.
pub fn token(value: &str) -> Result<()> {
    if value.is_empty() || value.len() > 8192 || !value.bytes().all(|b| b > 32 && b < 127) {
        Err(Error::new("InvalidCredential"))
    } else {
        Ok(())
    }
}
/// The key an `api_key_command` prints. It runs in `/bin/sh` in `cwd`, on
/// this machine whatever the commands' environment, in its own process
/// group with no input and its stderr discarded, for at most `timeout`; one
/// trailing newline is dropped. Cancel kills it. Unlike a tool call it sees
/// every variable, keys included, but no startup file (`BASH_ENV`, `ENV`)
/// that could print into the key.
pub fn command_key(
    command: &str,
    cwd: &Path,
    timeout: Duration,
    flag: &Flag,
    clock: &Clock,
) -> Result<String> {
    let variables = Variables::new(std::env::vars_os().collect());
    command_key_with_environment(command, cwd, &variables, timeout, flag, clock)
}
/// Like `command_key`, with only the supplied host variables. Held key
/// values are remembered only in this context, shared by delegated children;
/// no registry or fetched-key state crosses a process boundary.
pub fn command_key_with_environment(
    command: &str,
    cwd: &Path,
    variables: &Variables,
    timeout: Duration,
    flag: &Flag,
    clock: &Clock,
) -> Result<String> {
    let failed = "ApiKeyCommandFailed";
    let bytes = printed(
        command,
        cwd,
        variables,
        (8193, timeout),
        failed,
        (flag, clock),
    )?;
    let key = String::from_utf8(bytes).map_err(|_| Error::new(failed))?;
    let key = key.strip_suffix('\n').unwrap_or(&key);
    token(key)?;
    variables.remember(key);
    Ok(key.to_owned())
}

/// What `command` prints, at most `limit` bytes: run in `/bin/sh` in `cwd`
/// with only `variables` and no startup file (`BASH_ENV`, `ENV`), in its own
/// process group with no input and its stderr discarded, for at most
/// `timeout`; anything else fails as `failed`. Cancel kills it.
pub fn printed(
    command: &str,
    cwd: &Path,
    variables: &Variables,
    (limit, timeout): (usize, Duration),
    failed: &'static str,
    (flag, clock): (&Flag, &Clock),
) -> Result<Vec<u8>> {
    let mut shell = Command::new("/bin/sh");
    shell
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .env_clear()
        .envs(variables.iter().cloned());
    shell.env_remove("BASH_ENV").env_remove("ENV");
    executor::output(shell, (limit, timeout), failed, flag, clock)
}

/// The key `command` prints, run on this machine in the config's directory
/// with the configured command time limit: never through the environment,
/// so the key stays here, and never in the project, so a relative helper
/// path cannot be one the project put there.
/// A failure names the profile and the field, never the command, which may
/// hold a key inline; `lh auth token` exiting 5 asks for a new login.
pub fn api_key(cfg: &Config, command: &str, flag: &Flag, clock: &Clock) -> Result<String> {
    let timeout = std::time::Duration::from_secs(cfg.file.command_timeout_s.0.into());
    let dir = cfg.path.parent().unwrap_or(Path::new("/"));
    command_key_with_environment(command, dir, &cfg.variables, timeout, flag, clock).map_err(
        |error| {
            let exit = Fact::Detail("exit", RELOGIN.to_string());
            match error.name() {
                Error::CANCELLED => error,
                "ApiKeyCommandFailed" if login(command) && error.facts().contains(&exit) => {
                    key_failure(cfg, Error::new("LoginRequired"), true)
                }
                _ => key_failure(cfg, error, false),
            }
        },
    )
}
/// `error` of the profile's key command, located: the profile, then the
/// field of the configuration file, and how to log in again when `relogin`.
pub fn key_failure(cfg: &Config, error: Error, relogin: bool) -> Error {
    let mut error = error.with(Fact::Detail("profile", cfg.name.clone()));
    if relogin {
        error = error.with(Fact::Detail("fix", "run `lh auth login`".into()));
    }
    error.field("api_key_command").path(&cfg.path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_testkit::tempdir;
    use std::ffi::OsStr;

    #[test]
    fn supplied_key_environment_controls_execution_and_exact_value_redaction() {
        if !Path::new("/bin/sh").is_file() {
            eprintln!("skipping: /bin/sh is not available");
            return;
        }
        let tmp = tempdir();
        let key = "synthetic-supplied-environment-key";
        let variables = Variables::new(vec![
            ("HOME".into(), tmp.path().into()),
            ("XDG_CONFIG_HOME".into(), tmp.path().into()),
            ("XDG_STATE_HOME".into(), tmp.path().into()),
            ("XDG_CACHE_HOME".into(), tmp.path().into()),
            ("PATH".into(), "/submitting/bin".into()),
            ("VIRTUAL_ENV".into(), "/submitting/venv".into()),
            ("SSH_AUTH_SOCK".into(), "/submitting/agent".into()),
            ("LH_TEST_TOKEN".into(), key.into()),
            ("BASH_ENV".into(), "/must/not/source".into()),
            ("ENV".into(), "/must/not/source".into()),
            ("UNRELATED_HOLDER".into(), key.into()),
        ]);
        let command = r#"[ "$PATH" = /submitting/bin ] &&
            [ "$VIRTUAL_ENV" = /submitting/venv ] &&
            [ "$SSH_AUTH_SOCK" = /submitting/agent ] &&
            [ "$PWD" = "$HOME" ] &&
            [ -z "${BASH_ENV+x}${ENV+x}" ] &&
            printf '%s\n' "$LH_TEST_TOKEN""#;
        let flag = Flag::new(false);
        let clock = Clock::test(None);
        let value = command_key_with_environment(
            command,
            tmp.path(),
            &variables,
            Duration::from_secs(60),
            &flag,
            &clock,
        )
        .unwrap();
        assert_eq!(value, key);
        assert!(variables.fetched(OsStr::new(key)));
        assert!(!variables.fetched(OsStr::new("synthetic-supplied-environment-key-extra")));
        let scrubbed = crate::executor::scrub(&variables, &["UNRELATED_HOLDER".into()], None);
        assert!(!scrubbed.iter().any(|(_, value)| value == key));

        // A fetched value no supplied variable holds needs no retained memory.
        let unheld = "synthetic-unheld-command-key";
        let value = command_key_with_environment(
            &format!("printf '%s' {unheld}"),
            tmp.path(),
            &variables,
            Duration::from_secs(60),
            &flag,
            &clock,
        )
        .unwrap();
        assert_eq!(value, unheld);
        assert!(!variables.fetched(OsStr::new(unheld)));
    }
}
