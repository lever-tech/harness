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
//! How much of it shows is the person's [`Zoom`]: the same tree, with other
//! folds closed until they open them.
//!
//! What a block's lines say is the renderer's business ([`Key`] names what
//! to draw); which blocks there are, how deep, and when their lines change
//! is decided here, once, for every surface.
pub mod lines;

use crate::outline::{Block, Shape};
use lh_session::{
    history::{End, Id, Kind, Node, Turn},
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
    /// In the story: what a turn did before it answered, from node `Id` on.
    Between(Id),
    /// How the sessions beneath this one stand: the last block of all.
    Agents,
}

/// A number of things in words: `1 call`, `3 calls`.
pub(crate) fn count(number: usize, what: &str) -> String {
    match number {
        1 => format!("1 {what}"),
        _ => format!("{number} {what}s"),
    }
}

/// How much of a session shows before the person opens anything.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Zoom {
    /// What was asked and what was answered. Everything a turn did in
    /// between is one line.
    Story,
    /// And a line for each thing done: a call, a thought, a note.
    #[default]
    Steps,
    /// And what each of them holds: output, reasoning, the turn's ledger.
    All,
}

impl Zoom {
    pub const LEVELS: [Self; 3] = [Self::Story, Self::Steps, Self::All];

    /// The level one step from this, towards everything or the story;
    /// the last stays.
    pub fn step(self, closer: bool) -> Self {
        match (self, closer) {
            (Self::Story, true) | (Self::All, false) => Self::Steps,
            (Self::Steps, true) | (Self::All, true) => Self::All,
            (Self::Steps, false) | (Self::Story, false) => Self::Story,
        }
    }

    /// The next level, around: one key reaches all three.
    pub fn next(self) -> Self {
        match self {
            Self::All => Self::Story,
            other => other.step(true),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Story => "story",
            Self::Steps => "steps",
            Self::All => "everything",
        }
    }

    /// What shows at this level, for whoever just chose it.
    pub fn about(self) -> &'static str {
        match self {
            Self::Story => "prompts and answers",
            Self::Steps => "a line for each call",
            Self::All => "every output and thought",
        }
    }
}

/// What a turn told the person: a prompt of theirs, and the answer it
/// ended with. The rest is what it did in between.
fn told(turn: &Turn, children: &[Node], child: &Node) -> bool {
    let last = children.last().is_some_and(|last| last.id == child.id);
    let answer = last && matches!(turn.end, End::Done(_)) && matches!(child.kind, Kind::Text(_));

    answer || matches!(child.kind, Kind::User(_))
}

/// A turn's children in runs: `true` with what it told, `false` with what
/// it did in between.
pub(crate) fn story<'a>(turn: &Turn, children: &'a [Node]) -> Vec<(bool, &'a [Node])> {
    children
        .chunk_by(|a, b| told(turn, children, a) == told(turn, children, b))
        .map(|run| (told(turn, children, &run[0]), run))
        .collect()
}

/// The blocks of everything `mirror` holds, as `zoom` folds them.
pub fn blocks(mirror: &Mirror, zoom: Zoom) -> Vec<Block<Key>> {
    let mut blocks = Vec::new();

    nodes(mirror.history().nodes(), 0, zoom, &mut blocks);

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

/// The block that says `agents`, how the sessions beneath this one stand,
/// when there are any. It comes after everything `blocks` gives: a mirror
/// holds one session, and whoever holds them all knows the rest.
pub fn beneath(agents: &str) -> Option<Block<Key>> {
    let mut hasher = DefaultHasher::new();
    agents.hash(&mut hasher);

    (!agents.is_empty()).then(|| Block {
        key: Key::Agents,
        depth: 0,
        shape: Shape::Plain,
        stamp: hasher.finish(),
    })
}

fn nodes(nodes: &[Node], depth: usize, zoom: Zoom, blocks: &mut Vec<Block<Key>>) {
    // What holds detail is open only when everything shows.
    let leaf = Shape::Leaf {
        open: zoom == Zoom::All,
    };

    for node in nodes {
        let key = Key::Node(node.id);
        let block = |shape, stamp| Block {
            key,
            depth,
            shape,
            stamp,
        };

        match &node.kind {
            Kind::Turn(turn) if zoom == Zoom::Story => {
                for (told, run) in story(turn, &node.children) {
                    match run {
                        // One thing done stands for itself, as a lone call does.
                        _ if told => self::nodes(run, depth, zoom, blocks),
                        [only] => self::nodes(std::slice::from_ref(only), depth, zoom, blocks),
                        _ => between(run, depth, zoom, blocks),
                    }
                }
                footer(node, turn, depth, leaf, blocks);
            }

            Kind::Turn(turn) => {
                self::nodes(&node.children, depth, zoom, blocks);
                footer(node, turn, depth, leaf, blocks);
            }

            Kind::Work => match node.children.as_slice() {
                [only] => self::nodes(std::slice::from_ref(only), depth, zoom, blocks),
                steps => {
                    // Its summary counts its steps and says how they stand.
                    let mut revision = DefaultHasher::new();
                    for step in steps {
                        step.id.hash(&mut revision);
                        stamp(step).hash(&mut revision);
                    }
                    let stamp = revision.finish();

                    let open = zoom != Zoom::Story;
                    blocks.push(block(Shape::Group { open }, stamp));
                    self::nodes(steps, depth + 1, zoom, blocks);
                }
            },

            Kind::Rewind { .. } => {
                let open = zoom == Zoom::All;
                blocks.push(block(Shape::Group { open }, 0));
                self::nodes(&node.children, depth + 1, zoom, blocks);
            }

            // A prompt sent with files holds them as its detail.
            Kind::User(said) if said.own.is_some() => blocks.push(block(leaf, 0)),

            Kind::User(_) | Kind::Text(_) | Kind::Note(_) => blocks.push(block(Shape::Plain, 0)),

            Kind::Thought(_) | Kind::Call(_) | Kind::Failure(_) | Kind::Edit(_) => {
                blocks.push(block(leaf, stamp(node)));
            }
        }
    }
}

/// How the turn `node` is ended, once it has.
fn footer(node: &Node, turn: &Turn, depth: usize, shape: Shape, blocks: &mut Vec<Block<Key>>) {
    if let End::Done(_) = turn.end {
        blocks.push(Block {
            key: Key::Footer(node.id),
            depth,
            shape,
            stamp: 0,
        });
    }
}

/// What a turn did between two things it told, as one closed group.
fn between(run: &[Node], depth: usize, zoom: Zoom, blocks: &mut Vec<Block<Key>>) {
    let mut within = Vec::new();
    nodes(run, depth + 1, zoom, &mut within);

    // Its summary counts what is in it and says how it stands.
    let mut revision = DefaultHasher::new();
    for block in &within {
        (block.key, block.stamp).hash(&mut revision);
    }

    blocks.push(Block {
        key: Key::Between(run[0].id),
        depth,
        shape: Shape::Group { open: false },
        stamp: revision.finish(),
    });
    blocks.append(&mut within);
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
