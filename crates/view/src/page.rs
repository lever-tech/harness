//! A session as an outline: which blocks its history is, in reading order.
//!
//! This is where the tree a log folds to becomes the tree a person reads.
//! The two differ where reading wants it:
//!
//! - a turn is no block: its children stand at the left edge, and its end
//!   is a footer after them;
//! - every message a turn showed stands as itself, and what it did between
//!   two of them is a group: a list of calls folds to one line, and so does
//!   a lone call, which is a list of one;
//! - the reply that is no record yet stands where its record will put it,
//!   and the prompts that wait come after the turn.
//!
//! How much of it shows is the person's [`Zoom`]: the same tree, with other
//! folds closed until they open them.
//!
//! What a block's lines say is the renderer's business ([`Key`] names what
//! to draw); which blocks there are, how deep, and when their lines change
//! is decided here, once, for every surface. A block that shows work still
//! going is stamped anew at every frame of its mark, so whoever paints it
//! knows to paint it again and no surface keeps a frame past its time.
pub mod lines;

/// How much of a session shows. The levels are `lh_front`'s, so the
/// configuration of a client reads the name its view is drawn at.
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use lh_front::zoom::Zoom;

use crate::{
    motion,
    outline::{self, Block, Shape},
    page::lines::Lines,
};
use lh_core::{conversation::Role, status::Phase};
use lh_session::{
    client::Mirror,
    history::{End, Id, Kind, Node, Part, Turn},
    protocol::Event,
    record::Record,
};
use std::{
    collections::{BTreeMap, BTreeSet, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    mem::discriminant,
};

/// Where the light of each block stands, as the client has seen it: a light
/// held at the front of words still being written, or the phase it keeps once
/// it has let go of them.
///
/// A light that lets go of a front goes on from the cell it stood on, so the
/// frame it let go on is the block's own from then on and never another row's.
/// It never goes back to the front: the words are whole, and a row that
/// widened under them is still the row the light crosses.
#[derive(Default)]
pub(crate) struct Shine {
    light: BTreeMap<Key, Light>,
}

/// What a client has seen of one block's light.
#[derive(Clone, Copy)]
enum Light {
    /// Held at the front, on the last cell the reveal had shown.
    Held(usize),
    /// Let go of the front: how far the light stands off the frame's own
    /// phase.
    Phase(u64),
}

impl Shine {
    /// How far the light of `key` stands off the frame's own phase: nothing at
    /// all for a block that has never held a front.
    pub(crate) fn phase(&self, key: &Key) -> u64 {
        match self.light.get(key) {
            Some(Light::Phase(phase)) => *phase,
            _ => 0,
        }
    }

    /// Takes the light of every block on the page where its words have left
    /// it, and forgets every block the page no longer draws.
    ///
    /// `lines` is the same lines the page is about to be laid out from, and
    /// `width` the screen it is laid out on, so that a light lets go of a
    /// front on the frame the words of that front are whole and on no other.
    pub(crate) fn let_go(
        &mut self,
        blocks: &[Block<Key>],
        width: usize,
        now_ms: u64,
        lines: &Lines<'_>,
    ) {
        let drawn: BTreeSet<&Key> = blocks.iter().map(|block| &block.key).collect();

        self.light.retain(|key, _| drawn.contains(key));

        for block in blocks {
            // A light that has let go of a front never goes back to one: the
            // words were whole when it let go, and a row that widened under
            // them since is still a row it crosses.
            if let Some(Light::Phase(_)) = self.light.get(&block.key) {
                continue;
            }

            let room = outline::room(width, block);

            match lines.front(&block.key, room) {
                Some(cells) => {
                    self.light.insert(block.key, Light::Held(cells));
                }
                // The words are whole, or have filled the row. A light held
                // there goes on from the cell it stood on; a light that never
                // held a front is crossed by the train the frame gives it.
                None => {
                    if let Some(Light::Held(cells)) = self.light.get(&block.key) {
                        let phase = motion::phase(cells.saturating_sub(1), now_ms);

                        self.light.insert(block.key, Light::Phase(phase));
                    }
                }
            }
        }
    }
}

/// What a block of the page is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Key {
    /// A node of the history.
    Node(Id),
    /// How the turn that node `Id` is ended: its time, its cost, its failure.
    Footer(Id),
    /// The reasoning of the reply that is arriving.
    Thinking,
    /// The arguments of a call that are arriving: a call with no record yet.
    Calling,
    /// Its text.
    Saying,
    /// A prompt that waits for a turn, by its number.
    Queued(u64),
    /// In the story: what a turn did between two things it told, from node
    /// `Id` on.
    Between(Id),
}

/// Which live blocks an in-order event will record, if the mirror takes it.
/// A generic call preview has no one successor in a reply with tool calls.
pub fn recorded(mirror: &Mirror, event: &Event) -> Vec<(Key, Key)> {
    let Event::Record { seq, record } = event else {
        return Vec::new();
    };
    let Record::Message { message, .. } = &**record else {
        return Vec::new();
    };
    if *seq != mirror.history().next() || message.role() != Role::Assistant {
        return Vec::new();
    }

    [
        (
            Key::Thinking,
            Part::Thought,
            &mirror.stream.reasoning,
            &message.reasoning(),
        ),
        (
            Key::Saying,
            Part::Text,
            &mirror.stream.text,
            &message.content(),
        ),
    ]
    .into_iter()
    .filter(|(_, _, live, recorded)| {
        !live.is_empty() && recorded.as_ref().is_some_and(|text| !text.is_empty())
    })
    .map(|(from, part, _, _)| (from, Key::Node(Id { seq: *seq, part })))
    .collect()
}

/// A number of things in words: `1 call`, `3 calls`.
pub(crate) fn count(number: usize, what: &str) -> String {
    match number {
        1 => format!("1 {what}"),
        _ => format!("{number} {what}s"),
    }
}

/// What a turn told the person: a prompt of theirs, and every message the
/// model stood behind. The rest is what it did in between, and that is what
/// a list folds.
pub(crate) fn told(kind: &Kind) -> bool {
    matches!(kind, Kind::User(_) | Kind::Text(_))
}

/// A turn's children in runs: `true` with what it told, `false` with what
/// it did in between.
pub(crate) fn story(children: &[Node]) -> Vec<(bool, &[Node])> {
    children
        .chunk_by(|a, b| told(&a.kind) == told(&b.kind))
        .map(|run| (told(&run[0].kind), run))
        .collect()
}

/// What is no record yet: a part of the reply that is arriving.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Arriving {
    /// Its reasoning.
    Thought,
    /// Its text.
    Text,
    /// The arguments of a call it is writing.
    Call,
}

impl Arriving {
    fn key(self) -> Key {
        match self {
            Self::Thought => Key::Thinking,
            Self::Text => Key::Saying,
            Self::Call => Key::Calling,
        }
    }

    /// Whether the record will put it among the steps of the turn's work.
    pub(crate) fn work(self) -> bool {
        matches!(self, Self::Thought | Self::Call)
    }
}

/// The parts of the reply that are arriving, in the order its record will
/// put them: the reasoning it began with, then its text, then the calls it
/// wrote after it.
pub(crate) fn arriving(mirror: &Mirror) -> Vec<Arriving> {
    let stream = &mirror.stream;
    let mut arriving = Vec::new();

    if !stream.reasoning.is_empty() {
        arriving.push(Arriving::Thought);
    }
    if !stream.text.is_empty() {
        arriving.push(Arriving::Text);
    }
    if stream.calling || !stream.calls.is_empty() {
        arriving.push(Arriving::Call);
    }
    arriving
}

/// How much of what has arrived a layout shows. The text is whole until a
/// client decides to show it as it comes: see [`crate::reveal`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Shown {
    pub text: usize,
    pub reasoning: usize,
}

impl Shown {
    /// The whole of what has arrived, as a surface that invents no pace of
    /// its own shows it.
    pub fn whole(mirror: &Mirror) -> Self {
        Self {
            text: mirror.stream.text.len(),
            reasoning: mirror.stream.reasoning.len(),
        }
    }

    /// The part of arriving reply text this shows.
    pub fn of_text<'a>(&self, text: &'a str) -> &'a str {
        crate::reveal::prefix(text, self.text)
    }

    /// The part of arriving reasoning this shows.
    pub fn of_reasoning<'a>(&self, reasoning: &'a str) -> &'a str {
        crate::reveal::prefix(reasoning, self.reasoning)
    }
}

/// What the log does not hold yet, as the layout sees it: whether work is
/// still going, which frame its mark shows, and how much is shown of what
/// has arrived.
#[derive(Clone, Copy)]
struct Fresh {
    /// The owner reports an active phase: what is not a record yet is still coming.
    running: bool,
    thinking: bool,
    /// The frame a mark of work still going shows now.
    frame: u64,
    /// What is shown of the reasoning, the text, and the tool call names.
    reasoning: u64,
    text: u64,
    calls: u64,
    /// How long the reasoning arriving now has taken, where it is being timed:
    /// its time is part of its lines and changes with the clock.
    thought: Option<u64>,
}

/// The blocks of everything `mirror` holds, as `zoom` folds them. What is
/// no record yet stands where its record will put it, without a frame of
/// its mark turning: a surface with a clock asks for those.
pub fn blocks(mirror: &Mirror, zoom: Zoom) -> Vec<Block<Key>> {
    blocks_at(mirror, zoom, 0, &Shown::whole(mirror))
}

/// The blocks at `now_ms`, showing what `shown` shows: a mark of work still
/// going shows the frame of then, and every block that shows one is stamped
/// anew at each frame — as is a block whose shown text has grown.
pub fn blocks_at(mirror: &Mirror, zoom: Zoom, now_ms: u64, shown: &Shown) -> Vec<Block<Key>> {
    let stream = &mirror.stream;
    let mut calls = DefaultHasher::new();
    stream.calls.hash(&mut calls);

    let thinking = thought_active(mirror);
    let thought = thinking
        .then(|| {
            let status = mirror.status.as_ref()?;
            Some(
                status
                    .phase_elapsed_ms
                    .saturating_add(now_ms.saturating_sub(mirror.status_ms())),
            )
        })
        .flatten();
    let fresh = Fresh {
        running: actions_active(mirror),
        thinking,
        frame: motion::frame(now_ms),
        reasoning: shown.reasoning as u64,
        text: shown.text as u64,
        calls: calls.finish(),
        thought,
    };
    let mut blocks = Vec::new();

    nodes(
        mirror.history().nodes(),
        0,
        zoom,
        &arriving(mirror),
        &fresh,
        &mut blocks,
    );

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

/// Is there still active work rather than waiting on consent, retry, or queue?
pub(crate) fn actions_active(mirror: &Mirror) -> bool {
    mirror
        .status
        .as_ref()
        .is_some_and(|status| lines::live::phase_active(status.phase))
        && mirror.question.is_none()
}

/// Reasoning stops spinning as soon as the owner starts the message or call.
pub(crate) fn thought_active(mirror: &Mirror) -> bool {
    !mirror.stream.reasoning.is_empty()
        && mirror
            .status
            .as_ref()
            .is_some_and(|status| status.phase == Phase::Thinking)
        && mirror.question.is_none()
}

/// The blocks of these nodes in order, with what is arriving going on with
/// the last of them.
fn nodes(
    nodes: &[Node],
    depth: usize,
    zoom: Zoom,
    arriving: &[Arriving],
    fresh: &Fresh,
    blocks: &mut Vec<Block<Key>>,
) {
    for (index, node) in nodes.iter().enumerate() {
        let tail = if index + 1 == nodes.len() {
            arriving
        } else {
            &[]
        };

        node_blocks(node, depth, zoom, tail, fresh, blocks);
    }
}

/// One node of the log, and what is arriving after it.
fn node_blocks(
    node: &Node,
    depth: usize,
    zoom: Zoom,
    tail: &[Arriving],
    fresh: &Fresh,
    blocks: &mut Vec<Block<Key>>,
) {
    // What holds detail is open only when everything shows.
    let leaf = Shape::Leaf {
        open: zoom == Zoom::All,
    };
    let block = |shape, stamp| Block {
        key: Key::Node(node.id),
        depth,
        shape,
        stamp,
    };

    match &node.kind {
        Kind::Turn(turn) => {
            let tail = if matches!(turn.end, End::Open) {
                tail
            } else {
                &[]
            };
            let fresh = Fresh {
                running: fresh.running && matches!(turn.end, End::Open),
                ..*fresh
            };
            turn_blocks(node, depth, zoom, tail, &fresh, blocks);
            footer(node, turn, depth, leaf, blocks);
        }

        Kind::Work => work(node, &node.children, tail, depth, zoom, fresh, blocks),

        // A prompt sent with files holds them as its detail.
        Kind::User(said) if said.own().is_some() => blocks.push(block(leaf, 0)),

        Kind::User(_) | Kind::Text(_) => blocks.push(block(Shape::Plain, 0)),

        Kind::Thought(_) | Kind::Call(_) | Kind::Failure(_) | Kind::Edit(_) | Kind::Withheld(_) => {
            blocks.push(block(leaf, stamp(node, fresh)));
        }
    }
}

/// A turn: what it told at the left edge, what it did between two things it
/// told in one line each, and the reply arriving where its record will go.
fn turn_blocks(
    node: &Node,
    depth: usize,
    zoom: Zoom,
    arriving: &[Arriving],
    fresh: &Fresh,
    blocks: &mut Vec<Block<Key>>,
) {
    let units = units(&node.children, arriving);

    match zoom {
        Zoom::Story => {
            for run in runs(&units) {
                match run {
                    // One thing done is a list of one, as a lone call is.
                    [only] => walk(std::slice::from_ref(only), depth, zoom, fresh, blocks),
                    _ if run[0].told() => walk(run, depth, zoom, fresh, blocks),
                    _ => between(run, depth, zoom, fresh, blocks),
                }
            }
        }
        _ => walk(&units, depth, zoom, fresh, blocks),
    }
}

/// A child of a turn as it stands: a node of the log, or what is no record
/// yet, or the work the reply arriving now goes on doing.
enum Unit<'a> {
    Node(&'a Node),
    /// The work the turn ends in, and the steps its record will add to it.
    Work(&'a Node, Vec<Arriving>),
    Arriving(Arriving),
}

impl Unit<'_> {
    fn told(&self) -> bool {
        match self {
            Self::Node(node) => told(&node.kind),
            // Work is never told, whatever arrives with it.
            Self::Work(_, _) => false,
            Self::Arriving(Arriving::Text) => true,
            Self::Arriving(_) => false,
        }
    }
}

/// The turn's children as they stand, with the work it ends in taking what
/// the reply arriving is doing, as its record will.
fn units<'a>(children: &'a [Node], arriving: &[Arriving]) -> Vec<Unit<'a>> {
    let mut units: Vec<Unit<'a>> = children.iter().map(Unit::Node).collect();

    let ends_in_work = children
        .last()
        .is_some_and(|last| matches!(last.kind, Kind::Work));
    if ends_in_work
        && arriving.first().is_some_and(|item| item.work())
        && let Some(Unit::Node(work)) = units.pop()
    {
        units.push(Unit::Work(work, Vec::new()));
    }

    for item in arriving {
        let joined = match units.last_mut() {
            // A message of its own never joins the work, and a call of a
            // later reply begins its own.
            Some(Unit::Work(_, steps)) if item.work() => {
                steps.push(*item);
                true
            }
            _ => false,
        };

        if !joined {
            units.push(Unit::Arriving(*item));
        }
    }

    units
}

/// The units in runs: `true` with what the turn told, `false` with what it
/// did in between.
fn runs<'u, 'a>(units: &'u [Unit<'a>]) -> Vec<&'u [Unit<'a>]> {
    units.chunk_by(|a, b| a.told() == b.told()).collect()
}

fn walk(units: &[Unit], depth: usize, zoom: Zoom, fresh: &Fresh, blocks: &mut Vec<Block<Key>>) {
    for unit in units {
        match unit {
            Unit::Node(node) => node_blocks(node, depth, zoom, &[], fresh, blocks),
            Unit::Work(node, steps) => {
                work(node, &node.children, steps, depth, zoom, fresh, blocks)
            }
            Unit::Arriving(arriving) => blocks.push(arrival(*arriving, depth, zoom, fresh)),
        }
    }
}

/// What the turn did in one stretch: a list whose summary counts its steps,
/// a lone call among them. Only a lone step that is no call stands for itself.
fn work(
    node: &Node,
    steps: &[Node],
    tail: &[Arriving],
    depth: usize,
    zoom: Zoom,
    fresh: &Fresh,
    blocks: &mut Vec<Block<Key>>,
) {
    match (steps, tail) {
        // Nothing came of this stretch.
        ([], []) => {}

        // A lone step that is no call stands for itself, where the list would
        // have put it. A lone call is a list of one, so it folds as one does.
        ([only], []) if !matches!(only.kind, Kind::Call(_)) => {
            nodes(std::slice::from_ref(only), depth, zoom, &[], fresh, blocks)
        }
        // A lone thought still arriving stands for itself. An arriving call
        // joins a work that is already recorded, and a lone one has none here.
        ([], [only]) if !matches!(only, Arriving::Call) => {
            blocks.push(arrival(*only, depth, zoom, fresh))
        }

        _ => {
            let mut within = Vec::new();
            nodes(steps, depth + 1, zoom, &[], fresh, &mut within);
            for item in tail {
                within.push(arrival(*item, depth + 1, zoom, fresh));
            }

            // Its summary counts its steps and says how they stand, and
            // moves with them while one of them is still going.
            let mut revision = DefaultHasher::new();
            for block in &within {
                (block.key, block.stamp).hash(&mut revision);
            }

            let open = zoom != Zoom::Story;
            blocks.push(Block {
                key: Key::Node(node.id),
                depth,
                shape: Shape::Group { open },
                stamp: revision.finish(),
            });
            blocks.append(&mut within);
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
fn between(run: &[Unit], depth: usize, zoom: Zoom, fresh: &Fresh, blocks: &mut Vec<Block<Key>>) {
    // The head of a list is a record's own: what is still arriving and has
    // no record to begin it stands for itself.
    let first = match &run[0] {
        Unit::Node(node) | Unit::Work(node, _) => node.id,
        Unit::Arriving(_) => return walk(run, depth, zoom, fresh, blocks),
    };

    let mut within = Vec::new();
    walk(run, depth + 1, zoom, fresh, &mut within);

    // Its summary counts what is in it and says how it stands.
    let mut revision = DefaultHasher::new();
    for block in &within {
        (block.key, block.stamp).hash(&mut revision);
    }

    blocks.push(Block {
        key: Key::Between(first),
        depth,
        shape: Shape::Group { open: false },
        stamp: revision.finish(),
    });
    blocks.append(&mut within);
}

/// A block for a part of the reply that is no record yet.
fn arrival(arriving: Arriving, depth: usize, zoom: Zoom, fresh: &Fresh) -> Block<Key> {
    let (shape, stamp) = match arriving {
        Arriving::Thought => (
            Shape::Leaf {
                open: zoom == Zoom::All,
            },
            mark(fresh.reasoning, fresh.frame, fresh.thinking, fresh.thought),
        ),
        // Its text stands as a message of its own, with nothing to fold.
        Arriving::Text => (Shape::Plain, fresh.text),
        Arriving::Call => (
            Shape::Plain,
            mark(fresh.calls, fresh.frame, fresh.running, None),
        ),
    };

    Block {
        key: arriving.key(),
        depth,
        shape,
        stamp,
    }
}

/// A stamp that moves as what is arriving grows, changes active state, or turns.
fn mark(size: u64, frame: u64, active: bool, time: Option<u64>) -> u64 {
    let mut revision = DefaultHasher::new();
    (size, active).hash(&mut revision);

    if active {
        frame.hash(&mut revision);
    }
    time.hash(&mut revision);
    revision.finish()
}

/// A number that changes whenever the node's lines would.
fn stamp(node: &Node, fresh: &Fresh) -> u64 {
    match &node.kind {
        Kind::Call(called) => {
            let policy = called.decision.as_ref().map(|decision| {
                (
                    decision.decision.as_ref().map(discriminant),
                    decision.approval.as_ref().map(discriminant),
                    decision.why.as_deref(),
                )
            });
            let going = fresh.running && lines::call_going(called);
            let mut revision = DefaultHasher::new();
            (policy, called.result.is_some(), going).hash(&mut revision);

            if going {
                fresh.frame.hash(&mut revision);
            }

            revision.finish()
        }
        Kind::Edit(edited) => u64::from(edited.after.is_some()),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page::lines::{Env, Lines};
    use lh_core::status::{Phase, Status};
    use lh_core::time::Wall;
    use lh_session::{
        machine::{Delta, Live},
        protocol::Event as MachineEvent,
    };

    /// A mirror whose reply is thinking `reasoning`, as the owner says.
    fn thinking(reasoning: &str) -> Mirror {
        let mut mirror = Mirror::new("s");

        mirror.apply(
            MachineEvent::Head {
                next: 0,
                glance: Box::default(),
                status: None,
                runtime: Default::default(),
                catchup: Vec::new(),
            },
            None,
            0,
            0,
        );
        mirror.apply(
            MachineEvent::Live(Live::Delta(Delta::Reasoning(reasoning.into()))),
            None,
            0,
            0,
        );
        mirror.apply(
            MachineEvent::Status {
                status: Some(Status {
                    run: 1,
                    phase: Phase::Thinking,
                    phase_elapsed_ms: 0,
                    turn_started_unix_ms: Wall::from_millis(0),
                    turn_elapsed_ms: 0,
                    attempt: 1,
                    retry: None,
                    call: None,
                }),
                runtime: Default::default(),
            },
            None,
            0,
            0,
        );

        mirror
    }

    /// The one block a thought is.
    fn block() -> Block<Key> {
        Block {
            key: Key::Thinking,
            depth: 0,
            shape: Shape::Leaf { open: false },
            stamp: 0,
        }
    }

    /// The width a screen gives a thought's row.
    const ROOM: usize = 22;

    #[test]
    fn a_light_that_let_go_of_a_front_is_never_held_at_one_again() {
        let env = Env::default();
        // A first line forty cells long with no newline in it: the words are
        // still being written, and the narrower screen cannot hold them.
        let mirror = thinking(&"x".repeat(40));
        let mut shine = Shine::default();
        let blocks = [block()];
        let lines = Lines::new(&mirror, &env);

        // A screen wide enough for them: the light is held at their front.
        shine.let_go(&blocks, 120, 0, &lines);
        assert_eq!(shine.phase(&Key::Thinking), 0, "held, on the frame's phase");

        // Narrower than the words are: the row cuts them, so the light lets go
        // of the front and goes on from the cell the front had reached.
        let held = lines.front(&Key::Thinking, 118).expect("a front");
        shine.let_go(&blocks, ROOM + 2, 400, &lines);
        let let_go_at = shine.phase(&Key::Thinking);

        assert_eq!(let_go_at, motion::phase(held - 1, 400));

        // The screen widened under the same words, which have not ended: there
        // is a front to be held at again, and the light has let go for good.
        shine.let_go(&blocks, 120, 5_000, &lines);

        assert_eq!(
            shine.phase(&Key::Thinking),
            let_go_at,
            "the phase it was let go on, whatever the row widened to"
        );
    }

    #[test]
    fn a_light_the_page_no_longer_draws_is_forgotten() {
        let env = Env::default();
        let mirror = thinking(&"x".repeat(40));
        let mut shine = Shine::default();
        let blocks = [block()];
        let lines = Lines::new(&mirror, &env);

        shine.let_go(&blocks, 120, 0, &lines);
        shine.let_go(&blocks, ROOM + 2, 400, &lines);
        assert_ne!(shine.phase(&Key::Thinking), 0);

        // The block is off the page: its light goes with it, and comes back
        // with the block on the frame's own phase.
        shine.let_go(&[], ROOM + 2, 500, &lines);
        assert_eq!(shine.phase(&Key::Thinking), 0);
    }
}
