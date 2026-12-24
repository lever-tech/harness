//! Credentials: the key an `api_key_command` prints. A ChatGPT login is one
//! such command, `lh auth token`.
pub mod chatgpt;

use crate::{
    cancel::Flag,
    clock::Clock,
    executor::{self, Variables},
};
use crate::{config::Config, error::PathLabel};
use lh_core::time::Wall;
use lh_core::{
    error::{Error, Fact, Result},
    lock,
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};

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
        command,
        cwd,
        variables,
        (8194, timeout),
        failed,
        (flag, clock),
    )?;
    let key = String::from_utf8(bytes).map_err(|_| Error::new(failed))?;
    // As an MCP server's credential command: what surrounds the key is not it.
    let key = key.trim();
    token(key)?;
    Ok(key.to_owned())
}

/// What `command` prints, at most `limit` bytes: run in `/bin/sh` in `cwd`
/// with only `variables` and no startup file (`BASH_ENV`, `ENV`), in its own
/// process group with no input, for at most `timeout`; anything else fails as
/// `failed`. Cancel kills it.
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

/// The variable a command of the form `printenv NAME` prints, and only of
/// that form: any other may hold a key inline, and none of it is shown.
fn printed_variable(command: &str) -> Option<&str> {
    let mut words = command.split_whitespace();
    let (program, name) = (words.next()?, words.next()?);
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let named = program == "printenv" && words.next().is_none() && name.bytes().all(plain);

    named.then_some(name)
}

/// Whether `variables` hold something under `name`.
fn set(variables: &Variables, name: &str) -> bool {
    variables
        .iter()
        .any(|(variable, value)| variable == name && !value.is_empty())
}

/// Why `command` cannot give a key, as far as that is seen without running
/// it: the variable it prints is not set, or no login is saved in `login`.
pub fn unmet(command: &str, variables: &Variables, login: &Path) -> Option<String> {
    if command.split_whitespace().eq(["lh", "auth", "token"]) {
        return (!chatgpt::saved(login)).then(|| "not signed in, run `lh auth login`".into());
    }
    let name = printed_variable(command)?;

    (!set(variables, name)).then(|| format!("{name} is not set"))
}

/// `command` with the `lh` of a login as this very program: a login works
/// where `lh` is on no `PATH`, and never through another version. A program
/// replaced since it started is not there to run: the command stays as it is.
fn own(command: &str, program: &Path) -> Option<String> {
    let rest = command.trim_start().strip_prefix("lh")?;
    let program = program.to_str().filter(|_| program.is_file())?;

    login(command).then(|| format!("{}{rest}", lh_core::text::shell_word(program)))
}

/// The key `command` prints, run on this machine in the config's directory,
/// for at most `API_KEY_TIMEOUT_S`: never through the environment,
/// so the key stays here, and never in the project, so a relative helper
/// path cannot be one the project put there.
/// A failure names the profile and the field, never the command, which may
/// hold a key inline; `lh auth token` exiting 5 asks for a new login.
pub fn api_key(cfg: &Config, command: &str, flag: &Flag, clock: &Clock) -> Result<String> {
    let timeout = std::time::Duration::from_secs(lh_config::settings::API_KEY_TIMEOUT_S.into());
    let dir = directory(cfg);
    let program = std::env::current_exe().unwrap_or_default();
    let own = own(command, &program);
    let run = own.as_deref().unwrap_or(command);

    command_key_with_environment(run, dir, &cfg.variables, timeout, flag, clock).map_err(|error| {
        let exit = Fact::Detail("exit", RELOGIN.to_string());
        match error.name() {
            Error::CANCELLED => error,
            "ApiKeyCommandFailed" if login(command) && error.facts().contains(&exit) => {
                key_failure(cfg, Error::new("LoginRequired"), true)
            }
            _ => key_failure(cfg, unset(cfg, command, error), false),
        }
    })
}

/// `error` with the variable that was not there to print, where that is why.
/// The daemon has the variables it started with, so one set since is seen
/// only by a daemon started after it.
fn unset(cfg: &Config, command: &str, error: Error) -> Error {
    let missing = printed_variable(command).filter(|name| !set(&cfg.variables, name));
    let Some(name) = missing else {
        return error;
    };
    let reason = format!("{name} is not set where the daemon started");
    let fix = format!(
        "set it, leave lh, end the daemon with `kill {}`, and start lh again",
        std::process::id()
    );

    error
        .with(Fact::Reason(reason))
        .with(Fact::Detail("fix", fix))
}
/// The keys key commands printed, each used for `API_KEY_HOLD_S` before its
/// command runs again, so a request does not wait on a decrypt each time, nor
/// do many at once each run it: one fetches and the rest wait for its key.
/// A key the provider refused is dropped, and a failure is never held.
/// `lh auth token` runs at every request: it holds its own token and knows
/// when it expires, which a key held here would outlive.
/// Held only in memory, by the command, where it runs and the variables it
/// sees, since each may change what it prints. Deliberately not Debug.
pub struct Keys(Mutex<BTreeMap<Name, Arc<Mutex<Option<Held>>>>>);
type Name = (PathBuf, String, [u8; 32]);
struct Held {
    key: String,
    /// When it was printed, by the wall: a clock that went back makes it stale.
    at_ms: Wall,
}
impl Default for Keys {
    fn default() -> Self {
        Self::new()
    }
}
impl Keys {
    pub const fn new() -> Self {
        Self(Mutex::new(BTreeMap::new()))
    }

    /// The key `command` prints for `cfg`, the one held while it is fresh.
    pub fn key(&self, cfg: &Config, command: &str, flag: &Flag, clock: &Clock) -> Result<String> {
        if login(command) {
            return api_key(cfg, command, flag, clock);
        }
        let hold = u64::from(lh_config::settings::API_KEY_HOLD_S) * 1000;
        let now = clock.wall();
        let fresh = |held: &Held| now >= held.at_ms && now.since(held.at_ms) < hold;

        let slot = {
            let mut slots = lock(&self.0);
            // What went stale goes, so commands a config no longer names
            // are not kept; a slot in use stays. In use is held by a request,
            // locked yet or not: every hold is taken under this lock, so a
            // count of one here is a slot nobody else can reach, and one
            // dropped between a request taking it and locking it would leave
            // that request and the next to each run the command.
            slots.retain(|_, slot| {
                Arc::strong_count(slot) > 1 || lock(slot).as_ref().is_some_and(fresh)
            });
            slots.entry(name(cfg, command)).or_default().clone()
        };
        let mut held = lock(&slot);
        if let Some(held) = held.as_ref().filter(|held| fresh(held)) {
            return Ok(held.key.clone());
        }

        let key = api_key(cfg, command, flag, clock)?;
        *held = Some(Held {
            key: key.clone(),
            at_ms: clock.wall(),
        });
        Ok(key)
    }

    /// Drops the key `command` gave for `cfg`: the provider refused it.
    pub fn refused(&self, cfg: &Config, command: &str) {
        lock(&self.0).remove(&name(cfg, command));
    }
}

/// What a held key is known by: the command, where it runs, and a digest of
/// the variables it sees, which are not kept.
fn name(cfg: &Config, command: &str) -> Name {
    let mut seen = Vec::new();
    for (variable, value) in cfg.variables.iter() {
        for part in [variable, value] {
            seen.extend_from_slice(&(part.len() as u64).to_le_bytes());
            seen.extend_from_slice(part.as_encoded_bytes());
        }
    }
    let digest = crate::file::sha256(&seen);

    (directory(cfg).to_owned(), command.to_owned(), digest)
}

/// Where a config's key commands run.
fn directory(cfg: &Config) -> &Path {
    cfg.path.parent().unwrap_or(Path::new("/"))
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
    fn what_a_key_command_lacks_is_seen_without_running_it() {
        let tmp = tempdir();
        let variables = Variables::new(vec![
            ("SET".into(), "synthetic".into()),
            ("EMPTY".into(), "".into()),
        ]);
        let unmet = |command: &str| unmet(command, &variables, tmp.path());

        assert_eq!(unmet("printenv SET"), None);
        assert_eq!(unmet("printenv EMPTY").unwrap(), "EMPTY is not set");
        assert_eq!(unmet(" printenv  GONE ").unwrap(), "GONE is not set");

        // Nothing is said of a command that is not read whole.
        for other in ["printenv GONE | tr a b", "printenv sk-inline", "echo GONE"] {
            assert_eq!(unmet(other), None, "{other}");
        }

        assert!(unmet("lh auth token").unwrap().contains("lh auth login"));
        assert_eq!(unmet("lh auth token --auth-dir elsewhere"), None);
        std::fs::write(tmp.path().join("credentials.json"), "{}").unwrap();
        assert_eq!(unmet("lh auth token"), None);
    }

    #[test]
    fn a_login_runs_this_program_and_every_other_command_as_written() {
        let tmp = tempdir();
        let program = tmp.path().join("my lh");
        let command = "lh auth token --auth-dir x";
        assert_eq!(own(command, &program), None, "a program that is gone");

        std::fs::write(&program, "").unwrap();
        assert_eq!(
            own(command, &program).unwrap(),
            format!("'{}' auth token --auth-dir x", program.display())
        );
        for other in ["/opt/lh auth token", "lhx auth token", "lh auth login"] {
            assert_eq!(own(other, &program), None, "{other}");
        }
    }

    #[test]
    fn a_refused_key_names_the_field_never_the_command_and_keeps_the_login_advice() {
        let tmp = tempdir();
        let path = tmp.path().join("config.yaml");
        std::fs::write(
            &path,
            r#"profiles: {a: {model: {id: m, provider: {endpoint: https://provider.invalid}}}}"#,
        )
        .unwrap();
        let mut cfg = Config::load(&path, None, None).unwrap();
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

    /// A config whose key command counts its runs in `runs` and prints
    /// `key-N`, where N is how many ran before it.
    fn counting(tmp: &Path, command: Option<String>) -> Config {
        let path = tmp.join("config.yaml");
        std::fs::write(
            &path,
            r#"profiles: {a: {model: {id: m, provider: {endpoint: https://provider.invalid}}}}"#,
        )
        .unwrap();
        let mut cfg = Config::load(&path, None, None).unwrap();
        let runs = tmp.join("runs");
        let counted = format!(
            "n=$(cat '{0}' 2>/dev/null || echo 0); echo $((n + 1)) > '{0}'; echo key-$n",
            runs.display()
        );
        cfg.profile.api_key_command = Some(command.unwrap_or(counted));
        cfg
    }

    #[test]
    fn a_key_is_held_until_it_is_stale_or_refused() {
        if !Path::new("/bin/sh").is_file() {
            eprintln!("skipping: /bin/sh is not available");
            return;
        }
        let tmp = tempdir();
        let cfg = counting(tmp.path(), None);
        let command = cfg.profile.api_key_command.clone().unwrap();
        let (flag, clock) = (Flag::new(false), Clock::test(None));
        let keys = Keys::new();
        let key = || keys.key(&cfg, &command, &flag, &clock).unwrap();

        assert_eq!(key(), "key-0");
        assert_eq!(key(), "key-0", "held: the command does not run again");

        let hold = u64::from(lh_config::settings::API_KEY_HOLD_S);
        clock.advance(Duration::from_secs(hold - 1));
        assert_eq!(key(), "key-0", "still fresh a second before the hold ends");
        clock.advance(Duration::from_secs(1));
        assert_eq!(key(), "key-1", "stale once the hold ends");

        keys.refused(&cfg, &command);
        assert_eq!(key(), "key-2", "a refused key is not sent again");

        // Another directory is another command's key.
        let other = tempdir();
        let mut moved = counting(other.path(), None);
        moved.profile.api_key_command = Some(command.clone());
        assert_eq!(keys.key(&moved, &command, &flag, &clock).unwrap(), "key-3");
        assert_eq!(key(), "key-2");
    }

    #[test]
    fn a_failure_is_not_held_and_a_login_is_never_held() {
        if !Path::new("/bin/sh").is_file() {
            eprintln!("skipping: /bin/sh is not available");
            return;
        }
        let tmp = tempdir();
        let marker = tmp.path().join("ok");
        let command = format!("[ -e '{}' ] && echo good", marker.display());
        let cfg = counting(tmp.path(), Some(command.clone()));
        let (flag, clock) = (Flag::new(false), Clock::test(None));
        let keys = Keys::new();

        let failed = keys.key(&cfg, &command, &flag, &clock).unwrap_err();
        assert_eq!(failed.name(), "ApiKeyCommandFailed");
        std::fs::write(&marker, "").unwrap();
        assert_eq!(keys.key(&cfg, &command, &flag, &clock).unwrap(), "good");

        // `lh auth token` keeps its own token: it runs at every request. A
        // stand-in of that name counts its runs.
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let runs = tmp.path().join("logins");
        let script = format!(
            "#!/bin/sh\nn=$(cat '{0}' 2>/dev/null || echo 0); echo $((n + 1)) > '{0}'; echo token-$n\n",
            runs.display()
        );
        let lh = bin.join("lh");
        std::fs::write(&lh, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&lh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let login = format!("{} auth token", lh.display());
        assert!(super::login(&login));
        let cfg = counting(tmp.path(), Some(login.clone()));
        assert_eq!(keys.key(&cfg, &login, &flag, &clock).unwrap(), "token-0");
        assert_eq!(keys.key(&cfg, &login, &flag, &clock).unwrap(), "token-1");
    }

    #[test]
    fn requests_at_once_share_one_run_of_the_command() {
        if !Path::new("/bin/sh").is_file() {
            eprintln!("skipping: /bin/sh is not available");
            return;
        }
        // A slot dropped between one request taking it and locking it gave
        // two runs within five rounds each time it was tried: one round may
        // miss it, and these leave little room to.
        for round in 0..32 {
            let tmp = tempdir();
            let cfg = counting(tmp.path(), None);
            let command = cfg.profile.api_key_command.clone().unwrap();
            let (flag, clock) = (Flag::new(false), Clock::test(None));
            let keys = Keys::new();

            let got: Vec<String> = std::thread::scope(|scope| {
                let threads: Vec<_> = (0..8)
                    .map(|_| scope.spawn(|| keys.key(&cfg, &command, &flag, &clock).unwrap()))
                    .collect();
                threads.into_iter().map(|t| t.join().unwrap()).collect()
            });

            assert!(
                got.iter().all(|key| key == "key-0"),
                "round {round}: {got:?}"
            );
            let runs = std::fs::read_to_string(tmp.path().join("runs")).unwrap();
            assert_eq!(runs.trim(), "1", "round {round}: one run for all eight");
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
