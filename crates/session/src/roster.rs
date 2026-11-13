//! The sessions a person has, and which of them wants that person now.
//!
//! The owner keeps one [`Brief`] per session and sends each one again when
//! it changes. Every client lists them with [`order`], so the terminal, the
//! page and the phone agree on what comes first.
use crate::record::{Outcome, Seq};
use lh_core::{status::Phase, usage::UsageTotal};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;

/// How a session's last turn ended.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Ended {
    /// The `done` record.
    pub seq: Seq,
    pub outcome: Outcome,
    /// What failed, by name, when the turn failed.
    pub error: Option<String>,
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
    pub name: Option<String>,
    pub profile: String,
    pub model: String,
    pub turns: u64,
    pub usage: UsageTotal,
    /// When it last took a prompt, or began or ended a turn.
    pub active_ms: u64,
    /// The running turn's phase.
    pub phase: Option<Phase>,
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
    pub fn rank(&self) -> (Attention, Reverse<u64>) {
        (self.attention(), Reverse(self.active_ms))
    }

    /// A child's turns end for its parent, which is told by its `wait`: of
    /// a child, only a question is the person's.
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
                    Outcome::Completed => Attention::Unseen,
                    // The person stopped it: that is no news to them.
                    Outcome::Cancelled => Attention::Idle,
                }
            }
            _ => Attention::Idle,
        }
    }
}

/// The order of the list: what needs the person, then what runs, then the
/// rest; within each, the most recently active first.
pub fn order(briefs: &mut [Brief]) {
    briefs.sort_by(|a, b| a.rank().cmp(&b.rank()).then_with(|| a.id.cmp(&b.id)));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn brief(id: &str, active_ms: u64) -> Brief {
        Brief {
            id: id.into(),
            name: None,
            profile: "default".into(),
            model: "m".into(),
            turns: 1,
            usage: UsageTotal::default(),
            active_ms,
            phase: None,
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
        })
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

        let mut briefs = vec![idle_old, idle_new, running, unseen, failed, asking];
        order(&mut briefs);

        let ids: Vec<_> = briefs.iter().map(|brief| brief.id.as_str()).collect();
        assert_eq!(
            ids,
            ["parent/asking", "failed", "unseen", "running", "new", "old"]
        );
    }
}
