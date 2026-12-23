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

#[cfg(feature = "server")]
pub mod stats;

pub mod client;
mod transport;

/// Drains `mailbox` until disconnected or `deliver` returns `false`,
/// synthesizing `tick` whenever `deadline` elapses before mail arrives.
/// When `poll_cap` is set (synthetic test clocks), `recv_timeout` slices waits
/// so advancing the clock wakes the loop promptly without firing `tick` early.
#[cfg(feature = "server")]
pub(crate) fn run_until_deadline<S, M>(
    mut state: S,
    mailbox: std::sync::mpsc::Receiver<M>,
    mut deadline: impl FnMut(&S) -> Option<u64>,
    poll_cap: Option<std::time::Duration>,
    mut tick: impl FnMut() -> M,
    mut deliver: impl FnMut(&mut S, M) -> bool,
) {
    loop {
        let mail = match deadline(&state) {
            None => mailbox.recv().ok(),
            Some(0) => match mailbox.try_recv() {
                Ok(mail) => Some(mail),
                Err(std::sync::mpsc::TryRecvError::Empty) => Some(tick()),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => None,
            },
            Some(ms) => {
                let wait = std::time::Duration::from_millis(ms);
                let slice = poll_cap.map_or(wait, |cap| wait.min(cap));
                match mailbox.recv_timeout(slice) {
                    Ok(mail) => Some(mail),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        if poll_cap.is_some() && deadline(&state).is_some_and(|left| left > 0) {
                            continue;
                        }
                        Some(tick())
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => None,
                }
            }
        };

        let Some(mail) = mail else {
            break;
        };
        if !deliver(&mut state, mail) {
            break;
        }
    }
}
