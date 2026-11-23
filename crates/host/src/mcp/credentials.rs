//! Static, argv or OAuth proofs. Only headers cross into the HTTP transport.
use super::{Credentials, Failure, Until, oauth, store::Store};
use crate::{clock::Clock, executor};
use lh_config::layer::RemoteMcp;
use lh_core::{
    argv::Argv,
    error::{Error, Fact, Result},
};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::Command,
};

/// Host bindings copied as data; constructing them never fetches a credential.
#[derive(Clone)]
pub(super) struct Context {
    state: Option<PathBuf>,
    directory: PathBuf,
    environment: Vec<(OsString, OsString)>,
}
impl Context {
    pub(super) fn from_config(config: &crate::config::Config) -> Self {
        let environment = config.variables.as_slice().to_vec();
        let var = |name: &str| {
            environment
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| PathBuf::from(v))
                .filter(|p| p.is_absolute())
        };
        let state = var("XDG_STATE_HOME")
            .or_else(|| var("HOME").map(|p| p.join(".local/state")))
            .map(|p| p.join("lh"));
        Self {
            state,
            directory: config.path.parent().unwrap_or(Path::new("/")).into(),
            environment,
        }
    }
}

pub(super) struct Static(pub(super) Vec<(String, String)>);
impl Credentials for Static {
    fn headers(
        &mut self,
        _until: Until<'_>,
    ) -> std::result::Result<Vec<(String, String)>, Failure> {
        Ok(self.0.clone())
    }
    fn refused(&mut self, _challenge: &str) {}
}

struct Native {
    static_headers: Vec<(String, String)>,
    source: Source,
    clock: Clock,
    #[cfg(test)]
    printed: Option<std::collections::VecDeque<Result<Vec<u8>>>>,
}
enum Source {
    Command {
        command: Argv,
        context: Context,
        cached: Option<String>,
    },
    OAuth(Box<oauth::OAuth>),
}
impl Credentials for Native {
    fn headers(&mut self, until: Until<'_>) -> std::result::Result<Vec<(String, String)>, Failure> {
        let token = (|| {
            check(&self.clock, until)?;
            match &mut self.source {
                Source::Command {
                    command,
                    context,
                    cached,
                } => {
                    if cached.is_none() {
                        #[cfg(test)]
                        let printed = self
                            .printed
                            .as_mut()
                            .map(|q| q.pop_front().expect("finite credential command transcript"));
                        #[cfg(not(test))]
                        let printed: Option<Result<Vec<u8>>> = None;
                        *cached = Some(match printed {
                            Some(output) => token_output(output)?,
                            None => command_token(command, context, &self.clock, until)?,
                        });
                    }
                    Ok(cached.as_ref().expect("filled").clone())
                }
                Source::OAuth(oauth) => oauth.token(until),
            }
        })()
        .map_err(failure)?;
        check(&self.clock, until).map_err(failure)?;
        let mut headers = self.static_headers.clone();
        headers.push(("authorization".into(), format!("Bearer {token}")));
        Ok(headers)
    }
    fn refused(&mut self, _challenge: &str) {
        match &mut self.source {
            Source::Command { cached, .. } => *cached = None,
            Source::OAuth(oauth) => oauth.refused(),
        }
    }
    fn identity(&self) -> Option<super::Identity> {
        match &self.source {
            Source::Command { .. } => None,
            Source::OAuth(oauth) => oauth.identity(),
        }
    }
}

pub(super) fn make(
    remote: &RemoteMcp,
    context: Option<&Context>,
    name: &str,
    clock: &Clock,
) -> Result<Box<dyn Credentials>> {
    let headers: Vec<_> = remote
        .headers
        .iter()
        .map(|(n, v)| (n.clone(), v.clone()))
        .collect();
    let source = if let Some(command) = &remote.credential_command {
        Source::Command {
            command: command.clone(),
            context: context
                .ok_or(Error::new("CredentialContextUnavailable"))?
                .clone(),
            cached: None,
        }
    } else if remote.oauth.is_some() {
        let state = context
            .and_then(|c| c.state.as_ref())
            .ok_or(Error::new("StatePathUnavailable"))?;
        Source::OAuth(Box::new(oauth::OAuth::new(
            remote,
            Store::new(state, name, remote)?,
            clock,
        )?))
    } else {
        return Ok(Box::new(Static(headers)));
    };
    Ok(Box::new(Native {
        static_headers: headers,
        source,
        clock: clock.clone(),
        #[cfg(test)]
        printed: None,
    }))
}

fn command_token(
    argv: &Argv,
    context: &Context,
    clock: &Clock,
    until: Until<'_>,
) -> Result<String> {
    check(clock, until)?;
    let mut command = Command::new(&argv.program);
    command
        .args(&argv.args)
        .current_dir(&context.directory)
        .env_clear()
        .envs(context.environment.iter().cloned());
    let timeout = until.0.saturating_duration_since(clock.now());
    let output = executor::output(
        command,
        (8194, timeout),
        "McpCredentialCommandFailed",
        until.1,
        clock,
    );
    check(clock, until)?;
    token_output(output)
}

fn token_output(output: Result<Vec<u8>>) -> Result<String> {
    let bytes = output.map_err(|error| {
        if error.facts().contains(&Fact::Detail("exit", "5".into())) {
            Error::new("LoginRequired")
        } else {
            safe(error)
        }
    })?;
    if bytes.len() > 8194 {
        return Err(Error::new("InvalidCredential"));
    }
    let text = String::from_utf8(bytes).map_err(|_| Error::new("InvalidCredential"))?;
    let token = text.trim();
    access_token(token)?;
    Ok(token.into())
}

/// RFC 6750 b64token; retained unchanged from the owner's validated helper.
pub(super) fn access_token(value: &str) -> Result<()> {
    if value.is_empty() || value.len() > 8192 {
        return Err(Error::new("InvalidCredential"));
    }
    let prefix = value.trim_end_matches('=');
    if prefix.is_empty()
        || !prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/".contains(&b))
    {
        return Err(Error::new("InvalidCredential"));
    }
    Ok(())
}
pub(super) fn check(clock: &Clock, until: Until<'_>) -> Result<()> {
    crate::cancel::check(until.1)?;
    if clock.now() >= until.0 {
        return Err(Error::new("RequestTimeout"));
    }
    Ok(())
}
fn safe(error: Error) -> Error {
    Error::new(error.name())
}
pub(super) fn failure(error: Error) -> Failure {
    match error.name() {
        Error::CANCELLED => Failure::Cancelled,
        "RequestTimeout" => Failure::Timeout,
        "LoginRequired" => Failure::Failed("sign in".into()),
        _ => Failure::Failed("MCP credentials unavailable".into()),
    }
}

pub(super) fn login(
    remote: &RemoteMcp,
    context: &Context,
    name: &str,
    clock: &Clock,
    until: Until<'_>,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    let state = context
        .state
        .as_ref()
        .ok_or(Error::new("StatePathUnavailable"))?;
    oauth::OAuth::new(remote, Store::new(state, name, remote)?, clock)?
        .login(until, out)
        .map_err(safe)
}
pub(super) fn logout(
    remote: &RemoteMcp,
    context: &Context,
    name: &str,
    clock: &Clock,
    until: Until<'_>,
) -> Result<()> {
    let state = context
        .state
        .as_ref()
        .ok_or(Error::new("StatePathUnavailable"))?;
    Store::new(state, name, remote)?
        .lock(clock, until)?
        .clear()?;
    Ok(())
}

#[derive(Clone)]
pub(super) struct Shared(std::sync::Arc<std::sync::Mutex<Box<dyn Credentials>>>);
impl Shared {
    pub(super) fn new(credentials: Box<dyn Credentials>) -> Self {
        Self(std::sync::Arc::new(std::sync::Mutex::new(credentials)))
    }
}
impl Credentials for Shared {
    fn headers(&mut self, until: Until<'_>) -> std::result::Result<Vec<(String, String)>, Failure> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .headers(until)
    }
    fn refused(&mut self, challenge: &str) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .refused(challenge);
    }
    fn identity(&self) -> Option<super::Identity> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .identity()
    }
    fn acquire(
        &mut self,
        until: Until<'_>,
    ) -> std::result::Result<(Vec<(String, String)>, Option<super::Identity>), Failure> {
        let mut inner = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let headers = inner.headers(until)?;
        let identity = inner.identity();
        Ok((headers, identity))
    }
}

#[cfg(test)]
#[path = "tests/credentials.rs"]
mod tests;
