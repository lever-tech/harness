//! The paths a launcher or a sandbox needs: the configuration a daemon reads,
//! the state it keeps, the socket it listens on, its log, and the stored login.
use super::{Invocation, auth_dir, config_path, invalid, state_dir};
use lh_core::error::{Fact, Result};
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
    let log = state.join(lh_daemon::socket::LOG);
    let config = config_path(invocation)?;
    let auth = auth_dir(invocation)?;

    let entries = [
        ("config", config),
        ("state", state),
        ("socket", socket),
        ("log", log),
        ("auth", auth),
    ];

    let selected: &[(&str, std::path::PathBuf)] = match invocation.values.first() {
        Some(&wanted) => {
            let Some(index) = entries.iter().position(|(name, _)| *name == wanted) else {
                let names = entries
                    .iter()
                    .map(|(name, _)| *name)
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(
                    invalid(wanted, Some(invocation.spec)).with(Fact::Detail("names", names))
                );
            };
            &entries[index..=index]
        }
        None => &entries,
    };

    if invocation.has("json") {
        let mut object = Map::new();
        for (name, path) in selected {
            object.insert(
                (*name).to_owned(),
                Value::String(path.to_string_lossy().into()),
            );
        }
        output::json(out, &Value::Object(object))?;
        return Ok(0);
    }

    if let [(_, path)] = selected {
        out.write_all(path.as_os_str().as_encoded_bytes())?;
        out.write_all(b"\n")?;
        out.flush()?;
        return Ok(0);
    }

    for (name, path) in selected {
        out.write_all(name.as_bytes())?;
        out.write_all(b": ")?;
        out.write_all(path.as_os_str().as_encoded_bytes())?;
        out.write_all(b"\n")?;
    }
    out.flush()?;

    Ok(0)
}
