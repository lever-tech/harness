//! The session a command names, and what the command wants it to be,
//! settled with the owner before any terminal modes change.
use super::Invocation;
use lh_client::{
    protocol::{Down, Launch, Up},
    roster::{self, Brief},
};
use lh_core::{
    error::{Error, Fact, Result},
    model::Effort,
};
use lh_daemon::client::{self, Connection};
use lh_host::clock::Clock;
use std::{
    sync::mpsc::{Receiver, RecvTimeoutError},
    time::Duration,
};

/// The tag of the request for a new session.
const CREATE: u64 = 0;

/// The key of the one change a command makes before anything else of its
/// own: every later key of its client is greater.
const SETTLE: u64 = 0;

/// The tag of a cleanup delete for a newly created session whose setup failed.
const DELETE: u64 = 1;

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

/// A wait that ran out of time on an answer with no other end: `what` was
/// asked for, and how long it had, so that a stalled caller learns what hung.
/// Anything but a timeout is left as it is.
pub(super) fn slow(error: Error, what: &str, limit: Duration) -> Error {
    if error.name() != "Timeout" {
        return error;
    }
    let why = format!("{what} took longer than {} s", limit.as_secs());

    error.with(Fact::Reason(why))
}

/// Receives from `events` until `take` claims a message, bounded by a single
/// total `limit` deadline when given so unrelated messages never reset the wait.
pub(super) fn wait_for<T>(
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

/// Makes a new session for `invocation`, put away when `archived` is set, with
/// `seen` hearing every message that arrives meanwhile.
pub(super) fn create(
    connection: &mut Connection,
    invocation: &Invocation<'_>,
    archived: bool,
    seen: impl FnMut(&Down) -> Result<()>,
) -> Result<String> {
    let up = Up::Create {
        tag: CREATE,
        profile: invocation.get("profile").unwrap_or_default().into(),
        directory: here()?,
        shells: super::shells(invocation)?,
        model: invocation.get("model").map(str::to_owned),
        // `Wanted::settle` sets it, and refuses one the model does not offer.
        effort: None,
        auto: invocation.has("auto"),
        archived,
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
                Some(Err(Error::new("SessionNotCreated")
                    .with(Fact::Told(error.display_detail().to_owned()))))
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
    pub(super) model: Option<String>,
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
            model: invocation.get("model").map(str::to_owned),
            shells: super::shells(invocation)?,
        })
    }

    /// Changes `session` to what was wanted, and returns once the owner
    /// took the change. One it refuses is an error, and the session is as
    /// it was: nothing goes to a session that is not what was asked for.
    /// A session `made` for this command has its profile, model and shells
    /// already. `seen` gets each message that comes meanwhile.
    pub(super) fn settle(
        mut self,
        connection: &mut Connection,
        session: &str,
        made: bool,
        seen: &mut dyn FnMut(&Down) -> Result<()>,
    ) -> Result<()> {
        if made {
            self.profile = None;
            self.model = None;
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

        if self.name.is_none()
            && self.effort.is_none()
            && self.profile.is_none()
            && self.model.is_none()
            && shell.is_none()
        {
            return Ok(());
        }

        let up = Up::Set {
            tag: SETTLE,
            session: session.into(),
            name: self.name,
            effort: self.effort,
            profile: self.profile,
            model: self.model,
            shell,
            switch: None,
            agent_model: None,
            agent_effort: None,
            agent_max: None,
        };

        ask(
            connection,
            &up,
            Some(client::WAIT),
            seen,
            |down| match down {
                Down::Done { tag: SETTLE } => Some(Ok(())),

                Down::Failed { tag: SETTLE, error } => {
                    Some(Err(Error::new("SessionNotSet")
                        .with(Fact::Told(error.display_detail().to_owned()))))
                }

                _ => None,
            },
        )
    }
}

/// Takes the initial inventory of a fresh watch.
pub(super) fn watch(connection: &mut Connection) -> Result<Vec<Brief>> {
    let take = |down| match down {
        Down::Briefs { briefs } => Some(Ok(briefs)),
        _ => Some(Err(Error::new("DaemonProtocol"))),
    };

    ask(connection, &Up::Watch, Some(client::WAIT), |_| Ok(()), take)
}

/// An exact id wins; otherwise a unique beginning at the same tree depth names it.
pub(super) fn session(connection: &mut Connection, text: &str) -> Result<String> {
    brief(connection, text).map(|brief| brief.id)
}

/// Deletes `session` on `connection`, waiting for the owner's reply. Used to
/// remove a newly created session if settling its requested options fails.
pub(super) fn delete(connection: &mut Connection, session: &str) -> Result<()> {
    let up = Up::Delete {
        tag: DELETE,
        session: session.to_owned(),
    };

    ask(
        connection,
        &up,
        Some(client::WAIT),
        |_| Ok(()),
        |down| match down {
            Down::Done { tag: DELETE } => Some(Ok(())),

            Down::Failed { tag: DELETE, error } => {
                Some(Err(Error::new("SessionNotDeleted")
                    .with(Fact::Told(error.display_detail().to_owned()))))
            }

            _ => None,
        },
    )
}

/// The resolved session's brief, so callers know its current profile too.
pub(super) fn brief(connection: &mut Connection, text: &str) -> Result<Brief> {
    let briefs = watch(connection)?;

    matched(&briefs, text)
}

fn exact(briefs: &[Brief], query: &str) -> Option<Brief> {
    briefs.iter().find(|brief| brief.id == query).cloned()
}

fn prefix(briefs: &[Brief], query: &str) -> Result<Option<Brief>> {
    let depth = query.matches('/').count();
    let matches: Vec<_> = briefs
        .iter()
        .filter(|brief| brief.id.starts_with(query) && brief.id.matches('/').count() == depth)
        .collect();

    match matches.as_slice() {
        [one] => Ok(Some((*one).clone())),
        [] => Ok(None),
        _ => {
            // Include quiet children of the named tree as well as its visible rows,
            // and the sessions put away, which a prefix may name as well.
            let ids = roster::all(briefs)
                .into_iter()
                .filter(|(_, brief)| {
                    brief.id.starts_with(query) && brief.id.matches('/').count() == depth
                })
                .take(8)
                .map(|(_, brief)| brief.id.as_str())
                .collect::<Vec<_>>();

            Err(Error::new("SessionAmbiguous").with(Fact::Detail("sessions", ids.join(", "))))
        }
    }
}

/// The brief of the session `text` names, out of a list the caller holds: an
/// exact id first, then a unique beginning at the same tree depth.
pub(super) fn matched(briefs: &[Brief], text: &str) -> Result<Brief> {
    if let Some(found) = exact(briefs, text) {
        return Ok(found);
    }

    let folded = lh_host::session::id::fold_root(text);
    if folded != text
        && let Some(found) = exact(briefs, &folded)
    {
        return Ok(found);
    }

    if let Some(found) = prefix(briefs, text)? {
        return Ok(found);
    }

    if folded != text
        && let Some(found) = prefix(briefs, &folded)?
    {
        return Ok(found);
    }

    Err(Error::new("SessionNotOpened").with(Fact::Reason(format!("UnknownSession: {text}"))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::time::Wall;
    use std::sync::mpsc;

    #[test]
    fn a_wait_that_ran_out_says_what_was_asked_for_and_how_long_it_had() {
        let over = slow(
            Error::new("Timeout"),
            "fork of abcd1234",
            Duration::from_secs(1800),
        );

        assert_eq!(over.name(), "Timeout");
        assert!(
            over.report(false)
                .contains("fork of abcd1234 took longer than 1800 s"),
            "{}",
            over.report(false)
        );

        // A refused or closed connection is not a wait that ran out.
        let closed = slow(
            Error::new("DaemonClosed"),
            "fork of abcd1234",
            Duration::from_secs(1800),
        );

        assert_eq!(closed.name(), "DaemonClosed");
        assert!(!closed.report(false).contains("took longer"));
    }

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

    fn sample_brief(id: &str) -> Brief {
        Brief {
            id: id.to_owned(),
            saved: true,
            archived: false,
            attended: true,
            name: None,
            opening: None,
            profile: "p".to_owned(),
            model: "m".to_owned(),
            turns: 0,
            usage: Default::default(),
            context_tokens: None,
            context_used: None,
            active_ms: Wall::from_millis(0),
            phase: None,
            call: None,
            ended: None,
            seen: None,
            fault: None,
        }
    }

    #[test]
    fn brief_resolves_exact_prefix_and_crockford_folded_ids() {
        let briefs = vec![
            sample_brief("10a0b1cd"),
            sample_brief("10a0b1cd/Review"),
            sample_brief("1o"),
            sample_brief("k7m2x9qd"),
            sample_brief("10z9x8wv"),
        ];

        // Exact match wins over Crockford folding (`1o` stays `1o`, not `10...`).
        assert_eq!(matched(&briefs, "1o").unwrap().id, "1o");

        // Case and i/l -> 1, o -> 0 folding match exact and prefix root ids.
        assert_eq!(matched(&briefs, "K7M2X9QD").unwrap().id, "k7m2x9qd");
        assert_eq!(matched(&briefs, "K7M2").unwrap().id, "k7m2x9qd");
        assert_eq!(matched(&briefs, "lOAoBICD").unwrap().id, "10a0b1cd");
        assert_eq!(matched(&briefs, "iOaObL").unwrap().id, "10a0b1cd");

        // Child segments remain case-sensitive while the root folds.
        assert_eq!(
            matched(&briefs, "lOAoBICD/Review").unwrap().id,
            "10a0b1cd/Review"
        );
        assert_eq!(
            matched(&briefs, "lOAoBICD/Rev").unwrap().id,
            "10a0b1cd/Review"
        );
        assert_eq!(
            matched(&briefs, "10a0b1cd/review").unwrap_err().name(),
            "SessionNotOpened"
        );

        // Ambiguous folded prefix reports SessionAmbiguous.
        let ambiguous = matched(&briefs, "IO").unwrap_err();
        assert_eq!(ambiguous.name(), "SessionAmbiguous");
        assert!(ambiguous.report(false).contains("10a0b1cd"));
        assert!(ambiguous.report(false).contains("10z9x8wv"));

        // Exact folded match beats both single and ambiguous raw prefix matches.
        let shadowed = vec![
            sample_brief("10"),
            sample_brief("1Oabcdef"),
            sample_brief("10a0b1cd/Review"),
            sample_brief("1Oa0b1cd/Review2"),
        ];
        assert_eq!(matched(&shadowed, "1O").unwrap().id, "10");
        assert_eq!(
            matched(&shadowed, "1Oa0b1cd/Review").unwrap().id,
            "10a0b1cd/Review"
        );

        let ambiguous_raw = vec![
            sample_brief("10"),
            sample_brief("1Oabcdef"),
            sample_brief("1O123456"),
        ];
        assert_eq!(matched(&ambiguous_raw, "1O").unwrap().id, "10");
    }
}
