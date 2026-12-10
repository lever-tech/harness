//! The owner's list, printed once or followed without taking a terminal,
//! and the sessions put away from it, brought back, deleted, made again, or
//! warmed: their present prefix sent to the provider, so that it keeps it.
use super::{
    Invocation,
    resolve::{self, Wanted},
};
use lh_core::error::{Error, Fact, Result};
use lh_daemon::client::{self, Connection};
use lh_front::{line::safe, width::columns};
use lh_host::{clock::Clock, output, session::id};
use lh_session::{
    protocol::{Down, Up, WireError},
    roster::{self, Brief},
};
use serde_json::json;
use std::{collections::BTreeMap, io::Write, sync::mpsc::Receiver, time::Duration};

/// The tag of the one request `archive`, `restore`, `delete`, `fork` and
/// `warm` make.
const ASKED: u64 = 1;

/// The most a change of a session may take when the work itself is slow: a
/// copy or a delete of a large session, or a warm waiting on a provider. Long
/// enough that a big session finishes, short enough that an owner gone deaf
/// does not hold a script for ever.
const SLOW: Duration = Duration::from_secs(1800);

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

/// `fork`: makes a session again beside itself, settles any requested
/// profile/name/effort on the copy, and prints the copy's id: what `--session`
/// takes. A copy takes as long as the session is large.
pub(super) fn fork(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let wanted = Wanted::read(invocation)?;
    let mut connection = connect(invocation)?;
    let made = change_on(&mut connection, Change::Fork, invocation.values[0])?
        .ok_or_else(|| Error::new("DaemonProtocol"))?;

    if let Err(error) = wanted.settle(&mut connection, &made, false, &mut |_| Ok(())) {
        let _ = apply_on(&mut connection, Change::Delete, &made);
        return Err(error);
    }

    writeln!(out, "{made}")?;
    Ok(0)
}

/// `warm`: has the owner send the session's present prefix to the provider
/// for the least answer it takes, so that the next turn finds it cached.
/// Nothing of the conversation changes; the answer waits for the exchange
/// to be in the log.
pub(super) fn warm(invocation: &Invocation<'_>, _out: &mut dyn Write) -> Result<u8> {
    change(invocation, Change::Warm, invocation.values[0])?;
    Ok(0)
}

/// The five commands that change one session, as the owner sees them: what
/// each asks, how long its answer may take, and what a refusal is called.
#[derive(Clone, Copy)]
pub(super) enum Change {
    Archive,
    Delete,
    Restore,
    Fork,
    Warm,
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
            Self::Warm => Up::Warm { tag, session },
        }
    }

    /// How long the owner has to answer: putting one away or bringing it back
    /// is a move the owner answers within `client::WAIT`, and a copy, delete
    /// or warm takes as long as the session's files or provider do, within
    /// `SLOW`.
    pub(super) fn wait(self) -> Duration {
        match self {
            Self::Archive | Self::Restore => client::WAIT,
            Self::Delete | Self::Fork | Self::Warm => SLOW,
        }
    }

    /// The command's own word, for the reason a wait that ran out gives.
    pub(super) fn words(self) -> &'static str {
        match self {
            Self::Archive => "archive",
            Self::Delete => "delete",
            Self::Restore => "restore",
            Self::Fork => "fork",
            Self::Warm => "warm",
        }
    }

    /// What a refusal is called, as the error this command reports.
    fn refused(self) -> &'static str {
        match self {
            Self::Archive => "SessionNotArchived",
            Self::Delete => "SessionNotDeleted",
            Self::Restore => "SessionNotRestored",
            Self::Fork => "SessionNotForked",
            Self::Warm => "SessionNotWarmed",
        }
    }
}

/// Connects and asks the owner to `change` the session `text` names.
fn change(invocation: &Invocation<'_>, how: Change, text: &str) -> Result<Option<String>> {
    let mut connection = connect(invocation)?;

    change_on(&mut connection, how, text)
}

/// Asks the owner on `connection` to `change` the session `text` names, and
/// reads its answer: the session a `fork` made, when one was.
fn change_on(connection: &mut Connection, how: Change, text: &str) -> Result<Option<String>> {
    let session = named(connection, how, text)?;

    apply_on(connection, how, &session)
}

/// Asks the owner on `connection` to `change` the exact `session` id without
/// re-resolving it through the session list.
fn apply_on(connection: &mut Connection, how: Change, session: &str) -> Result<Option<String>> {
    connection.send(&how.up(session.to_owned()))?;

    changed(&connection.events, &Clock::from_env(), how, session)
}

/// The owner's answer to `how` on `session`, within the bound the command has,
/// saying what the wait was if it ran out. The clock is the caller's, so that a
/// test moves time itself and no test waits on it.
pub(super) fn changed(
    events: &Receiver<Down>,
    clock: &Clock,
    how: Change,
    session: &str,
) -> Result<Option<String>> {
    let limit = how.wait();
    let what = format!("{} of {session}", how.words());

    let answer = resolve::wait_for(
        events,
        clock,
        Some(limit),
        |_| Ok(()),
        |down| match (how, down) {
            (
                Change::Fork,
                Down::Created {
                    tag: ASKED,
                    session,
                },
            ) => Some(Ok(Some(session))),

            (Change::Fork, Down::Done { tag: ASKED }) | (_, Down::Created { tag: ASKED, .. }) => {
                Some(Err(Error::new("DaemonProtocol")))
            }

            (_, Down::Done { tag: ASKED }) => Some(Ok(None)),

            (_, Down::Failed { tag: ASKED, error }) => Some(Err(
                Error::new(how.refused()).with(Fact::Told(error.display_detail().to_owned()))
            )),

            _ => None,
        },
    );

    answer.map_err(|error| resolve::slow(error, &what, limit))
}

/// The id the owner knows `text` by. `restore` names a session no list holds
/// and takes the word as written. So does every other command when the word is
/// a whole root id the list does not hold: a session put away has no short
/// name, and the owner says whether it is `SessionArchived` — with the way
/// back — or unknown.
fn named(connection: &mut Connection, how: Change, text: &str) -> Result<String> {
    if let Change::Restore = how {
        return Ok(text.to_owned());
    }

    match resolve::session(connection, text) {
        Ok(session) => Ok(session),
        Err(error)
            if error.name() == "SessionNotOpened" && id::valid_id(text) && !text.contains('/') =>
        {
            Ok(text.to_owned())
        }
        Err(error) => Err(error),
    }
}

/// A client nobody attends, of the owner `--state-dir` names; one is
/// started if there is none.
fn connect(invocation: &Invocation<'_>) -> Result<Connection> {
    super::connect(invocation, false, None)
}

/// `lh sessions`: the owner's list once, or followed with `--watch`, and
/// with `--archived`, the sessions put away instead of those running.
fn list(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    if invocation.has("archived") {
        if invocation.has("watch") {
            return Err(super::invalid(
                "--archived cannot be watched: nothing of a session put away changes",
                None,
            ));
        }
        return archived(invocation, out);
    }

    let mut connection = connect(invocation)?;
    // Keeps one current brief per id; updates never accumulate a history.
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

/// `--archived`: the sessions put away, each printed once by the list's own
/// rules. Nothing of them runs, so the owner reads their logs, and what only a
/// running configuration gives — the context window a summary fills — is not
/// there to print.
fn archived(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let mut connection = connect(invocation)?;
    let mut briefs: BTreeMap<String, Brief> = BTreeMap::new();
    let mut unreadable: Vec<(String, WireError)> = Vec::new();
    let mut unnamed = 0;
    let mut keep = |down: &Down| {
        match down {
            Down::Archived { brief, .. } => {
                briefs.insert(brief.id.clone(), brief.clone());
            }
            Down::Unreadable { id, error, .. } => unreadable.push((id.clone(), error.clone())),
            Down::Unnamed { count, .. } => unnamed = *count,
            _ => {}
        }
        Ok(())
    };

    resolve::ask(
        &mut connection,
        &Up::Archived { tag: ASKED },
        Some(SLOW),
        &mut keep,
        |down| match down {
            Down::Done { tag: ASKED } => Some(Ok(())),

            Down::Failed { tag: ASKED, error } => {
                Some(Err(Error::new("SessionsNotListed")
                    .with(Fact::Told(error.display_detail().to_owned()))))
            }

            _ => None,
        },
    )
    .map_err(|error| resolve::slow(error, "the listing of the archive", SLOW))?;

    let json = invocation.has("json");
    print(out, &briefs, None, json, Clock::from_env().wall_ms())?;

    // Nothing on the shelf is dropped without a word: each one the owner could
    // not read is named, and the command says it did not print the whole shelf.
    for (id, error) in &unreadable {
        if json {
            output::json(
                out,
                &json!({"type": "unreadable", "id": id, "error": error}),
            )?;
        } else {
            let why = error.display_detail();

            writeln!(std::io::stderr(), "lh: {}: {id}: {why}", error.code)?;
        }
    }
    // The owner names a bounded number of them; the rest is said as a count.
    if unnamed > 0 {
        if json {
            output::json(out, &json!({"type": "unnamed", "count": unnamed}))?;
        } else {
            writeln!(
                std::io::stderr(),
                "lh: SessionUnreadable: {unnamed} more could not be named"
            )?;
        }
    }
    if unreadable.is_empty() && unnamed == 0 {
        return Ok(0);
    }

    Ok(1)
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
        Some(brief) => vec![lh_view::roster::row(briefs, brief, None, now, None)],
        None => lh_view::roster::rows(briefs, None, now, None),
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
