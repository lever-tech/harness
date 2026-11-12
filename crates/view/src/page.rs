//! A session as an outline: which blocks its history is, in reading order.
//!
//! This is where the tree a log folds to becomes the tree a person reads.
//! The two differ where reading wants it:
//!
//! - a turn is no block: its children stand at the left edge, and its end
//!   is a footer after them;
//! - work with one step is that step, with several it is a group, so a list
//!   of calls folds to one line and a lone call stands for itself;
//! - what a rewind left behind is a closed group;
//! - after the history comes what is no record yet: the reply as it streams,
//!   then the prompts that wait.
//!
//! What a block's lines say is the renderer's business ([`Key`] names what
//! to draw); which blocks there are, how deep, and when their lines change
//! is decided here, once, for every surface.
pub mod lines;

use crate::outline::{Block, Shape};
use lh_session::{
    history::{End, Id, Kind, Node},
    protocol::Mirror,
};
use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    mem::discriminant,
};

/// What a block of the page is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Key {
    /// A node of the history.
    Node(Id),
    /// How the turn that node `Id` is ended: its time, its cost, its failure.
    Footer(Id),
    /// The reasoning of the reply that is arriving.
    Thinking,
    /// Its text.
    Saying,
    /// A prompt that waits for a turn, by its number.
    Queued(u64),
}

const LEAF: Shape = Shape::Leaf { open: false };

/// The blocks of everything `mirror` holds.
pub fn blocks(mirror: &Mirror) -> Vec<Block<Key>> {
    let mut blocks = Vec::new();

    nodes(mirror.history().nodes(), 0, &mut blocks);

    let stream = &mirror.stream;
    if !stream.reasoning.is_empty() {
        blocks.push(Block {
            key: Key::Thinking,
            depth: 0,
            // While it arrives it is read; as a record it folds.
            shape: Shape::Leaf { open: true },
            stamp: stream.reasoning.len() as u64,
        });
    }
    if !stream.text.is_empty() {
        blocks.push(Block {
            key: Key::Saying,
            depth: 0,
            shape: Shape::Plain,
            stamp: stream.text.len() as u64,
        });
    }

    for input in &mirror.glance.queue {
        blocks.push(Block {
            key: Key::Queued(input.id),
            depth: 0,
            shape: Shape::Plain,
            stamp: 0,
        });
    }

    blocks
}

fn nodes(nodes: &[Node], depth: usize, blocks: &mut Vec<Block<Key>>) {
    for node in nodes {
        let key = Key::Node(node.id);
        let block = |shape, stamp| Block {
            key,
            depth,
            shape,
            stamp,
        };

        match &node.kind {
            Kind::Turn(turn) => {
                self::nodes(&node.children, depth, blocks);

                if let End::Done(_) = turn.end {
                    blocks.push(Block {
                        key: Key::Footer(node.id),
                        depth,
                        shape: LEAF,
                        stamp: 0,
                    });
                }
            }

            Kind::Work => match node.children.as_slice() {
                [only] => self::nodes(std::slice::from_ref(only), depth, blocks),
                steps => {
                    // Its summary counts its steps and says how they stand.
                    let mut revision = DefaultHasher::new();
                    for step in steps {
                        step.id.hash(&mut revision);
                        stamp(step).hash(&mut revision);
                    }
                    let stamp = revision.finish();

                    blocks.push(block(Shape::Group { open: true }, stamp));
                    self::nodes(steps, depth + 1, blocks);
                }
            },

            Kind::Rewind { .. } => {
                blocks.push(block(Shape::Group { open: false }, 0));
                self::nodes(&node.children, depth + 1, blocks);
            }

            Kind::User(_) | Kind::Text(_) => blocks.push(block(Shape::Plain, 0)),

            Kind::Thought(_) | Kind::Call(_) | Kind::Failure(_) | Kind::Edit(_) => {
                blocks.push(block(LEAF, stamp(node)));
            }
        }
    }
}

/// A number that changes whenever the node's lines would.
fn stamp(node: &Node) -> u64 {
    match &node.kind {
        Kind::Call(called) => {
            let policy = called.decision.as_ref().map(|decision| {
                (
                    decision.decision.as_ref().map(discriminant),
                    decision.approval.as_ref().map(discriminant),
                    decision.why.as_deref(),
                )
            });
            let mut revision = DefaultHasher::new();
            (policy, called.result.is_some()).hash(&mut revision);

            revision.finish()
        }
        Kind::Edit(edited) => u64::from(edited.after.is_some()),
        _ => 0,
    }
}
