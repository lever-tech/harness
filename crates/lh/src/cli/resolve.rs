//! The session a command names, and what the command wants it to be,
//! settled with the owner before any terminal modes change.
use super::Invocation;
use lh_core::{
    error::{Error, Fact, Result},
    model::Effort,
};
use lh_daemon::client::{self, Connection};
use lh_host::clock::Clock;
use lh_session::{
    protocol::{Down, Event, Launch, Up},
    roster::{self, Brief},
};
use std::{
    sync::mpsc::{Receiver, RecvTimeoutError},
    time::Duration,
};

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

/// Sends `up` and waits for the first message `take` claims, within a total
/// `limit` when given. `seen` gets every message before `take` inspects it.
pub(super) fn ask<T>(
    connection: &mut Connection,
    up: &Up,
    limit: Option<Duration>,
    seen: impl FnMut(&Down) -> Result<()>,
    take: impl FnMut(Down) -> Option<Result<T>>,
) -> Result<T> {
    connection.send(up)?;

    let clock = Clock::from_env();
    wait_for(&connection.events, &clock, limit, seen, take)
}

/// Receives from `events` until `take` claims a message, bounded by a single
/// total `limit` deadline when given so unrelated messages never reset the wait.
fn wait_for<T>(
    events: &Receiver<Down>,
    clock: &Clock,
    limit: Option<Duration>,
    mut seen: impl FnMut(&Down) -> Result<()>,
    mut take: impl FnMut(Down) -> Option<Result<T>>,
) -> Result<T> {
    let deadline = limit.map(|limit| clock.now() + limit);

    loop {
        let down = match deadline {
            Some(deadline) => {
                let left = deadline.saturating_duration_since(clock.now());
                if left.is_zero() {
                    return Err(Error::new("Timeout"));
                }
                match events.recv_timeout(left) {
                    Ok(down) => down,
                    Err(RecvTimeoutError::Timeout) => return Err(Error::new("Timeout")),
                    Err(RecvTimeoutError::Disconnected) => return Err(Error::new("DaemonClosed")),
                }
            }
            None => events.recv().map_err(|_| Error::new("DaemonClosed"))?,
        };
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

        if self.shells.len() > 1 {
            return Err(super::invalid(
                "at most one --shell may be given for an existing session",
                None,
            ));
        }

        let shell = self.shells.into_iter().next().map(|(name, target)| Launch {
            // An empty name resolves on the owner to the profile's first shell.
            name: name.unwrap_or_default(),
            words: vec![target],
        });

        if self.name.is_none() && self.effort.is_none() && self.profile.is_none() && shell.is_none()
        {
            return Ok(());
        }

        let up = Up::Set {
            session: session.into(),
            key: SETTLE,
            name: self.name,
            effort: self.effort,
            profile: self.profile,
            shell,
            switch: None,
        };

        ask(connection, &up, Some(client::WAIT), seen, |down| {
            let Down::Event { session: of, event } = down else {
                return None;
            };

            match event {
                Event::Taken { key: SETTLE, .. } if of == session => Some(Ok(())),

                Event::Refused {
                    key: SETTLE, error, ..
                } if of == session => {
                    Some(Err(Error::new("SessionNotSet").with(Fact::Told(error))))
                }

                _ => None,
            }
        })
    }
}

/// Takes the initial inventory of a fresh watch.
pub(super) fn watch(connection: &mut Connection) -> Result<Vec<Brief>> {
    connection.send(&Up::Watch)?;

    match connection.events.recv_timeout(client::WAIT) {
        Ok(Down::Briefs { briefs }) => Ok(briefs),
        Ok(_) => Err(Error::new("DaemonProtocol")),
        Err(RecvTimeoutError::Timeout) => Err(Error::new("Timeout")),
        Err(RecvTimeoutError::Disconnected) => Err(Error::new("DaemonClosed")),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn wait_for_bounds_total_time_and_distinguishes_timeout_from_disconnect() {
        // Disconnected channel yields DaemonClosed.
        let (tx, rx) = mpsc::channel::<Down>();
        drop(tx);
        let clock = Clock::from_env();
        let err = wait_for(
            &rx,
            &clock,
            Some(Duration::from_secs(1)),
            |_| Ok(()),
            |_| None::<Result<()>>,
        )
        .unwrap_err();
        assert_eq!(err.name(), "DaemonClosed");

        // Zero/expired deadline yields Timeout immediately without waiting.
        let (_tx, rx) = mpsc::channel::<Down>();
        let err = wait_for(
            &rx,
            &clock,
            Some(Duration::ZERO),
            |_| Ok(()),
            |_| None::<Result<()>>,
        )
        .unwrap_err();
        assert_eq!(err.name(), "Timeout");
    }
}
