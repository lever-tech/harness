//! Shared configuration lookup, the way to the owner, and error presentation.
use super::*;
use lh_daemon::client::{self, Connection, Launch};

/// The state directory `--state-dir` names, or lh's own.
pub(super) fn state_dir(invocation: &Invocation<'_>) -> Result<PathBuf> {
    let named = invocation.get("state-dir").map(PathBuf::from);

    named.map_or_else(lh_host::config::state_root, Ok)
}

/// How an owner here is started if there is none: by this lh, with the
/// configuration `--config` names.
pub(super) fn launch(invocation: &Invocation<'_>) -> Result<Launch> {
    let mut launch = Launch::current()?;

    if invocation.has("config") {
        launch.config = Some(config_path(invocation)?);
    }

    Ok(launch)
}

/// The connection of every client command: to the owner the command of
/// `--host` reaches, with nothing started and no state read here, or to
/// the one that holds the state here, started if there is none. `client`
/// is the name of a client that comes back as the one it was.
pub(super) fn connect(
    invocation: &Invocation<'_>,
    attended: bool,
    client: Option<String>,
) -> Result<Connection> {
    if let Some(command) = invocation.get("host") {
        return client::through(command, attended, client);
    }

    let mut launch = launch(invocation)?;
    launch.attended = attended;
    launch.client = client;

    client::connect_or_start_with(&state_dir(invocation)?, &launch)
}

pub(super) fn config_path(invocation: &Invocation<'_>) -> Result<PathBuf> {
    match invocation.get("config") {
        Some(path) => file::absolute(Path::new(path)),
        None => Ok(Paths::discover()?.config),
    }
}

/// Refuses a command that would start a daemon here when the configuration it
/// would start it with is not there: the error is the one a missing file gets,
/// said before the daemon is asked for or a state directory is made. One that
/// `--host` reaches has a configuration of its own, and where a daemon already
/// listens that daemon has read one.
pub(super) fn ensure_config(invocation: &Invocation<'_>) -> Result<()> {
    if invocation.has("host") {
        return Ok(());
    }

    let socket = state_dir(invocation)?.join(lh_daemon::socket::NAME);
    if socket.try_exists()? {
        return Ok(());
    }

    let path = config_path(invocation)?;
    if path.exists() {
        return Ok(());
    }

    missing(Err(Error::new(Error::FILE_NOT_FOUND)), &path, invocation)
}

/// A missing default config is a setup step, not a typo: say how to make one.
/// Another file that is missing keeps its own error.
pub(super) fn missing<T>(loaded: Result<T>, path: &Path, invocation: &Invocation<'_>) -> Result<T> {
    match loaded {
        Err(error)
            if error.name() == Error::FILE_NOT_FOUND
                && !invocation.has("config")
                && !path.exists() =>
        {
            Err(
                Error::new("MissingConfiguration").with(Fact::Reason(format!(
                    "no configuration at {}: \"lh config default\" prints one to start from",
                    lh_host::error::home(path)
                ))),
            )
        }
        result => result,
    }
}
/// The error's name and the facts that locate it; with `LH_DEBUG` set, also
/// where in lh it was made.
pub(super) fn failure(error: Error) -> u8 {
    if error.name() == "BrokenPipe" && output::Stdout::closed() {
        return exit_code(error.name());
    }
    let debug = std::env::var_os("LH_DEBUG").is_some();
    let _ = writeln!(std::io::stderr(), "lh: {}", error.report(debug));
    if cancel::check(&cancel::CANCELLED).is_err() {
        return 130;
    }
    exit_code(error.name())
}
pub(super) fn exit_code(name: &str) -> u8 {
    Class::of(name).exit_code()
}
