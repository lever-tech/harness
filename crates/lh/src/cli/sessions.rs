//! The owner's list, printed once or followed without taking a terminal,
//! and the sessions put away from it, brought back, deleted, made again, or
//! warmed: their present prefix sent to the provider, so that it keeps it.
use super::{
    Invocation, Spec, groups, positionals,
    resolve::{self, Wanted},
};
use lh_core::error::{Error, Fact, Result};
use lh_daemon::client::{self, Connection};
use lh_front::{line::safe, width::columns};
use lh_host::{clock::Clock, output, session::id};
use lh_session::{
    protocol::{Down, Up, WireError},
    record::Seq,
    roster::{self, Attention, Brief},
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

/// `archive`: puts a session away, named as anywhere else, or those a filter
/// picks.
pub(super) fn archive(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    change_many(invocation, Change::Archive, out)
}

/// `delete`: removes a session and its agents, files and all, or those a
/// filter picks.
pub(super) fn delete(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    change_many(invocation, Change::Delete, out)
}

/// `sessions seen`: says the turn each chosen session ended was looked at, so
/// that it stops asking for the person.
pub(super) fn seen(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let taking = Taking::read(invocation)?;
    let mut connection = connect(invocation)?;
    let chosen = ending(&mut connection, taking)?;

    for (session, seq) in &chosen {
        connection.send(&Up::Seen {
            session: session.clone(),
            seq: *seq,
        })?;
    }

    // The owner writes a mark in the order it was asked: its list, read
    // after them, says which took, and which another writer had already
    // said.
    let briefs = resolve::watch(&mut connection)?;
    let wrote = |(session, seq): &(String, Seq)| {
        (briefs.iter()).any(|brief| &brief.id == session && brief.seen >= Some(*seq))
    };
    let marked: Vec<&str> = (chosen.iter())
        .filter(|chosen| wrote(chosen))
        .map(|(session, _)| session.as_str())
        .collect();

    did(out, "seen", &marked)?;

    if marked.len() == chosen.len() {
        return Ok(0);
    }

    let missed: Vec<&str> = (chosen.iter())
        .filter(|chosen| !wrote(chosen))
        .map(|(session, _)| session.as_str())
        .collect();
    let why = "the owner kept no mark for them";

    Err(Error::new("SessionNotSeen")
        .with(Fact::Detail("sessions", missed.join(", ")))
        .with(Fact::Reason(why.into())))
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

    /// What the command did, for the report of a change that took many.
    fn done(self) -> &'static str {
        match self {
            Self::Archive => "archived",
            Self::Delete => "deleted",
            Self::Restore => "restored",
            Self::Fork => "forked",
            Self::Warm => "warmed",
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

/// A way of picking sessions out of the list, for the commands that take
/// many at once: what stands so, rather than an id.
#[derive(Clone, Copy)]
enum Filter {
    All,
    Unseen,
    Failed,
    Idle,
    Headless,
}

/// Every filter, with the option that gives it.
const FILTERS: [(&str, Filter); 5] = [
    ("all", Filter::All),
    ("unseen", Filter::Unseen),
    ("failed", Filter::Failed),
    ("idle", Filter::Idle),
    ("headless", Filter::Headless),
];

/// What a command takes: one of the filters, or the ids written.
#[derive(Clone, Copy)]
enum Taking<'a> {
    Filter(Filter),
    Named(&'a [&'a str]),
}

impl Filter {
    /// The filter the invocation gives, if it gives one: the grammar holds it
    /// to at most one.
    fn read(invocation: &Invocation<'_>) -> Option<Self> {
        (FILTERS.into_iter())
            .find(|(name, _)| invocation.has(name))
            .map(|(_, filter)| filter)
    }

    /// Whether `brief` stands as this filter says.
    fn takes(self, brief: &Brief) -> bool {
        match self {
            Self::All => true,
            Self::Unseen => brief.attention() == Attention::Unseen,
            Self::Failed => brief.attention() == Attention::Failed,
            Self::Idle => brief.attention() == Attention::Idle,
            // A session nobody is at: one `lh run` or another tool began.
            Self::Headless => !brief.attended,
        }
    }
}

impl<'a> Taking<'a> {
    /// What the invocation takes: one of a filter and the ids written, never
    /// both and never neither.
    fn read(invocation: &'a Invocation<'a>) -> Result<Self> {
        match (Filter::read(invocation), invocation.values.as_slice()) {
            (Some(filter), []) => Ok(Self::Filter(filter)),
            (None, ids) if !ids.is_empty() => Ok(Self::Named(ids)),
            (Some(_), _) => Err(super::invalid("a filter with an id", Some(invocation.spec))),
            (None, _) => Err(super::invalid(
                &offered(invocation.spec),
                Some(invocation.spec),
            )),
        }
    }
}

/// What a command offers to say what it takes, in the words of its own usage
/// line: the filters it holds, and the name of the values it takes.
fn offered(spec: &Spec) -> String {
    let holds = |option: &str| {
        (groups(spec.1))
            .iter()
            .any(|(_, _, options)| (options.iter()).any(|(name, _)| *name == option))
    };
    let filters: Vec<String> = (FILTERS.iter())
        .filter(|(name, _)| holds(name))
        .map(|(name, _)| format!("--{name}"))
        .collect();
    let value = (positionals(spec.1).first())
        .map(|(meta, ..)| (*meta).to_owned())
        .unwrap_or_default();

    match (filters.is_empty(), value.is_empty()) {
        (true, _) => value,
        (false, true) => filters.join(", "),
        (false, false) => format!("{} or {value}", filters.join(", ")),
    }
}

/// The session that keeps `brief` from being taken: it, or an agent beneath
/// it, has a turn running, and the owner moves no tree while one does.
fn running<'a>(briefs: &'a [Brief], brief: &'a Brief) -> Option<&'a str> {
    let beneath = format!("{}/", brief.id);

    (briefs.iter())
        .find(|other| {
            (other.id == brief.id || other.id.starts_with(&beneath)) && other.phase.is_some()
        })
        .map(|other| other.id.as_str())
}

/// Whether a name that matched nothing is still a session the owner decides
/// on: a whole root id, which one put away keeps and no list holds.
fn as_written(error: &Error, text: &str) -> bool {
    error.name() == "SessionNotOpened" && id::valid_id(text) && !text.contains('/')
}

/// The ids a command takes: the roots a filter picks, leaving out those
/// anything runs in, or the ids written, each named as anywhere else.
fn taken(connection: &mut Connection, taking: Taking<'_>) -> Result<Vec<String>> {
    let briefs = resolve::watch(connection)?;

    match taking {
        Taking::Filter(filter) => Ok((briefs.iter())
            .filter(|brief| brief.parent().is_none() && filter.takes(brief))
            .filter(|brief| running(&briefs, brief).is_none())
            .map(|brief| brief.id.clone())
            .collect()),

        Taking::Named(ids) => (ids.iter())
            .map(|text| match resolve::matched(&briefs, text) {
                Ok(brief) => Ok(brief.id),
                Err(error) if as_written(&error, text) => Ok((*text).to_owned()),
                Err(error) => Err(error),
            })
            .collect(),
    }
}

/// The turn each chosen session ended, and nobody has seen: what
/// `sessions seen` tells the owner of. A session nothing has ended in is
/// left out, as is one anything runs in, whose last end another turn has
/// taken the place of.
fn ending(connection: &mut Connection, taking: Taking<'_>) -> Result<Vec<(String, Seq)>> {
    let briefs = resolve::watch(connection)?;
    let ended = |brief: &Brief| {
        let ended = brief
            .ended
            .as_ref()
            .filter(|ended| brief.seen < Some(ended.seq))?;

        Some((brief.id.clone(), ended.seq))
    };

    match taking {
        Taking::Filter(filter) => Ok((briefs.iter())
            .filter(|brief| brief.parent().is_none() && filter.takes(brief))
            .filter(|brief| running(&briefs, brief).is_none())
            .filter_map(ended)
            .collect()),

        // One named outright is answered with what keeps it: a turn at work
        // is no end to look at, and saying so names it.
        Taking::Named(ids) => (ids.iter())
            .map(|text| {
                let brief = resolve::matched(&briefs, text)?;

                if let Some(running) = running(&briefs, &brief) {
                    let why = format!("{running} is running; stop it first");

                    return Err(Error::new("SessionRuns").with(Fact::Reason(why)));
                }

                ended(&brief).ok_or_else(no_news)
            })
            .collect(),
    }
}

/// What a session named outright has to show for `sessions seen`: a turn that
/// ended and that nobody has seen.
fn no_news() -> Error {
    let why = "nothing has ended in it that nobody has seen";

    Error::new("NothingToSee").with(Fact::Reason(why.into()))
}

/// Says what a command did to the sessions it took: how many, and which.
fn did(out: &mut dyn Write, word: &str, ids: &[&str]) -> Result<()> {
    if ids.is_empty() {
        writeln!(out, "{word} 0")?;
        return Ok(());
    }

    writeln!(out, "{word} {}: {}", ids.len(), ids.join(" "))?;
    Ok(())
}

/// `archive` or `delete`, of the sessions a filter picks or the ids named.
/// What each changed is said when a filter chose them, or when more than one
/// was named: one id written alone is answered by the exit status.
fn change_many(invocation: &Invocation<'_>, how: Change, out: &mut dyn Write) -> Result<u8> {
    let taking = Taking::read(invocation)?;
    let picked = matches!(taking, Taking::Filter(_));
    let mut connection = connect(invocation)?;
    let mut ids = taken(&mut connection, taking)?;
    let mut put_away: Vec<String> = Vec::new();

    // A session put away is out of the list, and `delete` is the one command
    // that takes it from there: a filter reaches the shelf too.
    if let (Change::Delete, Taking::Filter(filter)) = (how, taking) {
        let shelf = shelf(&mut connection)?;

        // A sweep that cannot see every session on the shelf does not start:
        // the one it cannot read may be the one the filter picks.
        if !shelf.unreadable.is_empty() || shelf.unnamed > 0 {
            unreadable(&shelf)?;
            let left = shelf.unreadable.len() as u64 + shelf.unnamed;
            let why = format!("{left} sessions put away could not be read: nothing was deleted");

            return Err(Error::new("SessionsNotListed").with(Fact::Reason(why)));
        }

        put_away = (shelf.briefs.values())
            .filter(|brief| brief.parent().is_none() && filter.takes(brief))
            .map(|brief| brief.id.clone())
            .collect();

        ids.extend(put_away.iter().cloned());
        ids.sort();
        ids.dedup();
    }

    // A filter deletes every session it picks, so it is said with --yes, and
    // a refusal says how many it would take. One named outright is explicit
    // enough on its own.
    if picked && matches!(how, Change::Delete) && !invocation.has("yes") {
        let why = match ids.len() {
            0 => "a filter deletes every session it picks, and --yes says so".to_owned(),
            1 => "1 session stands so, and --yes says to delete it".to_owned(),
            n => format!("{n} sessions stand so, and --yes says to delete them"),
        };

        return Err(super::invalid("--yes", Some(invocation.spec)).with(Fact::Reason(why)));
    }

    let mut done: Vec<&str> = Vec::new();
    let mut undone: Vec<&str> = Vec::new();
    let mut first = None;

    for session in &ids {
        let from_shelf = put_away.iter().any(|id| id == session);

        // The owner deletes what is in the list: one put away comes back for
        // the moment it takes to delete it.
        let changed = match from_shelf {
            true => apply_on(&mut connection, Change::Restore, session)
                .and_then(|_| apply_on(&mut connection, how, session)),
            false => apply_on(&mut connection, how, session),
        };

        match changed {
            Ok(_) => done.push(session),
            Err(error) => {
                undone.push(session);
                first = first.or(Some(error));
            }
        }
    }

    if picked || ids.len() > 1 {
        did(out, how.done(), &done)?;
    }

    // One refusal does not stop the rest, and what it left undone is named:
    // whoever reads the error knows which sessions are still as they were.
    if let Some(error) = first {
        let not_done = undone.join(", ");

        return Err(error.with(Fact::Detail("not done", not_done)));
    }

    Ok(0)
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
        Err(error) if as_written(&error, text) => Ok(text.to_owned()),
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

/// What the owner has put away: the sessions it read, the ones it could not,
/// and how many more it could not name.
struct Shelf {
    briefs: BTreeMap<String, Brief>,
    unreadable: Vec<(String, WireError)>,
    unnamed: u64,
}

/// Asks the owner what it has put away. Nothing of a session on the shelf
/// runs, so the owner reads its log and says what the log says.
fn shelf(connection: &mut Connection) -> Result<Shelf> {
    let mut shelf = Shelf {
        briefs: BTreeMap::new(),
        unreadable: Vec::new(),
        unnamed: 0,
    };
    let mut keep = |down: &Down| {
        match down {
            Down::Archived { brief, .. } => {
                shelf.briefs.insert(brief.id.clone(), brief.clone());
            }
            Down::Unreadable { id, error, .. } => {
                shelf.unreadable.push((id.clone(), error.clone()));
            }
            Down::Unnamed { count, .. } => shelf.unnamed = *count,
            _ => {}
        }
        Ok(())
    };

    resolve::ask(
        connection,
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

    Ok(shelf)
}

/// Names the sessions on the shelf the owner could not read, and why, so that
/// nothing is dropped without a word.
fn unreadable(shelf: &Shelf) -> Result<()> {
    for (id, error) in &shelf.unreadable {
        let why = error.display_detail();

        writeln!(std::io::stderr(), "lh: {}: {id}: {why}", error.code)?;
    }
    if shelf.unnamed > 0 {
        writeln!(
            std::io::stderr(),
            "lh: SessionUnreadable: {} more could not be named",
            shelf.unnamed
        )?;
    }

    Ok(())
}

/// `--archived`: the sessions put away, each printed once by the list's own
/// rules. Nothing of them runs, so the owner reads their logs, and what only a
/// running configuration gives — the context window a summary fills — is not
/// there to print.
fn archived(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let mut connection = connect(invocation)?;
    let shelf = shelf(&mut connection)?;
    let json = invocation.has("json");

    print(out, &shelf.briefs, None, json, Clock::from_env().wall_ms())?;

    // Nothing on the shelf is dropped without a word: each one the owner could
    // not read is named, and the command says it did not print the whole shelf.
    if json {
        for (id, error) in &shelf.unreadable {
            output::json(
                out,
                &json!({"type": "unreadable", "id": id, "error": error}),
            )?;
        }
        if shelf.unnamed > 0 {
            output::json(out, &json!({"type": "unnamed", "count": shelf.unnamed}))?;
        }
    } else {
        unreadable(&shelf)?;
    }

    if shelf.unreadable.is_empty() && shelf.unnamed == 0 {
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
