//! Borrowed lookup and closed-group summaries, built once per mirror snapshot.
use super::calls;
use crate::page;
use lh_core::conversation::Skip;
use lh_session::{
    history::{End, Id, Kind, Node},
    record::EditKind,
};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Default)]
pub(super) struct Counts {
    pub calls: usize,
    /// Calls that ran, and ended other than cleanly.
    pub failed: usize,
    /// Calls the rules or the person refused.
    pub denied: usize,
    /// Calls nothing ran: the turn stopped, or the call could not run.
    pub unrun: usize,
    /// A call a tool still owes its result, with a decision that lets it run.
    pub going: bool,
    pub thoughts: usize,
    /// What lh said in a prompt's place.
    pub notes: usize,
    /// Requests that failed.
    pub faults: usize,
    pub turns: usize,
    /// The context was made anew here, which the model's view no longer
    /// follows whole.
    pub compacted: usize,
}

impl Counts {
    fn add(&mut self, other: &Self) {
        self.calls += other.calls;
        self.failed += other.failed;
        self.denied += other.denied;
        self.unrun += other.unrun;
        self.going |= other.going;
        self.thoughts += other.thoughts;
        self.notes += other.notes;
        self.faults += other.faults;
        self.turns += other.turns;
        self.compacted += other.compacted;
    }

    /// What was done, in one line: the head of a closed list. A call that
    /// did not run is no failure of it, so it is counted apart.
    pub(super) fn summary(&self) -> String {
        let count = page::count;
        let mut parts = Vec::new();

        if self.calls > 0 {
            parts.push(count(self.calls, "call"));
        }
        if self.failed > 0 {
            parts.push(format!("{} failed", self.failed));
        }
        if self.denied > 0 {
            parts.push(format!("{} denied", self.denied));
        }
        if self.unrun > 0 {
            parts.push(format!("{} not run", self.unrun));
        }
        if self.compacted > 0 {
            parts.push(count(self.compacted, "compaction"));
        }
        if self.notes > 0 {
            parts.push(count(self.notes, "note"));
        }
        if self.calls == 0 && self.thoughts > 0 {
            parts.push(count(self.thoughts, "thought"));
        }
        if self.faults > 0 {
            parts.push(count(self.faults, "failed request"));
        }
        if parts.is_empty() {
            parts.push("no reply".into());
        }

        parts.join(" · ")
    }
}

/// Every node by its id, and what each stretch between two things a turn
/// told holds, by its first node.
#[derive(Default)]
pub(super) struct Index<'a> {
    pub nodes: BTreeMap<Id, Entry<'a>>,
    pub between: BTreeMap<Id, Counts>,
}

pub(super) struct Entry<'a> {
    pub node: &'a Node,
    pub counts: Counts,
    pub retried: bool,
}

/// Build keyed references and summaries in one postorder walk. `trailing` is
/// the work the reply arriving now goes on doing: it is owed the steps its
/// record will add, so whatever holds it shows that it is still going.
pub(super) fn nodes(trailing: Option<Id>, nodes: &[Node]) -> Index<'_> {
    let mut index = Index::default();

    collect(nodes, true, trailing, &mut index);
    index
}

/// Count each subtree while recording evidence that a failed request was followed.
fn collect<'a>(
    nodes: &'a [Node],
    live: bool,
    trailing: Option<Id>,
    found: &mut Index<'a>,
) -> Counts {
    let mut total = Counts::default();

    for (index, node) in nodes.iter().enumerate() {
        // A turn that ended owes nothing, and neither does what a rewind
        // left behind.
        let live = live
            && match &node.kind {
                Kind::Rewind { .. } => false,
                Kind::Turn(turn) => matches!(turn.end, End::Open),
                _ => live,
            };
        let mut counts = collect(&node.children, live, trailing, found);
        let entries = &mut found.nodes;

        match &node.kind {
            Kind::Call(called) => {
                counts.calls += 1;
                // A call the gate or the tool skipped did not fail: it did
                // not run, and which of the two it was is its own row's to say.
                match calls::skipped(called) {
                    Some(Skip::Denied | Skip::Declined) => counts.denied += 1,
                    Some(_) => counts.unrun += 1,
                    None => counts.failed += usize::from(calls::failed(called)),
                }
                counts.going |= live && calls::going(called);
            }
            Kind::Edit(edited) => {
                counts.compacted += usize::from(edited.kind() == EditKind::Compaction);
            }
            Kind::Thought(_) => counts.thoughts += 1,
            Kind::Note(_) => counts.notes += 1,
            Kind::Failure(tried) => counts.faults += usize::from(tried.error.is_some()),
            Kind::Turn(_) => {
                counts.turns += 1;

                for (told, run) in page::story(&node.children) {
                    if told {
                        continue;
                    }

                    let mut within = Counts::default();
                    for step in run {
                        within.add(&entries[&step.id].counts);
                    }
                    found.between.insert(run[0].id, within);
                }
            }
            Kind::Work => {
                // The reply arriving now goes on with this work: the steps
                // its record will add are owed, and it holds them.
                counts.going |= live && Some(node.id) == trailing;

                let following = nodes
                    .get(index + 1)
                    .filter(|next| matches!(next.kind, Kind::Text(_)));
                let latest = node
                    .children
                    .last()
                    .map(|child| child.id.seq)
                    .into_iter()
                    .chain(following.map(|next| next.id.seq))
                    .max();

                for child in &node.children {
                    if matches!(child.kind, Kind::Failure(_))
                        && latest.is_some_and(|seq| seq > child.id.seq)
                    {
                        entries
                            .get_mut(&child.id)
                            .expect("child indexed first")
                            .retried = true;
                    }
                }
            }
            _ => {}
        }

        total.add(&counts);
        entries.insert(
            node.id,
            Entry {
                node,
                counts,
                retried: false,
            },
        );
    }
    total
}
