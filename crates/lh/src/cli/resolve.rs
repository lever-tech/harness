//! The session a command names, and what the command wants it to be,
//! settled with the owner before any terminal modes change.
use super::Invocation;
use lh_core::{
    argv::SHELL_NAME,
    error::{Error, Fact, Result},
    model::Effort,
};
use lh_daemon::client::{self, Connection};
use lh_session::{
    protocol::{Down, Event, Launch, Up},
    roster::{self, Brief},
};
use std::time::Duration;

/// The tag of the request for a new session.
const CREATE: u64 = 0;

/// The key of the one change a command makes before anything else of its
/// own: every later key of its client is greater.
const SETTLE: u64 = 0;

/// Where the person stands: a new session works from there.
pub(super) fn here() -> Result<String> {
    std::env::current_dir()?
        .into_os_string()
        .into_string()
        .map_err(|_| Error::new("InvalidDirectory"))
}

/// Sends `up` and waits for the first message `take` claims, up to `limit`
/// when given. `seen` gets every message before `take` inspects it.
pub(super) fn ask<T>(
    connection: &mut Connection,
    up: &Up,
    limit: Option<Duration>,
    mut seen: impl FnMut(&Down) -> Result<()>,
    mut take: impl FnMut(Down) -> Option<Result<T>>,
) -> Result<T> {
    connection.send(up)?;

    loop {
        let down = match limit {
            Some(limit) => connection.events.recv_timeout(limit).ok(),
            None => connection.events.recv().ok(),
        };
        let down = down.ok_or_else(|| Error::new("DaemonClosed"))?;
        seen(&down)?;

        if let Some(answer) = take(down) {
            return answer;
        }
    }
}

/// Makes a new session for `invocation`, with `seen` hearing every message
/// that arrives meanwhile.
pub(super) fn create(
    connection: &mut Connection,
    invocation: &Invocation<'_>,
    seen: impl FnMut(&Down) -> Result<()>,
) -> Result<String> {
    let up = Up::Create {
        tag: CREATE,
        profile: invocation.get("profile").unwrap_or_default().into(),
        directory: here()?,
        shells: super::shells(invocation)?,
        auto: invocation.has("auto"),
    };

    ask(
        connection,
        &up,
        Some(client::WAIT),
        seen,
        |down| match down {
            Down::Created {
                tag: CREATE,
                session,
            } => Some(Ok(session)),

            Down::Failed { tag: CREATE, error } => {
                Some(Err(Error::new("SessionNotCreated").with(Fact::Told(error))))
            }

            _ => None,
        },
    )
}

/// What a command line wants of the session it names, before anything is
/// sent to it.
pub(super) struct Wanted {
    name: Option<String>,
    effort: Option<Effort>,
    profile: Option<String>,
    shells: Vec<(Option<String>, String)>,
}

impl Wanted {
    /// Read before anything is asked of anyone: a word that is no effort
    /// or shell changes nothing.
    pub(super) fn read(invocation: &Invocation<'_>) -> Result<Self> {
        Ok(Self {
            name: invocation.get("name").map(str::to_owned),
            effort: super::effort(invocation)?,
            profile: invocation.get("profile").map(str::to_owned),
            shells: super::shells(invocation)?,
        })
    }

    /// Changes `session` to what was wanted, and returns once the owner
    /// took the change. One it refuses is an error, and the session is as
    /// it was: nothing goes to a session that is not what was asked for.
    /// A session `made` for this command has its profile and shells already.
    /// `seen` gets each message that comes meanwhile.
    pub(super) fn settle(
        mut self,
        connection: &mut Connection,
        session: &str,
        made: bool,
        seen: &mut dyn FnMut(&Down) -> Result<()>,
    ) -> Result<()> {
        if made {
            self.profile = None;
            self.shells.clear();
        }

        let mut shells = self.shells.into_iter().map(|(name, target)| Launch {
            name: name.unwrap_or_else(|| SHELL_NAME.to_owned()),
            words: vec![target],
        });
        let first_shell = shells.next();

        if self.name.is_some()
            || self.effort.is_some()
            || self.profile.is_some()
            || first_shell.is_some()
        {
            let up = Up::Set {
                session: session.into(),
                key: SETTLE,
                name: self.name,
                effort: self.effort,
                profile: self.profile,
                shell: first_shell,
                switch: None,
            };
            apply(connection, session, &up, &mut *seen)?;
        }

        for shell in shells {
            let up = Up::Set {
                session: session.into(),
                key: SETTLE,
                name: None,
                effort: None,
                profile: None,
                shell: Some(shell),
                switch: None,
            };
            apply(connection, session, &up, &mut *seen)?;
        }

        Ok(())
    }
}

/// Sends one `Up::Set` keyed with `SETTLE` and waits for the owner's verdict.
fn apply(
    connection: &mut Connection,
    session: &str,
    up: &Up,
    seen: &mut dyn FnMut(&Down) -> Result<()>,
) -> Result<()> {
    ask(connection, up, Some(client::WAIT), seen, |down| {
        let Down::Event { session: of, event } = down else {
            return None;
        };

        match event {
            Event::Taken { key: SETTLE, .. } if of == session => Some(Ok(())),

            Event::Refused {
                key: SETTLE, error, ..
            } if of == session => Some(Err(Error::new("SessionNotSet").with(Fact::Told(error)))),

            _ => None,
        }
    })
}

/// Takes the initial inventory of a fresh watch.
pub(super) fn watch(connection: &mut Connection) -> Result<Vec<Brief>> {
    connection.send(&Up::Watch)?;

    match connection.events.recv_timeout(client::WAIT) {
        Ok(Down::Briefs { briefs }) => Ok(briefs),
        Ok(_) => Err(Error::new("DaemonProtocol")),
        Err(_) => Err(Error::new("DaemonClosed")),
    }
}

/// An exact id wins; otherwise a unique beginning at the same tree depth names it.
pub(super) fn session(connection: &mut Connection, text: &str) -> Result<String> {
    brief(connection, text).map(|brief| brief.id)
}

/// The resolved session's brief, so callers know its current profile too.
pub(super) fn brief(connection: &mut Connection, text: &str) -> Result<Brief> {
    let briefs = watch(connection)?;

    if let Some(found) = briefs.iter().find(|brief| brief.id == text) {
        return Ok(found.clone());
    }

    let depth = text.matches('/').count();
    let matches: Vec<_> = briefs
        .iter()
        .filter(|brief| brief.id.starts_with(text) && brief.id.matches('/').count() == depth)
        .collect();

    match matches.as_slice() {
        [one] => Ok((*one).clone()),
        [] => {
            Err(Error::new("SessionNotOpened")
                .with(Fact::Reason(format!("UnknownSession: {text}"))))
        }
        _ => {
            // Include quiet children of the named tree as well as its visible rows.
            let ids = roster::list(&briefs, Some(text))
                .into_iter()
                .filter(|(_, brief)| {
                    brief.id.starts_with(text) && brief.id.matches('/').count() == depth
                })
                .take(8)
                .map(|(_, brief)| brief.id.as_str())
                .collect::<Vec<_>>();

            Err(Error::new("SessionAmbiguous").with(Fact::Detail("sessions", ids.join(", "))))
        }
    }
}
