//! The owner of live sessions.
//!
//! A session is a value (`lh-session`); here it meets the world. One
//! [`actor::Actor`] owns a session's machine and its [`log::Log`], drains one
//! mailbox, and performs the machine's effects in order. Nothing else holds
//! the session's state, so nothing is locked: clients, workers, a parent and
//! the children are all senders into the mailbox.
//!
//! The [`registry::Registry`] is the actor that owns the actors: it starts a
//! session when mail comes for it, retires it when nobody needs it, keeps
//! the list every client shows, and answers a parent's `agent` calls.
#![deny(unreachable_pub, clippy::pub_use)]

#[cfg(feature = "server")]
pub mod actor;
#[cfg(feature = "server")]
pub mod connection;
#[cfg(feature = "server")]
pub mod draft;
#[cfg(feature = "server")]
pub mod journal;
#[cfg(feature = "server")]
pub mod log;
#[cfg(feature = "server")]
pub mod open;
#[cfg(feature = "server")]
pub mod registry;
#[cfg(feature = "server")]
pub mod socket;
#[cfg(feature = "server")]
pub mod workers;

#[cfg(feature = "server")]
pub mod sessions;

pub mod client;
mod transport;

/// Drains `mailbox` until disconnected or `deliver` returns `false`,
/// synthesizing `tick` whenever `deadline` elapses before mail arrives.
#[cfg(feature = "server")]
pub(crate) fn run_until_deadline<S, M>(
    mut state: S,
    mailbox: std::sync::mpsc::Receiver<M>,
    mut deadline: impl FnMut(&S) -> Option<u64>,
    mut tick: impl FnMut() -> M,
    mut deliver: impl FnMut(&mut S, M) -> bool,
) {
    loop {
        let mail = match deadline(&state) {
            None => mailbox.recv().ok(),
            Some(ms) => match mailbox.recv_timeout(std::time::Duration::from_millis(ms)) {
                Ok(mail) => Some(mail),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Some(tick()),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => None,
            },
        };

        let Some(mail) = mail else {
            break;
        };
        if !deliver(&mut state, mail) {
            break;
        }
    }
}
