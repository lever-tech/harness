//! The paths a launcher or a sandbox needs: the configuration a daemon reads,
//! the state it keeps, the socket it listens on, and the stored login.
use super::{Invocation, config_path, state_dir};
use lh_core::error::Result;
use lh_host::config::Paths;
use std::io::Write;

/// `lh paths`: the path each command would use, one to a line as `name: path`.
/// Nothing is read or made here: a path that does not exist yet is still the
/// one a command would use.
pub(super) fn run(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let state = state_dir(invocation)?;
    let socket = state.join(lh_daemon::socket::NAME);
    let config = config_path(invocation)?;
    let auth = Paths::discover()?.auth;

    for (name, path) in [
        ("config", config),
        ("state", state),
        ("socket", socket),
        ("auth", auth),
    ] {
        out.write_all(name.as_bytes())?;
        out.write_all(b": ")?;
        out.write_all(path.as_os_str().as_encoded_bytes())?;
        out.write_all(b"\n")?;
    }
    out.flush()?;

    Ok(0)
}
