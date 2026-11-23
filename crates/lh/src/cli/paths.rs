//! The paths a launcher or a sandbox needs: the configuration a daemon reads,
//! the state it keeps, the socket it listens on, its log, and the stored login.
use super::{Invocation, auth_dir, config_path, invalid, state_dir};
use lh_core::error::Result;
use lh_host::output;
use serde_json::{Map, Value};
use std::io::Write;

/// `lh paths`: the path each command would use, one to a line as `name: path`,
/// a single raw path when `NAME` is given, or a JSON object with `--json`.
/// Nothing is read or made here: a path that does not exist yet is still the
/// one a command would use.
pub(super) fn run(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let state = state_dir(invocation)?;
    let socket = state.join(lh_daemon::socket::NAME);
    let log = state.join("daemon.log");
    let config = config_path(invocation)?;
    let auth = auth_dir(invocation)?;

    let entries = [
        ("config", config),
        ("state", state),
        ("socket", socket),
        ("log", log),
        ("auth", auth),
    ];

    if let Some(&wanted) = invocation.values.first() {
        let Some((_, path)) = entries.iter().find(|(name, _)| *name == wanted) else {
            return Err(invalid(wanted, Some(invocation.spec)));
        };

        if invocation.has("json") {
            let mut object = Map::new();
            object.insert(
                wanted.to_owned(),
                Value::String(path.to_string_lossy().into()),
            );
            output::json(out, &Value::Object(object))?;
            return Ok(0);
        }

        out.write_all(path.as_os_str().as_encoded_bytes())?;
        out.write_all(b"\n")?;
        out.flush()?;
        return Ok(0);
    }

    if invocation.has("json") {
        let mut object = Map::new();
        for (name, path) in entries {
            object.insert(
                name.to_owned(),
                Value::String(path.to_string_lossy().into()),
            );
        }
        output::json(out, &Value::Object(object))?;
        return Ok(0);
    }

    for (name, path) in entries {
        out.write_all(name.as_bytes())?;
        out.write_all(b": ")?;
        out.write_all(path.as_os_str().as_encoded_bytes())?;
        out.write_all(b"\n")?;
    }
    out.flush()?;

    Ok(0)
}
