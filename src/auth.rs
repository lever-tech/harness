//! Credentials: the key an `api_key_command` prints. A ChatGPT login is one
//! such command, `lh auth token`.
pub mod chatgpt;

use crate::{
    cancel::Flag,
    clock::Clock,
    error::{Error, Result},
    executor,
};
use std::{
    ffi::OsStr,
    path::Path,
    process::Command,
    sync::{Mutex, PoisonError},
    time::Duration,
};

/// Every key a key command printed in this process, whichever profile's,
/// that some variable of lh's own holds: no command or server lh starts sees
/// one, so a child's key never reaches its parent's commands, nor the other
/// way. Only lh's own variables are passed on, and lh never changes them, so
/// a key no variable holds needs no memory.
static FETCHED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Whether `value` is a key this process fetched.
pub fn fetched(value: &OsStr) -> bool {
    let keys = FETCHED.lock().unwrap_or_else(PoisonError::into_inner);
    keys.iter().any(|key| value == key.as_str())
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
    let mut shell = Command::new("/bin/sh");
    shell.arg("-c").arg(command).current_dir(cwd);
    shell.env_remove("BASH_ENV").env_remove("ENV");
    let failed = "ApiKeyCommandFailed";
    let bytes = executor::output(shell, (8193, timeout), failed, flag, clock)?;
    let key = String::from_utf8(bytes).map_err(|_| Error::new(failed))?;
    let key = key.strip_suffix('\n').unwrap_or(&key);
    token(key)?;
    let held = std::env::vars_os().any(|(_, value)| value == key);
    let mut keys = FETCHED.lock().unwrap_or_else(PoisonError::into_inner);
    if held && !keys.iter().any(|known| known == key) {
        keys.push(key.to_owned());
    }
    Ok(key.to_owned())
}
