//! How the sessions are told to a person: one order and one set of words,
//! for the list in the app and for the one a command prints.
use lh_core::status::Phase;
use lh_session::{
    record::Outcome,
    roster::{self, Attention, Brief},
};
use std::collections::BTreeMap;

/// One session in the list, in words.
pub struct Row {
    pub id: String,
    /// What it is called, set in by how far beneath its root it is where
    /// the list prints it that way: see `row` and `tree`.
    pub name: String,
    /// How far beneath its root it stands: 0 for a session a person began.
    pub depth: usize,
    /// How it stands, in a word or two.
    pub about: String,
    /// Of what: see [`detail`]. Empty when there is nothing to say.
    pub detail: String,
    /// How long it has run or rested, after its id when the name is not it.
    pub aside: String,
}

/// The list at `now_unix_ms`, in the order of `roster::list`, as read from
/// within the session `shown`. `profiles` is how many the owner lists a
/// person may choose from, where it has said: with one, a row has no profile
/// to tell it from the others.
pub fn rows(
    briefs: &BTreeMap<String, Brief>,
    shown: Option<&str>,
    now_unix_ms: u64,
    profiles: Option<usize>,
) -> Vec<Row> {
    let listed = roster::list(briefs.values(), shown);

    listed
        .into_iter()
        .map(|(_, brief)| row(briefs, brief, shown, now_unix_ms, profiles))
        .collect()
}

/// The rows of every session, put away ones included, in the order of
/// `roster::all`: what `lh sessions` prints.
pub fn all_rows(
    briefs: &BTreeMap<String, Brief>,
    now_unix_ms: u64,
    profiles: Option<usize>,
) -> Vec<Row> {
    roster::all(briefs.values())
        .into_iter()
        .map(|(_, brief)| row(briefs, brief, None, now_unix_ms, profiles))
        .collect()
}

/// The whole tree at `now_unix_ms`, in the order of `roster::tree`: every
/// saved session, each with how far beneath its root it stands and the
/// name it is called. Where a list sets a name in by that depth is the
/// list's to decide.
pub fn tree(
    briefs: &BTreeMap<String, Brief>,
    shown: Option<&str>,
    now_unix_ms: u64,
    profiles: Option<usize>,
) -> Vec<Row> {
    let listed = roster::tree(briefs.values(), shown);

    listed
        .into_iter()
        .map(|(_, brief)| worded(briefs, brief, shown, now_unix_ms, profiles))
        .collect()
}

/// One session of `briefs` as a printed line words it at `now_unix_ms`:
/// its name set in by how far beneath its root it is.
pub fn row(
    briefs: &BTreeMap<String, Brief>,
    brief: &Brief,
    shown: Option<&str>,
    now_unix_ms: u64,
    profiles: Option<usize>,
) -> Row {
    let mut row = worded(briefs, brief, shown, now_unix_ms, profiles);

    row.name = format!("{}{}", "  ".repeat(row.depth), row.name);
    row
}

/// One session as a row says it: the words of `name`, `about`, `detail`
/// and `aside`, and how far in it stands.
fn worded(
    briefs: &BTreeMap<String, Brief>,
    brief: &Brief,
    shown: Option<&str>,
    now_unix_ms: u64,
    profiles: Option<usize>,
) -> Row {
    let depth = brief.id.matches('/').count();
    let name = label(briefs, &brief.id);

    let unseen =
        matches!(brief.attention(), Attention::Failed | Attention::Unseen) && brief.fault.is_none();
    let here = (Some(brief.id.as_str()) == shown).then_some("here");
    // A session's profile tells it from its others only where there is
    // another to be of.
    let profile = profiles
        .filter(|profiles| *profiles > 1)
        .map(|_| brief.profile.as_str())
        .filter(|profile| !profile.is_empty());
    let about: Vec<&str> = [
        here,
        Some(state(brief)),
        unseen.then_some("unseen"),
        brief.archived.then_some("archived"),
        profile,
    ]
    .into_iter()
    .flatten()
    .collect();

    let since = since(now_unix_ms.saturating_sub(brief.active_ms));
    let id = short(briefs, &brief.id);
    let aside = if name == id {
        since
    } else {
        format!("{id} · {since}")
    };

    Row {
        id: brief.id.clone(),
        name,
        depth,
        about: about.join(" · "),
        detail: detail(brief).unwrap_or_default().into(),
        aside,
    }
}

/// What a session's state is about, in a line: the call it runs or asks
/// about, what failed, or how its last answer begins. It is what tells a
/// person whether to go there, without going.
pub fn detail(brief: &Brief) -> Option<&str> {
    let ended = brief.ended.as_ref();
    let text = match (&brief.fault, brief.phase) {
        (Some(fault), _) => Some(fault),
        (None, Some(_)) => brief.call.as_ref(),
        (None, None) => ended.and_then(|ended| ended.error.as_ref().or(ended.said.as_ref())),
    };

    // A heading's marks are not what it says.
    let mut lines = text?
        .lines()
        .map(|line| line.trim_start_matches('#').trim());
    lines.find(|line| !line.is_empty())
}

/// A session's news for whoever is not looking: its state, and of what.
pub fn news(brief: &Brief) -> String {
    match detail(brief) {
        Some(detail) => format!("{} · {detail}", state(brief)),
        None => state(brief).into(),
    }
}

/// What a session is called: the name it was given; an agent's own part
/// of its id, which the model that started it chose; how its first prompt
/// begins; or, before it has one, as much of its id as tells it from the
/// others.
pub fn label(briefs: &BTreeMap<String, Brief>, session: &str) -> String {
    let brief = briefs.get(session);

    if let Some(name) = brief.and_then(|brief| brief.name.clone()) {
        return name;
    }

    let child = session.contains('/');
    let opening = brief.and_then(|brief| brief.opening.clone());

    match opening {
        Some(opening) if !child => opening,
        _ => short(briefs, session).to_owned(),
    }
}

/// A session's id as it is shown: an agent's own part of it, and of any
/// other the first six symbols, or more where two begin alike.
pub fn short<'a>(briefs: &BTreeMap<String, Brief>, session: &'a str) -> &'a str {
    if let Some((_, own)) = session.rsplit_once('/') {
        return own;
    }

    // Its own agents begin as it does, and are never shown by this part.
    let alone = |begins: &str| {
        let mut others = briefs
            .keys()
            .filter(|id| *id != session && !id.contains('/'));

        !others.any(|id| id.starts_with(begins))
    };
    let ends = (6..session.len()).filter(|end| session.is_char_boundary(*end));

    ends.map(|end| &session[..end])
        .find(|begins| alone(begins))
        .unwrap_or(session)
}

/// How a session stands, in a word or two.
pub fn state(brief: &Brief) -> &'static str {
    match (&brief.fault, brief.phase, &brief.ended) {
        (Some(_), _, _) => "failed",

        (None, Some(Phase::Approval), _) => "asks you",
        (None, Some(phase), _) => phase.label(),

        (None, None, Some(ended)) => match ended.outcome {
            Outcome::Completed => "done",
            Outcome::ApprovalRequired => "needs approval",
            Outcome::Cancelled => "stopped",
            Outcome::Failed => "failed",
        },

        (None, None, None) => "idle",
    }
}

/// A length of time as the list says it: `now` under a minute, the minutes
/// under an hour, and then the two largest units there are, `3h 12m` and
/// `2d 03h`.
fn since(ms: u64) -> String {
    let seconds = ms / 1000;

    match seconds {
        0..60 => "now".into(),
        s if s < 3_600 => format!("{}m", s / 60),
        s => lh_core::time::span(s, true),
    }
}
