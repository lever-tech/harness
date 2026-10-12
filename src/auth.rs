//! Credentials: the key an `api_key_command` prints. A ChatGPT login is one
//! such command, `lh auth token`.
pub mod chatgpt;

use crate::{
    cancel::Flag,
    clock::Clock,
    error::{Error, Result},
    executor,
};
use std::{process::Command, time::Duration};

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
    let mut shell = Command::new("/bin/sh");
    shell.arg("-c").arg(command);
    let failed = "ApiKeyCommandFailed";
    let bytes = executor::output(shell, (8193, Duration::from_secs(60)), failed, flag, clock)?;
    let key = String::from_utf8(bytes).map_err(|_| Error::new(failed))?;
    let key = key.strip_suffix('\n').unwrap_or(&key);
    token(key)?;
    Ok(key.to_owned())
}
