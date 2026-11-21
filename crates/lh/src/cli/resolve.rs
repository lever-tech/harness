//! The session a command names, and what the command wants it to be,
//! settled with the owner before any terminal modes change.
use super::Invocation;
use lh_core::{
    error::{Error, Fact, Result},
    model::Effort,
};
use lh_daemon::client::{self, Connection};
use lh_session::{
    protocol::{Down, Event, Up},
    roster::{self, Brief},
};

/// The key of the one change a command makes before anything else of its
/// own: every later key of its client is greater.
const SETTLE: u64 = 0;

/// What a command line wants of the session it names, before anything is
/// sent to it.
pub(super) struct Wanted {
    name: Option<String>,
    effort: Option<Effort>,
    profile: Option<String>,
}

impl Wanted {
    /// Read before anything is asked of anyone: a word that is no effort
    /// changes nothing.
    pub(super) fn read(invocation: &Invocation<'_>) -> Result<Self> {
        Ok(Self {
            name: invocation.get("name").map(str::to_owned),
            effort: super::effort(invocation)?,
            profile: invocation.get("profile").map(str::to_owned),
        })
    }

    /// Changes `session` to what was wanted, and returns once the owner
    /// took the change. One it refuses is an error, and the session is as
    /// it was: nothing goes to a session that is not what was asked for.
    /// A session `made` for this command has its profile already. `seen`
    /// gets each message that comes meanwhile.
    pub(super) fn settle(
        mut self,
        connection: &mut Connection,
        session: &str,
        made: bool,
        seen: &mut dyn FnMut(&Down) -> Result<()>,
    ) -> Result<()> {
        if made {
            self.profile = None;
        }

        if self.name.is_none() && self.effort.is_none() && self.profile.is_none() {
            return Ok(());
        }

        connection.send(&Up::Set {
            session: session.into(),
            key: SETTLE,
            name: self.name,
            effort: self.effort,
            profile: self.profile,
            shell: None,
            switch: None,
        })?;

        loop {
            let down = connection.events.recv_timeout(client::WAIT);
            let down = down.map_err(|_| Error::new("DaemonClosed"))?;
            seen(&down)?;

            let Down::Event { session: of, event } = down else {
                continue;
            };

            match event {
                Event::Taken { key: SETTLE, .. } if of == session => return Ok(()),

                Event::Refused {
                    key: SETTLE, error, ..
                } if of == session => {
                    return Err(Error::new("SessionNotSet").with(Fact::Told(error)));
                }

                _ => {}
            }
        }
    }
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
