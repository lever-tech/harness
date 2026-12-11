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
    /// Calls a tool still owes the result of, with a decision that lets them
    /// run.
    pub going: usize,
    /// Of those, the ones whose own work is paused while it waits on a child.
    pub waiting: usize,
    pub thoughts: usize,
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
        self.going += other.going;
        self.waiting += other.waiting;
        self.thoughts += other.thoughts;
        self.faults += other.faults;
        self.turns += other.turns;
        self.compacted += other.compacted;
    }

    /// What the block shows while it owes a result: work going, or work
    /// paused while it waits on a child. A list that holds only waits swells
    /// as a whole, and one that holds any work at all shines.
    pub(super) fn motion(&self) -> Option<page::Motion> {
        match (self.going, self.waiting) {
            (0, _) => None,
            (going, waiting) if waiting == going => Some(page::Motion::Breathe),
            _ => Some(page::Motion::Shine),
        }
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

/// Arriving steps that join the open turn's trailing non-told run.
#[derive(Clone, Copy, Default)]
pub(super) struct Arriving {
    pub thoughts: usize,
    pub calls: usize,
    pub going: bool,
}

impl Counts {
    fn add_arriving(&mut self, incoming: Arriving, live: bool) {
        self.thoughts += incoming.thoughts;
        self.calls += incoming.calls;
        if live && incoming.going {
            self.going += incoming.calls;
        }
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

/// Build keyed references and summaries in one postorder walk. `arriving` is
/// what the reply arriving now adds to the open turn's trailing work or
/// between-messages stretch, so counts and active marks stay in sync.
pub(super) fn nodes(arriving: Option<Arriving>, nodes: &[Node]) -> Index<'_> {
    let mut index = Index::default();

    collect(nodes, true, arriving, &mut index);
    index
}

/// Count each subtree while recording evidence that a failed request was followed.
fn collect<'a>(
    nodes: &'a [Node],
    live: bool,
    arriving: Option<Arriving>,
    found: &mut Index<'a>,
) -> Counts {
    let mut total = Counts::default();

    for (index, node) in nodes.iter().enumerate() {
        let is_last = index + 1 == nodes.len();
        let tail = if is_last { arriving } else { None };
        // A turn that ended owes nothing, and neither does what a rewind
        // left behind.
        let node_live = live
            && match &node.kind {
                Kind::Rewind { .. } => false,
                Kind::Turn(turn) => matches!(turn.end, End::Open),
                _ => true,
            };
        let (child_tail, between_tail) = match &node.kind {
            Kind::Turn(turn) if matches!(turn.end, End::Open) => match node.children.last() {
                Some(last) if matches!(last.kind, Kind::Work) => (tail, None),
                Some(last) if !page::told(&last.kind) => (None, tail),
                _ => (None, None),
            },
            _ => (None, None),
        };
        let mut counts = collect(&node.children, node_live, child_tail, found);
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
                if node_live && calls::going(called) {
                    counts.going += 1;
                    counts.waiting += usize::from(calls::waiting(called));
                }
            }
            Kind::Edit(edited) => {
                counts.compacted += usize::from(edited.kind() == EditKind::Compaction);
            }
            Kind::Thought(_) => counts.thoughts += 1,
            Kind::Failure(tried) => counts.faults += usize::from(tried.error.is_some()),
            Kind::Turn(_) => {
                counts.turns += 1;

                let story = page::story(&node.children);
                let last_run = story.len().saturating_sub(1);

                for (run_index, (told, run)) in story.into_iter().enumerate() {
                    if told {
                        continue;
                    }

                    let mut within = Counts::default();
                    for step in run {
                        within.add(&entries[&step.id].counts);
                    }
                    if run_index == last_run
                        && let Some(incoming) = between_tail
                    {
                        within.add_arriving(incoming, node_live);
                    }
                    found.between.insert(run[0].id, within);
                }

                if let Some(incoming) = between_tail {
                    counts.add_arriving(incoming, node_live);
                }
            }
            Kind::Work => {
                // The reply arriving now goes on with this work: the steps
                // its record will add are owed, and it holds them.
                if let Some(incoming) = tail {
                    counts.add_arriving(incoming, node_live);
                }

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
