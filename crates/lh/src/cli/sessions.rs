//! The owner's list, printed once or followed without taking a terminal,
//! and the sessions put away from it, brought back, deleted, made again, or
//! warmed: their present prefix sent to the provider, so that it keeps it.
use super::{Invocation, resolve};
use lh_core::error::{Error, Fact, Result};
use lh_daemon::client::{self, Connection};
use lh_front::{line::safe, width::columns};
use lh_host::{clock::Clock, output, session::id};
use lh_session::{
    protocol::{Down, Up},
    roster::{self, Brief},
};
use serde_json::json;
use std::{collections::BTreeMap, io::Write, time::Duration};

/// The tag of the one request `archive`, `restore`, `delete`, `fork` and
/// `warm` make.
const ASKED: u64 = 1;

pub(super) fn run(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let result = list(invocation, out);

    match result {
        Err(error) if error.name() == "BrokenPipe" && output::Stdout::closed() => Ok(0),
        result => result,
    }
}

/// `archive`: puts a session away, named as anywhere else.
pub(super) fn archive(invocation: &Invocation<'_>, _out: &mut dyn Write) -> Result<u8> {
    change(invocation, Change::Archive, invocation.values[0])?;
    Ok(0)
}

/// `delete`: removes a session and its agents, files and all.
pub(super) fn delete(invocation: &Invocation<'_>, _out: &mut dyn Write) -> Result<u8> {
    change(invocation, Change::Delete, invocation.values[0])?;
    Ok(0)
}

/// `restore`: brings back a session that was put away. No list holds it,
/// so only its whole id names it.
pub(super) fn restore(invocation: &Invocation<'_>, _out: &mut dyn Write) -> Result<u8> {
    change(invocation, Change::Restore, invocation.values[0])?;
    Ok(0)
}

/// `fork`: makes a session again beside itself, and prints the copy's id:
/// what `--session` takes. A copy takes as long as the session is large.
pub(super) fn fork(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let made = change(invocation, Change::Fork, invocation.values[0])?;

    writeln!(out, "{}", made.unwrap_or_default())?;
    Ok(0)
}

/// `warm`: has the owner send the session's present prefix to the provider
/// for the least answer it takes, so that the next turn finds it cached.
/// Nothing of the conversation changes; the answer waits for the exchange
/// to be in the log.
pub(super) fn warm(invocation: &Invocation<'_>, _out: &mut dyn Write) -> Result<u8> {
    let mut connection = connect(invocation)?;
    let session = resolve::session(&mut connection, invocation.values[0])?;
    let done = asked(
        &mut connection,
        Up::Warm {
            tag: ASKED,
            session,
        },
        None,
    );

    done.map(|_| 0)
        .map_err(|told| Error::new("SessionNotWarmed").with(Fact::Told(told)))
}

/// The four commands that change one session, as the owner sees them: what
/// each asks, how long its answer may take, and what a refusal is called.
#[derive(Clone, Copy)]
enum Change {
    Archive,
    Delete,
    Restore,
    Fork,
}

impl Change {
    /// What the owner is asked to do with `session`.
    fn up(self, session: String) -> Up {
        let tag = ASKED;

        match self {
            Self::Archive => Up::Archive { tag, session },
            Self::Delete => Up::Delete { tag, session },
            Self::Restore => Up::Restore { tag, session },
            Self::Fork => Up::Fork { tag, session },
        }
    }

    /// How long the owner has to answer: a copy and a delete take as long as
    /// the session's files do, and putting one away or bringing it back is a
    /// move the owner answers within `client::WAIT`.
    fn wait(self) -> Option<Duration> {
        match self {
            Self::Archive | Self::Restore => Some(client::WAIT),
            Self::Delete | Self::Fork => None,
        }
    }

    /// What a refusal is called, as the error this command reports.
    fn refused(self) -> &'static str {
        match self {
            Self::Archive => "SessionNotArchived",
            Self::Delete => "SessionNotDeleted",
            Self::Restore => "SessionNotRestored",
            Self::Fork => "SessionNotForked",
        }
    }
}

/// Asks the owner to `change` the session `text` names, and reads its answer:
/// the session a `fork` made, when one was.
fn change(invocation: &Invocation<'_>, how: Change, text: &str) -> Result<Option<String>> {
    let mut connection = connect(invocation)?;
    let session = named(&mut connection, how, text)?;
    let done = asked(&mut connection, how.up(session), how.wait());

    done.map_err(|told| Error::new(how.refused()).with(Fact::Told(told)))
}

/// The id the owner knows `text` by. `restore` names a session no list holds
/// and takes the word as written. `delete` also takes a whole root id the list
/// does not hold: the owner decides whether it is archived or unknown. The
/// others resolve what the list holds.
fn named(connection: &mut Connection, how: Change, text: &str) -> Result<String> {
    match how {
        Change::Restore => Ok(text.to_owned()),
        Change::Delete => match resolve::session(connection, text) {
            Ok(session) => Ok(session),
            // A whole root id that is not in the list may be archived, or not
            // yet read. The daemon decides: SessionArchived or UnknownSession.
            Err(error)
                if error.name() == "SessionNotOpened"
                    && id::valid_id(text)
                    && !text.contains('/') =>
            {
                Ok(text.to_owned())
            }
            Err(error) => Err(error),
        },
        Change::Archive | Change::Fork => resolve::session(connection, text),
    }
}

/// Asks for `up`, and waits until the owner says it is done, or why not,
/// for as long as `limit` when there is one. The answer is the session
/// that was made, when one was.
fn asked(
    connection: &mut Connection,
    up: Up,
    limit: Option<Duration>,
) -> std::result::Result<Option<String>, String> {
    let closed = || Error::new("DaemonClosed").report(false);

    connection.send(&up).map_err(|_| closed())?;

    loop {
        let heard = match limit {
            Some(limit) => connection.events.recv_timeout(limit).ok(),
            None => connection.events.recv().ok(),
        };

        match heard {
            Some(Down::Done { tag: ASKED }) => return Ok(None),
            Some(Down::Created {
                tag: ASKED,
                session,
            }) => return Ok(Some(session)),
            Some(Down::Failed { tag: ASKED, error }) => return Err(error),
            Some(_) => {}
            None => return Err(closed()),
        }
    }
}

/// A client nobody attends, of the owner `--state-dir` names; one is
/// started if there is none.
fn connect(invocation: &Invocation<'_>) -> Result<Connection> {
    super::connect(invocation, false, None)
}

/// Keeps one current brief per id; updates never accumulate a history.
fn list(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let mut connection = connect(invocation)?;
    let mut briefs: BTreeMap<_, _> = resolve::watch(&mut connection)?
        .into_iter()
        .map(|brief| (brief.id.clone(), brief))
        .collect();
    let clock = Clock::from_env();
    let json = invocation.has("json");
    print(out, &briefs, None, json, clock.wall_ms())?;

    if !invocation.has("watch") {
        return Ok(0);
    }

    loop {
        let down = connection
            .events
            .recv()
            .map_err(|_| Error::new("DaemonClosed"))?;
        match down {
            Down::Briefs { briefs: changed } => {
                for brief in changed {
                    let id = brief.id.clone();
                    briefs.insert(id.clone(), brief);
                    print(out, &briefs, Some(&briefs[&id]), json, clock.wall_ms())?;
                }
            }

            Down::Gone { sessions } => {
                for id in sessions {
                    left(out, &briefs, &id, false, json)?;
                    briefs.remove(&id);
                }
                out.flush()?;
            }

            Down::Deleted { sessions } => {
                for id in sessions {
                    left(out, &briefs, &id, true, json)?;
                    briefs.remove(&id);
                }
                out.flush()?;
            }

            _ => {}
        }
    }
}

/// Says that the session `id` left the list: whoever follows the list
/// keeps one row a session, and this is the row to drop.
fn left(
    out: &mut dyn Write,
    briefs: &BTreeMap<String, Brief>,
    id: &str,
    deleted: bool,
    json: bool,
) -> Result<()> {
    if json {
        if deleted {
            return output::json(out, &json!({"id": id, "gone": true, "deleted": true}));
        }
        return output::json(out, &json!({"id": id, "gone": true}));
    }

    let depth = id.matches('/').count();
    let name = lh_view::roster::label(briefs, id);

    let how = if deleted { "deleted" } else { "archived" };

    writeln!(out, "{}{}  {how}", "  ".repeat(depth), safe(&name))?;
    Ok(())
}

/// Prints shared rows, padding by display columns rather than UTF-8 bytes.
fn print(
    out: &mut dyn Write,
    briefs: &BTreeMap<String, Brief>,
    changed: Option<&Brief>,
    json: bool,
    now: u64,
) -> Result<()> {
    // A session nothing was sent to is not in the list until its first
    // record, and no brief of it is printed.
    if changed.is_some_and(|brief| !brief.saved) {
        return Ok(());
    }

    if json {
        let listed = match changed {
            Some(brief) => vec![brief],
            None => roster::list(briefs.values(), None)
                .into_iter()
                .map(|(_, brief)| brief)
                .collect(),
        };
        for brief in listed {
            output::json(out, brief)?;
        }
        return Ok(());
    }

    let rows = match changed {
        Some(brief) => vec![lh_view::roster::row(briefs, brief, None, now)],
        None => lh_view::roster::rows(briefs, None, now),
    };

    let name = rows
        .iter()
        .map(|row| columns(&row.name))
        .max()
        .unwrap_or(0)
        .min(32);
    let about = rows
        .iter()
        .map(|row| columns(&row.about))
        .max()
        .unwrap_or(0);
    let aside = rows
        .iter()
        .map(|row| columns(&row.aside))
        .max()
        .unwrap_or(0);

    // What is of any length comes last, so the columns before it line up.
    for row in rows {
        let name_pad = " ".repeat(name.saturating_sub(columns(&row.name)));
        let about_pad = " ".repeat(about.saturating_sub(columns(&row.about)));
        let aside_pad = " ".repeat(aside.saturating_sub(columns(&row.aside)));
        let line = format!(
            "{}{name_pad}  {}{about_pad}  {}{aside_pad}  {}",
            row.name,
            row.about,
            row.aside,
            safe(&row.detail)
        );

        writeln!(out, "{}", line.trim_end())?;
    }
    out.flush()?;
    Ok(())
}
