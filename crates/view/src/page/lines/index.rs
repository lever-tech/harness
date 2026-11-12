//! Borrowed lookup and closed-group summaries, built once per mirror snapshot.
use super::calls;
use lh_session::history::{Id, Kind, Node};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Counts {
    pub calls: usize,
    pub failed: usize,
    pub thoughts: usize,
    pub turns: usize,
}

pub(super) struct Entry<'a> {
    pub node: &'a Node,
    pub counts: Counts,
    pub retried: bool,
}

/// Build keyed references and summaries in one postorder walk.
pub(super) fn nodes(nodes: &[Node]) -> BTreeMap<Id, Entry<'_>> {
    let mut entries = BTreeMap::new();
    collect(nodes, &mut entries);
    entries
}

/// Count each subtree while recording evidence that a failed request was followed.
fn collect<'a>(nodes: &'a [Node], entries: &mut BTreeMap<Id, Entry<'a>>) -> Counts {
    let mut total = Counts::default();

    for (index, node) in nodes.iter().enumerate() {
        let mut counts = collect(&node.children, entries);
        match &node.kind {
            Kind::Call(called) => {
                counts.calls += 1;
                counts.failed += usize::from(calls::failed(called));
            }
            Kind::Thought(_) => counts.thoughts += 1,
            Kind::Turn(_) => counts.turns += 1,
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

        total.calls += counts.calls;
        total.failed += counts.failed;
        total.thoughts += counts.thoughts;
        total.turns += counts.turns;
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
