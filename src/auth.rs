//! Credentials: the key an `api_key_command` prints, or a ChatGPT login.
pub mod chatgpt;

use crate::{
    cancel::{self, Flag},
    clock::Clock,
    conversation::Status,
    error::{Error, Fact, Result},
    executor,
};
use std::{
    process::{Command, Stdio},
    time::Duration,
};

/// A bearer token: printable ASCII without spaces, at most 8 KiB.
pub fn token(value: &str) -> Result<()> {
    if value.is_empty() || value.len() > 8192 || !value.bytes().all(|b| b > 32 && b < 127) {
        Err(Error::new("InvalidCredential"))
    } else {
        Ok(())
    }
}
/// The key an `api_key_command` prints. It runs under `/bin/sh` in its own
/// process group with no input and its stderr discarded, for at most a minute;
/// one trailing newline is dropped. Cancel kills it.
pub fn command_key(command: &str, flag: &Flag, clock: &Clock) -> Result<String> {
    let failed = || Error::new("ApiKeyCommandFailed");
    let mut shell = Command::new("/bin/sh");
    shell.arg("-c").arg(command).stderr(Stdio::null());
    let (bounds, timeout) = ((8193, 8193), Duration::from_secs(60));
    let mut sink = std::io::sink();
    let run = executor::supervise(
        shell,
        executor::Streams::Stdout,
        &mut sink,
        bounds,
        timeout,
        flag,
        clock,
    )?;
    cancel::check(flag)?;
    if run.status != Status::Exited || !run.exit.is_some_and(|e| e.success()) {
        return Err(match run.exit.and_then(|exit| exit.code()) {
            Some(code) => failed().with(Fact::Detail("exit", code.to_string())),
            None => failed(),
        });
    }
    let key = String::from_utf8(run.whole().ok_or_else(failed)?).map_err(|_| failed())?;
    let key = key.strip_suffix('\n').unwrap_or(&key);
    token(key)?;
    Ok(key.to_owned())
}
