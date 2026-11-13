//! Session names resolved against the owner's inventory, before any terminal modes change.
use lh_core::error::{Error, Fact, Result};
use lh_daemon::client::{self, Connection};
use lh_session::{
    protocol::{Down, Up},
    roster::{self, Brief},
};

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
    let briefs = watch(connection)?;

    if briefs.iter().any(|brief| brief.id == text) {
        return Ok(text.into());
    }

    let depth = text.matches('/').count();
    let matches: Vec<_> = briefs
        .iter()
        .filter(|brief| brief.id.starts_with(text) && brief.id.matches('/').count() == depth)
        .collect();

    match matches.as_slice() {
        [one] => Ok(one.id.clone()),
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
