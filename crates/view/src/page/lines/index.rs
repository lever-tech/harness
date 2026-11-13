//! Borrowed lookup and closed-group summaries, built once per mirror snapshot.
use super::calls;
use crate::page;
use lh_session::history::{Id, Kind, Node};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Default)]
pub(super) struct Counts {
    pub calls: usize,
    /// Calls that failed.
    pub failed: usize,
    pub thoughts: usize,
    /// What the model said before it went on working.
    pub notes: usize,
    /// Requests that failed.
    pub faults: usize,
    pub turns: usize,
}

impl Counts {
    fn add(&mut self, other: &Self) {
        self.calls += other.calls;
        self.failed += other.failed;
        self.thoughts += other.thoughts;
        self.notes += other.notes;
        self.faults += other.faults;
        self.turns += other.turns;
    }

    /// What was done, in one line: the head of a closed list.
    pub(super) fn summary(&self) -> String {
        let count = page::count;
        let mut parts = Vec::new();

        if self.calls > 0 {
            parts.push(count(self.calls, "call"));
        }
        if self.failed > 0 {
            parts.push(format!("{} failed", self.failed));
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

/// Build keyed references and summaries in one postorder walk.
pub(super) fn nodes(nodes: &[Node]) -> Index<'_> {
    let mut index = Index::default();
    collect(nodes, &mut index);
    index
}

/// Count each subtree while recording evidence that a failed request was followed.
fn collect<'a>(nodes: &'a [Node], found: &mut Index<'a>) -> Counts {
    let mut total = Counts::default();

    for (index, node) in nodes.iter().enumerate() {
        let mut counts = collect(&node.children, found);
        let entries = &mut found.nodes;

        match &node.kind {
            Kind::Call(called) => {
                counts.calls += 1;
                counts.failed += usize::from(calls::failed(called));
            }
            Kind::Thought(_) => counts.thoughts += 1,
            Kind::Failure(tried) => counts.faults += usize::from(tried.error.is_some()),
            Kind::Turn(turn) => {
                counts.turns += 1;

                for (told, run) in page::story(turn, &node.children) {
                    if told {
                        continue;
                    }

                    let mut within = Counts::default();
                    for step in run {
                        within.add(&entries[&step.id].counts);
                        within.notes += usize::from(matches!(step.kind, Kind::Text(_)));
                    }
                    found.between.insert(run[0].id, within);
                }
            }
            Kind::Work => {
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
