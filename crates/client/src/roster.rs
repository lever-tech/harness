//! The sessions a person has, and which of them wants that person now.
//!
//! The owner keeps one [`Brief`] per session and sends each one again when
//! it changes. Every client lists them with [`order`], so the terminal, the
//! page and the phone agree on what comes first.
use crate::record::{Outcome, Seq};
use lh_core::time::Wall;
use lh_core::{status::Phase, usage::UsageTotal};
use serde::{Deserialize, Serialize};
use std::{cmp::Reverse, collections::BTreeMap};

/// The most of an answer that a brief carries, in bytes.
pub const SAID: usize = 200;

/// The most of its first prompt that a session is called by, in chars.
pub const OPENING: usize = 80;

/// How a session's last turn ended.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Ended {
    /// The `done` record.
    pub seq: Seq,
    pub outcome: Outcome,
    /// What failed, by name, when the turn failed.
    pub error: Option<String>,
    /// How the last thing the model said in that turn begins.
    pub said: Option<String>,
    /// When the limit the turn failed on resets, where the provider said:
    /// the session can be told to go on then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_ms: Option<Wall>,
    /// When the session goes on by itself, as the person had it do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_ms: Option<Wall>,
}

/// Why a session is where it is in the list: what needs the person first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Attention {
    /// It asks whether a call may run.
    Asking,
    /// It stopped on an error nobody has looked at.
    Failed,
    /// It finished, and nobody has looked at how.
    Unseen,
    Running,
    Idle,
}

/// One session in the list.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Brief {
    /// `ROOT`, or `PARENT/NAME` for a child.
    pub id: String,
    /// Its log is on disk. A session nothing was sent to keeps only a
    /// draft, and is in no list, until its first record.
    #[serde(default = "saved")]
    pub saved: bool,
    /// Put away: true for a root a person archived and every session beneath
    /// it. Such a session is in no list, except the tree of the one shown.
    #[serde(default)]
    pub archived: bool,
    /// A person is at its client, as its tree's `attended` says. A headless
    /// client, as `lh run` is, begins one with nobody there: its turn
    /// ending is no news, though a failure still is. A prompt from an
    /// attended client makes the tree attended, and the session usual.
    #[serde(default = "watched")]
    pub attended: bool,
    pub name: Option<String>,
    /// How its first prompt begins: what it is called by while it has no
    /// name. See [`opening`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opening: Option<String>,
    pub profile: String,
    pub model: String,
    pub turns: u64,
    pub usage: UsageTotal,
    /// The owner's auto-compaction threshold, where configured: the context
    /// budget shown to the user, not the model's raw window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    /// Estimated current input, including additions since the last measurement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_used: Option<u64>,
    /// When it last took a prompt, or began or ended a turn.
    pub active_ms: Wall,
    /// The running turn's phase.
    pub phase: Option<Phase>,
    /// The call that turn is at: the one that runs, or the one it asks
    /// about. As a status has it, so cut short.
    pub call: Option<String>,
    /// How the last turn ended, while no turn runs.
    pub ended: Option<Ended>,
    /// The last `done` record somebody looked at.
    pub seen: Option<Seq>,
    /// Its owner stopped on an error it could not explain or write.
    pub fault: Option<String>,
}

impl Brief {
    /// The session whose `agent` call started this one.
    pub fn parent(&self) -> Option<&str> {
        self.id.rsplit_once('/').map(|(parent, _)| parent)
    }

    /// Where it stands in the list: by what needs the person, then by how
    /// lately it was active.
    pub fn rank(&self) -> Rank {
        (self.attention(), Reverse(self.active_ms))
    }

    /// A child's turns end for its parent, which is told by its `wait`: of
    /// a child, only a question is the person's. Of a root nobody attends,
    /// only a failure is.
    pub fn attention(&self) -> Attention {
        if let Some(phase) = self.phase {
            return match phase {
                Phase::Approval => Attention::Asking,
                _ => Attention::Running,
            };
        }

        if self.fault.is_some() {
            return Attention::Failed;
        }

        match &self.ended {
            Some(ended) if self.parent().is_none() && self.seen < Some(ended.seq) => {
                match ended.outcome {
                    Outcome::Failed | Outcome::ApprovalRequired => Attention::Failed,
                    // A headless session ended with nobody there to look at
                    // how: its turn is no more news than one nobody stopped.
                    Outcome::Completed if !self.attended => Attention::Idle,
                    Outcome::Completed => Attention::Unseen,
                    // The person stopped it: that is no news to them.
                    Outcome::Cancelled => Attention::Idle,
                }
            }
            _ => Attention::Idle,
        }
    }
}

/// What a session is called by while it has no name: the first line of
/// `prompt` with text, cut to [`OPENING`] chars at a word where one ends
/// in its second half. None when the prompt has no text.
///
/// The person's own words tell sessions apart where an id cannot, and
/// nothing has to be asked of a model to find them.
pub fn opening(prompt: &str) -> Option<String> {
    let line = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;

    let Some((cut, _)) = line.char_indices().nth(OPENING) else {
        return Some(line.to_owned());
    };

    // Where the last word that fits ends, unless that drops more than half.
    let fits = &line[..cut];
    let word = fits
        .rfind(char::is_whitespace)
        .filter(|end| fits[..*end].chars().count() > OPENING / 2);
    let kept = match word {
        Some(end) => &fits[..end],
        None => fits,
    };

    Some(format!("{}…", kept.trim_end()))
}

/// Fallback opening for a media-only first prompt with no written text.
pub fn opening_files(files: &[lh_core::media::Media]) -> Option<String> {
    let first = files.first()?;
    let label = first.called();
    let summary = match files.len() {
        1 => label.to_owned(),
        n => format!("{label} (+{} more)", n - 1),
    };
    opening(&summary)
}

/// What a brief of an older owner says of a session: it had a log.
fn saved() -> bool {
    true
}

/// What a brief of an older owner says of a session: a person was at it,
/// as every session was counted before its owner said otherwise.
fn watched() -> bool {
    true
}

/// The sessions in the order of the list, each with how far beneath its
/// root it is.
///
/// The list is a tree: a session stands right above those beneath it, and
/// among its siblings where the most pressing of all it holds puts it.
/// What needs the person comes first, then what runs, then the rest by
/// when each was last active.
///
/// Of the agents, those at work or in need are listed, and all of the tree
/// `near` is in: the others are found from their parent. A session nothing
/// was sent to has only a draft, and is in no list.
pub fn list<'a>(
    briefs: impl IntoIterator<Item = &'a Brief>,
    near: Option<&str>,
) -> Vec<(usize, &'a Brief)> {
    listed(briefs, near, false)
}

/// Every session `list` would give, put away ones included, in the same
/// order: what `lh sessions` lists.
pub fn all<'a>(briefs: impl IntoIterator<Item = &'a Brief>) -> Vec<(usize, &'a Brief)> {
    listed(briefs, None, true)
}

fn listed<'a>(
    briefs: impl IntoIterator<Item = &'a Brief>,
    near: Option<&str>,
    archived: bool,
) -> Vec<(usize, &'a Brief)> {
    let briefs: Vec<&'a Brief> = briefs.into_iter().collect();
    let ranks = ranked(&briefs);
    let near = near.map(root);

    let listed = briefs.into_iter().filter(|brief| {
        let quiet = ranks[brief.id.as_str()].0 == Attention::Idle;
        let shown = Some(root(&brief.id)) == near;
        let put_away = brief.archived && !archived && !shown;

        brief.saved && !put_away && (brief.parent().is_none() || shown || !quiet)
    });

    ordered(&ranks, listed)
}

/// Every saved session in the order of the list, each with how far beneath
/// its root it is: the whole tree, of which [`list`] leaves out the agents
/// that need nobody and stand in another tree. Archived sessions are left
/// out, except the tree `shown` is in.
pub fn tree<'a>(
    briefs: impl IntoIterator<Item = &'a Brief>,
    shown: Option<&str>,
) -> Vec<(usize, &'a Brief)> {
    let briefs: Vec<&'a Brief> = briefs.into_iter().collect();
    let ranks = ranked(&briefs);
    let listed = briefs
        .into_iter()
        .filter(|brief| brief.saved && in_shown_tree(brief, shown));

    ordered(&ranks, listed)
}

/// Whether `brief` is one a client shows while `shown` is on screen: a
/// session that is not put away, or one in the tree of the shown session.
pub fn in_shown_tree(brief: &Brief, shown: Option<&str>) -> bool {
    !brief.archived || shown.map(root) == Some(root(&brief.id))
}

/// How each session stands with all beneath it.
fn ranked<'a>(briefs: &[&'a Brief]) -> BTreeMap<&'a str, Rank> {
    let mut ranks: BTreeMap<&str, Rank> = BTreeMap::new();

    for brief in briefs {
        let own = brief.rank();
        let mut above = Some(brief.id.as_str());

        while let Some(id) = above {
            let rank = ranks.entry(id).or_insert(own);
            *rank = (*rank).min(own);

            above = id.rsplit_once('/').map(|(parent, _)| parent);
        }
    }

    ranks
}

/// `listed` in the order of the list, each with how far beneath its root it
/// is.
fn ordered<'a>(
    ranks: &BTreeMap<&'a str, Rank>,
    listed: impl Iterator<Item = &'a Brief>,
) -> Vec<(usize, &'a Brief)> {
    let mut listed: Vec<&Brief> = listed.collect();
    listed.sort_by_cached_key(|brief| path(ranks, brief));

    let depth = |brief: &Brief| brief.id.matches('/').count();
    listed
        .into_iter()
        .map(|brief| (depth(brief), brief))
        .collect()
}

/// Where a session stands: see `Brief::rank`.
type Rank = (Attention, Reverse<Wall>);

/// The session a person began, of which `session` is one or an agent.
fn root(session: &str) -> &str {
    session.split('/').next().unwrap_or(session)
}

/// What a session is sorted by: how each session from its root down to it
/// stands, with the id that tells apart two that stand alike.
fn path<'a>(ranks: &BTreeMap<&'a str, Rank>, brief: &'a Brief) -> Vec<(Rank, &'a str)> {
    let ends = brief.id.match_indices('/').map(|(at, _)| at);

    ends.chain([brief.id.len()])
        .map(|end| {
            let id = &brief.id[..end];

            (ranks[id], id)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn brief(id: &str, active_ms: u64) -> Brief {
        Brief {
            id: id.into(),
            saved: true,
            attended: true,
            archived: false,
            name: None,
            opening: None,
            profile: "default".into(),
            model: "m".into(),
            turns: 1,
            usage: UsageTotal::default(),
            context_tokens: None,
            context_used: None,
            active_ms: Wall::from_millis(active_ms),
            phase: None,
            call: None,
            ended: None,
            seen: None,
            fault: None,
        }
    }

    fn ended(seq: Seq, outcome: Outcome) -> Option<Ended> {
        Some(Ended {
            seq,
            outcome,
            error: None,
            said: None,
            resets_ms: None,
            resume_ms: None,
        })
    }

    #[test]
    fn a_session_is_called_by_the_first_line_of_its_first_prompt() {
        assert_eq!(
            opening("\n  fix the retry loop  \nin the owner"),
            Some("fix the retry loop".into())
        );
        assert_eq!(opening(" \n\t\n"), None);
        assert_eq!(opening(""), None);

        let exact = "x".repeat(OPENING);
        assert_eq!(opening(&exact), Some(exact.clone()));
    }

    #[test]
    fn a_long_opening_is_cut_at_a_word_and_says_so() {
        let words = "word ".repeat(30);
        let cut = opening(&words).unwrap();
        assert!(cut.ends_with("word…"), "{cut}");
        assert!(cut.chars().count() <= OPENING + 1, "{cut}");

        // One word longer than the bound is cut where the bound falls, on a
        // char and not a byte.
        let long = "é".repeat(OPENING + 10);
        let cut = opening(&long).unwrap();
        assert_eq!(cut, format!("{}…", "é".repeat(OPENING)));

        // A space early on is no place to cut: it would drop most of it.
        let early = format!("a {}", "b".repeat(OPENING + 10));
        let cut = opening(&early).unwrap();
        assert_eq!(cut.chars().count(), OPENING + 1, "{cut}");
    }

    #[test]
    fn an_end_wants_the_person_until_it_is_seen() {
        let mut done = brief("a", 1);
        done.ended = ended(9, Outcome::Completed);
        assert_eq!(done.attention(), Attention::Unseen);

        done.seen = Some(4);
        assert_eq!(done.attention(), Attention::Unseen);

        done.seen = Some(9);
        assert_eq!(done.attention(), Attention::Idle);

        let mut failed = brief("b", 1);
        failed.ended = ended(9, Outcome::Failed);
        assert_eq!(failed.attention(), Attention::Failed);

        let mut stopped = brief("c", 1);
        stopped.ended = ended(9, Outcome::Cancelled);
        assert_eq!(stopped.attention(), Attention::Idle);
    }

    #[test]
    fn a_headless_session_that_finished_is_no_news_and_one_that_failed_is() {
        let mut done = brief("tool", 1);
        done.attended = false;
        done.ended = ended(9, Outcome::Completed);
        assert_eq!(done.attention(), Attention::Idle);

        let mut failed = brief("tool", 1);
        failed.attended = false;
        failed.ended = ended(9, Outcome::Failed);
        assert_eq!(failed.attention(), Attention::Failed);

        let mut asked = brief("tool", 1);
        asked.attended = false;
        asked.ended = ended(9, Outcome::ApprovalRequired);
        assert_eq!(asked.attention(), Attention::Failed);
    }

    #[test]
    fn an_attended_session_that_finished_is_unseen_until_it_is_seen() {
        let mut done = brief("here", 1);
        done.ended = ended(9, Outcome::Completed);
        assert_eq!(done.attention(), Attention::Unseen);

        done.seen = Some(9);
        assert_eq!(done.attention(), Attention::Idle);
    }

    #[test]
    fn of_a_child_only_a_question_is_the_persons() {
        let mut child = brief("a/review", 1);
        child.ended = ended(9, Outcome::Failed);
        assert_eq!(child.attention(), Attention::Idle);

        child.ended = None;
        child.phase = Some(Phase::Approval);
        assert_eq!(child.attention(), Attention::Asking);
    }

    #[test]
    fn the_list_puts_what_needs_the_person_first_then_the_most_recent() {
        let mut idle_old = brief("old", 1);
        idle_old.ended = ended(3, Outcome::Completed);
        idle_old.seen = Some(3);

        let idle_new = brief("new", 5);

        let mut running = brief("running", 2);
        running.phase = Some(Phase::Thinking);

        let mut unseen = brief("unseen", 1);
        unseen.ended = ended(3, Outcome::Completed);

        let mut failed = brief("failed", 1);
        failed.fault = Some("IoError".into());

        let mut asking = brief("parent/asking", 1);
        asking.phase = Some(Phase::Approval);

        let mut resting = brief("new/resting", 9);
        resting.ended = ended(3, Outcome::Completed);

        let briefs = [idle_old, idle_new, running, unseen, failed, asking, resting];
        let ids = |near| {
            let listed = list(&briefs, near).into_iter();
            listed.map(|(depth, brief)| (depth, brief.id.as_str()))
        };

        // An agent that needs nobody is found from its parent.
        assert_eq!(
            ids(None).collect::<Vec<_>>(),
            [
                (1, "parent/asking"),
                (0, "failed"),
                (0, "unseen"),
                (0, "running"),
                (0, "new"),
                (0, "old")
            ]
        );

        // From within its tree it is listed, right beneath its parent.
        let near: Vec<_> = ids(Some("new")).collect();
        assert_eq!(near[4..], [(0, "new"), (1, "new/resting"), (0, "old")]);

        // The whole tree holds every saved session: an agent that needs
        // nobody stands under its parent, in the order it would be found
        // in from there.
        let whole: Vec<(usize, &str)> = tree(&briefs, None)
            .into_iter()
            .map(|(depth, brief)| (depth, brief.id.as_str()))
            .collect();
        assert_eq!(
            whole,
            [
                (1, "parent/asking"),
                (0, "failed"),
                (0, "unseen"),
                (0, "running"),
                (0, "new"),
                (1, "new/resting"),
                (0, "old")
            ]
        );
    }

    #[test]
    fn all_lists_the_archived_sessions_too() {
        let live = brief("live", 1);

        let mut gone = brief("gone", 2);
        gone.archived = true;

        let mut asking = brief("gone/asking", 3);
        asking.archived = true;
        asking.phase = Some(Phase::Approval);

        let briefs = [live, gone, asking];
        let ids: Vec<String> = all(&briefs)
            .into_iter()
            .map(|(_, brief)| brief.id.clone())
            .collect();

        assert_eq!(ids, ["gone", "gone/asking", "live"]);
    }

    #[test]
    fn an_archived_session_is_in_no_list_but_the_one_shown() {
        let live = brief("live", 1);

        let mut gone = brief("gone", 2);
        gone.archived = true;

        let mut asking = brief("gone/asking", 3);
        asking.archived = true;
        asking.phase = Some(Phase::Approval);

        let briefs = [live, gone, asking];
        let ids = |listed: Vec<(usize, &Brief)>| -> Vec<String> {
            listed
                .into_iter()
                .map(|(_, brief)| brief.id.clone())
                .collect()
        };

        assert_eq!(ids(list(&briefs, None)), ["live"]);
        assert_eq!(ids(tree(&briefs, None)), ["live"]);

        // The tree of the session shown is listed whole, archived or not. Its
        // root holds an agent that asks, so it ranks first.
        assert_eq!(
            ids(list(&briefs, Some("gone/asking"))),
            ["gone", "gone/asking", "live"]
        );
        assert_eq!(
            ids(tree(&briefs, Some("gone/asking"))),
            ["gone", "gone/asking", "live"]
        );
    }
}
