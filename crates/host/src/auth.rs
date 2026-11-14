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
/// group with no input and its stderr discarded, for at most `timeout`;
/// the space around the key is dropped, and cancel kills it. Unlike a tool call it sees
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
/// values are remembered only here, shared by delegated children;
/// no registry or fetched-key state crosses a process boundary.
pub(crate) fn command_key_with_environment(
    command: &str,
    cwd: &Path,
    variables: &Variables,
    timeout: Duration,
    flag: &Flag,
    clock: &Clock,
) -> Result<String> {
    let failed = "ApiKeyCommandFailed";
    let bytes = printed(
        (command, &[]),
        cwd,
        variables,
        (8194, timeout),
        (failed, false),
        (flag, clock),
    )?;
    let key = String::from_utf8(bytes).map_err(|_| Error::new(failed))?;
    // As an MCP server's credential command: what surrounds the key is not it.
    let key = key.trim();
    token(key)?;
    Ok(key.to_owned())
}

/// What `command` prints when run with `words` as its arguments, at most
/// `limit` bytes: run in `/bin/sh` in `cwd` with only `variables` and no
/// startup file (`BASH_ENV`, `ENV`), in its own process group with no input,
/// for at most `timeout`; anything else fails as `failed`, with the last
/// line of its stderr as the reason if `said`. Cancel kills it.
pub fn printed(
    (command, words): (&str, &[String]),
    cwd: &Path,
    variables: &Variables,
    (limit, timeout): (usize, Duration),
    failed: (&'static str, bool),
    (flag, clock): (&Flag, &Clock),
) -> Result<Vec<u8>> {
    let mut shell = Command::new("/bin/sh");
    shell
        .arg("-c")
        .arg(command)
        // The name the line runs under, before what it reads as `$1`.
        .arg("sh")
        .args(words)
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
    let timeout = std::time::Duration::from_secs(cfg.profile.command_timeout_s.0.into());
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
/// A provider's 401, located as a key command's own failure is: the
/// profile and the field, never the command or the key it gave.
pub fn refused_key(cfg: &Config, error: Error) -> Error {
    let command = cfg.profile.api_key_command.as_deref();
    let reason = match command {
        Some(_) => "the provider refused the key the profile's command gave",
        None => "the provider refused the request, and the profile has no key command",
    };
    let error = error.with(Fact::Reason(reason.into()));

    key_failure(cfg, error, command.is_some_and(login))
}

/// `error` of the profile's key command, located: the profile, then the
/// field of the configuration file, and how to log in again when `relogin`.
pub(crate) fn key_failure(cfg: &Config, error: Error, relogin: bool) -> Error {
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

    #[test]
    fn a_refused_key_names_the_field_never_the_command_and_keeps_the_login_advice() {
        let tmp = tempdir();
        let path = tmp.path().join("config.yaml");
        std::fs::write(
            &path,
            r#"profiles: {a: {model: {id: m, provider: {endpoint: https://provider.invalid}}}}"#,
        )
        .unwrap();
        let mut cfg = Config::load(&path, None).unwrap();
        for (command, reason, relogin) in [
            (
                None,
                "the provider refused the request, and the profile has no key command",
                false,
            ),
            (
                Some("echo sk-inline"),
                "the provider refused the key the profile's command gave",
                false,
            ),
            (
                Some("lh auth token"),
                "the provider refused the key the profile's command gave",
                true,
            ),
        ] {
            cfg.profile.api_key_command = command.map(str::to_owned);
            let original = Error::new("HttpStatus")
                .with(Fact::Status(401))
                .with(Fact::Reason("provider words".into()));
            let error = refused_key(&cfg, original.clone());
            assert_eq!(error.name(), original.name());
            for fact in original.facts() {
                assert!(error.facts().contains(fact));
            }
            assert!(error.facts().contains(&Fact::Reason(reason.into())));

            // The command may hold a key inline: the field is named instead.
            let report = error.report(false);
            assert!(report.contains("api_key_command") && !report.contains("sk-inline"));
            assert_eq!(report.contains("run `lh auth login`"), relogin);
        }
    }

    #[test]
    fn a_key_command_runs_with_the_supplied_environment() {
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
    }
}
