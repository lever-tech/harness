//! Shared configuration lookup, the way to the owner, and error presentation.
use super::*;
use lh_daemon::client::{self, Connection, Launch};
use std::time::Duration;

/// How long a liveness probe waits on a listening socket whose backlog is
/// full: the owner is there, and only the look needs a bound.
const PROBE: Duration = Duration::from_millis(100);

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

/// How to reach the owner again, read from an invocation and owned: a
/// reconnect is made on a thread of its own, which outlives the invocation
/// this client was asked with.
pub(super) struct Target {
    host: Option<String>,
    state: PathBuf,
    launch: Launch,
}

impl Target {
    /// Reads what a connection needs, or says what kept it from being read.
    pub(super) fn read(invocation: &Invocation<'_>) -> Result<Self> {
        Ok(Self {
            host: invocation.get("host").map(str::to_owned),
            state: state_dir(invocation)?,
            launch: launch(invocation)?,
        })
    }

    /// Connects under `client`: through the command `--host` names, which
    /// nothing is started for, or to the owner of the state here, started if
    /// there is none. `attended` says a person is at the other end.
    pub(super) fn connect(self, attended: bool, client: Option<String>) -> Result<Connection> {
        ensure_explicit_config(self.launch.config.as_deref())?;

        if let Some(command) = self.host {
            return client::through(&command, attended, client);
        }

        // Refuses to start a daemon here when the configuration it would
        // start with is not there, before a state directory is made.
        let socket = self.state.join(lh_daemon::socket::NAME);
        if !listening(&socket) {
            ensure_config(self.launch.config.as_deref())?;
        }

        let mut launch = self.launch;
        launch.attended = attended;
        launch.client = client;

        let connection = client::connect_or_start_with(&self.state, &launch)?;
        check_daemon_config(launch.config.as_deref(), connection.config().map(Path::new))?;
        Ok(connection)
    }
}

/// Connects to the owner's socket, refusing to start one when the
/// configuration it would start with is missing.
pub(super) fn socket(state: &Path, launch: &Launch) -> Result<std::os::unix::net::UnixStream> {
    ensure_explicit_config(launch.config.as_deref())?;

    let socket = state.join(lh_daemon::socket::NAME);
    if !listening(&socket) {
        ensure_config(launch.config.as_deref())?;
    }
    let connection = client::connect_or_start_with(state, launch)?;
    check_daemon_config(launch.config.as_deref(), connection.config().map(Path::new))?;
    drop(connection);
    client::open_socket(state)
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
    Target::read(invocation)?.connect(attended, client)
}

pub(super) fn config_path(invocation: &Invocation<'_>) -> Result<PathBuf> {
    match invocation.get("config") {
        Some(path) => file::absolute(Path::new(path)),
        None => Ok(Paths::discover()?.config),
    }
}

/// How the file `--config` names, or the person's own, says every provider
/// bills. A report over logs lives without one: the file is read when it is
/// there, and a name it no longer holds is unknown rather than guessed. A
/// file named out loud that cannot be read is an error, not an empty answer.
pub(super) fn billings(invocation: &Invocation<'_>) -> Result<Billings> {
    let path = config_path(invocation)?;

    if invocation.get("config").is_none() && !path.try_exists()? {
        return Ok(Billings::default());
    }
    lh_host::config::Config::billings(&path)
}

/// Validates upfront that an explicit `--config` path exists, even when a
/// daemon is already listening on the socket.
fn ensure_explicit_config(explicit: Option<&Path>) -> Result<()> {
    let Some(path) = explicit else {
        return Ok(());
    };
    if path.try_exists()? {
        return Ok(());
    }
    Err(Error::new(Error::FILE_NOT_FOUND).with(Fact::Path(lh_host::error::home(path))))
}

/// Compares an explicit `--config` path against the configuration path a
/// running daemon reports.
pub(super) fn check_daemon_config(explicit: Option<&Path>, daemon: Option<&Path>) -> Result<()> {
    let (Some(requested), Some(running)) = (explicit, daemon) else {
        return Ok(());
    };
    let same = match (
        std::fs::canonicalize(requested),
        std::fs::canonicalize(running),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => requested == running,
    };
    if same {
        return Ok(());
    }
    Err(Error::new("ConfigMismatch")
        .with(Fact::Reason(format!(
            "daemon is running with {}; restart it or pass another --state-dir",
            lh_host::error::home(running)
        )))
        .with(Fact::Path(lh_host::error::home(requested))))
}

/// Checks that the configuration a new daemon would start with exists.
fn ensure_config(explicit: Option<&Path>) -> Result<()> {
    if explicit.is_some() {
        return ensure_explicit_config(explicit);
    }
    let path = Paths::discover()?.config;
    if path.exists() {
        return Ok(());
    }
    Err(missing_config(&path))
}

/// Whether an owner listens for the state in `state`.
pub(super) fn owned(state: &Path) -> bool {
    listening(&state.join(lh_daemon::socket::NAME))
}

/// Whether an owner listens at `socket`. The name alone proves nothing: an
/// owner that was killed outright leaves it behind, and a connect to it is
/// refused. A listener with no room is an owner too, though a connect is then
/// refused with `EAGAIN` or runs out this probe's wait.
fn listening(socket: &Path) -> bool {
    match lh_host::socket::connect(socket, PROBE) {
        Ok(_) => true,
        Err(error) => error.name() == "Timeout" || error.facts().contains(&Fact::Os(libc::EAGAIN)),
    }
}

/// A missing default config is a setup step, not a typo: say how to make one.
pub(super) fn missing_config(path: &Path) -> Error {
    Error::new("MissingConfiguration").with(Fact::Reason(format!(
        "no configuration at {}: run \"lh\" in a terminal to make one, or \"lh config default\" prints one to start from",
        lh_host::error::home(path)
    )))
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
            Err(missing_config(path))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_config_is_validated_upfront() {
        let dir = lh_testkit::tempdir();
        let existing = dir.path().join("config.yaml");
        std::fs::write(&existing, "").unwrap();
        let missing = dir.path().join("absent.yaml");

        assert!(ensure_explicit_config(None).is_ok());
        assert!(ensure_explicit_config(Some(&existing)).is_ok());

        let err = ensure_explicit_config(Some(&missing)).unwrap_err();
        assert_eq!(err.name(), Error::FILE_NOT_FOUND);
    }

    #[test]
    fn daemon_config_mismatch_helper_compares_canonical_paths() {
        let dir = lh_testkit::tempdir();
        let first = dir.path().join("a.yaml");
        let second = dir.path().join("b.yaml");
        let link = dir.path().join("link.yaml");
        std::fs::write(&first, "").unwrap();
        std::fs::write(&second, "").unwrap();
        std::os::unix::fs::symlink(&first, &link).unwrap();

        assert!(check_daemon_config(None, Some(&first)).is_ok());
        assert!(check_daemon_config(Some(&first), None).is_ok());
        assert!(check_daemon_config(Some(&first), Some(&first)).is_ok());
        assert!(check_daemon_config(Some(&link), Some(&first)).is_ok());

        let err = check_daemon_config(Some(&second), Some(&first)).unwrap_err();
        assert_eq!(err.name(), "ConfigMismatch");
    }
}
