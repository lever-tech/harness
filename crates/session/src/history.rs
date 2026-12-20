//! What a session did, for a person: the fold of its records into one tree.
//! What lh tells the model of what the session works with (a note) is the
//! model's, and is no node.
//!
//! No record removes anything from it but a rewind: an edit is one more node,
//! and a rewind takes the conversation back to what it was, so what it left
//! behind is no longer drawn. Where it went is the timeline's to say
//! ([`Timeline`]).
//!
//! A view holds a window of the log that ends at its head, and pages
//! backwards. The tree begins at the window's first `started` record: what
//! lies before it is the rest of a turn the view has not read yet. So every
//! turn shown is whole, and a node is the same node whatever the window.
use crate::record::{Done, Edit, EditKind, Entry, Outcome, Record, Seq, Standing, Withheld};
use lh_core::{
    conversation::{Call, Message, ToolResult, User},
    error::Error,
    record::{Attempt, Failure, PolicyRecord, Purpose},
    time::{Stretch, Wall},
    usage::UsageTotal,
};
use std::{ops::Deref, sync::Arc};

/// A node's name: the record that made it and which part of the record it
/// is. It never changes, so what a view remembers of a node (folded, seen,
/// selected) outlives paging, replay and a rewind that moves the node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Id {
    pub seq: Seq,
    pub part: Part,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Part {
    Turn,
    User,
    /// What it begins with: 0 for a thought or a failure, one more than
    /// its place for a call. One reply can begin two, around its text.
    Work(u32),
    Thought,
    Text,
    /// The call's place among its message's calls.
    Call(u32),
    Failure,
    Edit,
    Withheld,
}

pub struct Node {
    pub id: Id,
    pub kind: Kind,
    pub children: Vec<Node>,
}

pub enum Kind {
    /// One turn. Its children are what was said and done in it, in order.
    Turn(Box<Turn>),
    /// A prompt, when the model got it.
    User(Said),
    /// What the model did between two things it said: its children are the
    /// thoughts, the calls and the failed requests, however many replies
    /// they came in.
    Work,
    /// The reasoning of one reply, as far as its provider shows it.
    Thought(Said),
    /// The text of one reply.
    Text(Said),
    Call(Called),
    /// An attempt without a visible reply, usually failed. A successful
    /// exchange with no following visible reply has `error: None`.
    Failure(Tried),
    /// The context was made anew. What it left out stays above.
    Edit(Edited),
    /// A provider refused the request that carried files: no request carries
    /// them again, unless the retry that left them out was refused as well.
    Withheld(Refused),
}

/// A record held where it lies, read as the one thing it is known to carry.
macro_rules! held {
    ($(#[$doc:meta])* $name:ident, $target:ty, $pattern:pat => $value:expr) => {
        $(#[$doc])*
        #[derive(Clone)]
        pub struct $name(Arc<Record>);

        impl $name {
            fn get(record: &Record) -> Option<&$target> {
                match record {
                    $pattern => Some($value),
                    _ => None,
                }
            }

            fn of(record: &Arc<Record>) -> Option<Self> {
                Self::get(record).map(|_| Self(record.clone()))
            }
        }

        impl Deref for $name {
            type Target = $target;

            fn deref(&self) -> &$target {
                Self::get(&self.0).expect("checked when it was made")
            }
        }
    };
}

/// A `message` record's message, and how long the thought it carries took
/// where the attempt that wrote it measured one.
#[derive(Clone)]
pub struct Said {
    record: Arc<Record>,
    thought_ms: Option<u64>,
}

impl Said {
    fn get(record: &Record) -> Option<&Message> {
        match record {
            Record::Message { message, .. } => Some(message),
            _ => None,
        }
    }

    fn of(record: &Arc<Record>) -> Option<Self> {
        Self::get(record).map(|_| Self {
            record: record.clone(),
            thought_ms: None,
        })
    }

    /// The same message, recording how long its reasoning took.
    fn thinking(mut self, ms: u64) -> Self {
        self.thought_ms = Some(ms);
        self
    }

    /// How long the reasoning of this message took, where an attempt measured
    /// it: from its first output to the first answer, or to its end where it
    /// never answered.
    pub fn thought_ms(&self) -> Option<u64> {
        self.thought_ms
    }
}

impl Deref for Said {
    type Target = Message;

    fn deref(&self) -> &Message {
        Self::get(&self.record).expect("checked when it was made")
    }
}
/// An attempt with no visible reply, plus whether a later attempt of the
/// same model call actually followed it (a scheduled retry alone is not enough).
#[derive(Clone)]
pub struct Tried {
    record: Arc<Record>,
    pub retried: bool,
}

impl Tried {
    /// Holds the original exchange without copying its accounting or diagnostics.
    fn of(record: &Arc<Record>) -> Option<Self> {
        matches!(record.as_ref(), Record::Attempt(_)).then(|| Self {
            record: record.clone(),
            retried: false,
        })
    }
}

impl Deref for Tried {
    type Target = Attempt;

    fn deref(&self) -> &Attempt {
        match self.record.as_ref() {
            Record::Attempt(attempt) => attempt,
            _ => unreachable!("checked when it was made"),
        }
    }
}
held!(
    /// A `policy` record.
    Ruled, PolicyRecord, Record::Policy(policy) => policy
);
held!(
    /// An `edit` record.
    Changed, Edit, Record::Edit(edit) => edit
);
/// A `withheld` record: the files, what the provider said of the request
/// that carried them, and what the attempt that answered the retry proved.
pub struct Refused {
    record: Arc<Record>,
    /// How the attempt that answered the retry stands: nothing until one
    /// comes.
    pub standing: Standing,
}

impl Refused {
    fn of(record: &Arc<Record>) -> Option<Self> {
        matches!(record.as_ref(), Record::Withheld(_)).then(|| Self {
            record: record.clone(),
            standing: Standing::Out,
        })
    }
}

impl Deref for Refused {
    type Target = Withheld;

    fn deref(&self) -> &Withheld {
        match self.record.as_ref() {
            Record::Withheld(withheld) => withheld,
            _ => unreachable!("checked when it was made"),
        }
    }
}

#[derive(Clone)]
pub struct Turn {
    pub number: u64,
    pub started_ms: Wall,
    /// What its requests counted so far.
    pub usage: UsageTotal,
    /// First output from the first reply attempt with an observed stream.
    pub first_output_ms: Option<u64>,
    pub end: End,
}

#[derive(Clone)]
pub enum End {
    /// It runs, or its owner died in it and has not been back.
    Open,
    Done(Done),
    /// A rewind took the rest: the turn was not over before the point the
    /// conversation went back to, so its end is not what the conversation shows.
    Cut,
}

/// The record whose context a state is: what says how far along the
/// conversation it stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Origin {
    /// Before the window's first record: what this window cannot say. A
    /// window that begins mid-log holds no record that set the context it
    /// begins in.
    Earlier,
    /// Before every record: the beginning of the log.
    Start,
    /// The record that changed the context last.
    At(Seq),
}

impl Origin {
    /// Whether the window places this state at all.
    fn known(self) -> bool {
        !matches!(self, Self::Earlier)
    }

    /// Whether this state stands after `other` on the way the conversation
    /// went. One the window cannot place stands after nothing and before
    /// nothing: it is what the window begins in.
    fn after(self, other: Self) -> bool {
        match (self, other) {
            (Self::Earlier, _) => false,
            (_, Self::Earlier) => true,
            (Self::Start, _) => false,
            (_, Self::Start) => true,
            (Self::At(one), Self::At(other)) => one > other,
        }
    }

    /// Whether this state stands before `other`.
    fn before(self, other: Self) -> bool {
        other.after(self)
    }
}

/// One state of the conversation a person can stand at again: before a
/// prompt, before a call a reply made, or where a branch a rewind left ended.
pub struct Point {
    /// The record whose context going there restores.
    pub to: Seq,
    /// What stands there.
    pub what: What,
    /// The point it hangs under: the state a prompt was sent from, the
    /// prompt a call answers, or the prompt whose branch ends here.
    pub parent: Option<usize>,
    /// How far beneath its root it stands, in a tree of them.
    pub depth: usize,
    /// The state it stands at: prompts sent from one state share it, and a
    /// state no point stands at is between two of them.
    origin: Origin,
}

impl Point {
    /// What the person wrote, where a prompt stands here.
    pub fn prompt(&self) -> Option<&str> {
        match &self.what {
            What::Prompt(text) => Some(text),
            _ => None,
        }
    }

    /// The call this point stands before and what it left, where it stands
    /// before one.
    pub fn call(&self) -> Option<&Callpoint> {
        match &self.what {
            What::Call(called) => Some(called),
            _ => None,
        }
    }
}

/// What a point is: what going there does.
pub enum What {
    /// What the person wrote. Going there puts it back in the draft.
    Prompt(String),
    /// The end of a branch a rewind left.
    End,
    /// Before a call a reply made: going there runs it, and the ones after it,
    /// again. A state that ends with calls whose results are still to come is
    /// what a request cannot send, and the turn goes on with them.
    Call(Box<Callpoint>),
}

/// The call a point stands before, and what running it left.
pub struct Callpoint {
    /// The call as the model made it.
    pub call: Call,
    /// What its result says, where the log has one: a point the log ends at
    /// may have none.
    pub result: Option<ToolResult>,
}

/// The points the conversation can be taken back to, as the tree they make: a
/// prompt hangs under the state it was sent from, the calls of a reply under
/// the prompt that made it, and the end of a branch a rewind left under the
/// last of them.
///
/// Every branch opens from a state on the path the conversation is on: the
/// points of it are the ones that path reaches. A window of the log that
/// begins mid-conversation holds no record of the state it begins in, so the
/// points of it are placed no further back than the window can say.
pub struct Timeline {
    points: Vec<Point>,
    /// The points on the way to the one the conversation stands at, root
    /// first: the last of them is that one.
    path: Vec<usize>,
    /// The state the conversation is in now.
    origin: Origin,
    /// The state each record that changed it left, by its number: a message
    /// or an edit is its own, and a rewind is the one it went back to.
    origins: Vec<(Seq, Origin)>,
    /// The window begins the log: nothing changed the context before it.
    begins: bool,
    /// The reply the conversation is going through, where it is in one.
    batch: Option<Batch>,
}

/// A reply the conversation is going through: its calls, and the point that
/// stands before the next of them.
struct Batch {
    calls: Vec<Call>,
    /// How many of them left a result.
    answered: usize,
    /// The point standing before the call after those: the end of the branch,
    /// until a result makes it a point of its own.
    point: usize,
    /// The prompt the calls answer: each of them hangs under it.
    parent: Option<usize>,
}

impl Timeline {
    /// The points of a window of the log that begins at record `first`.
    fn new(first: Seq) -> Self {
        let begins = first == 0;

        Self {
            points: Vec::new(),
            path: Vec::new(),
            origin: match begins {
                true => Origin::Start,
                false => Origin::Earlier,
            },
            origins: Vec::new(),
            begins,
            batch: None,
        }
    }

    /// Every point, in the order the log made them: one before whatever
    /// hangs under it.
    pub fn points(&self) -> &[Point] {
        &self.points
    }

    /// The point the conversation is on: the deepest of the path `here`
    /// holds for, so that what is marked is what going there would change
    /// nothing. A state no point stands at, or one the window cannot place,
    /// marks none.
    pub fn current(&self) -> Option<usize> {
        (self.path.iter().copied().rev()).find(|index| self.here(*index))
    }

    /// The point at the end of the way to where the conversation stands: the
    /// last state it passed through. It is the point before a state no point
    /// stands at, and the one the conversation is on where that state is some
    /// point's.
    pub fn tip(&self) -> Option<usize> {
        self.path.last().copied()
    }

    /// Whether the conversation is at the state `index` stands at now: going
    /// there would change nothing, and where a prompt was sent from, two
    /// points share it. A state the window cannot place is no state's own.
    pub fn here(&self, index: usize) -> bool {
        let Some(point) = self.points.get(index) else {
            return false;
        };

        point.origin.known() && self.origin.known() && point.origin == self.origin
    }

    /// Whether the conversation stands before the window's first record, so
    /// that no point of the timeline says where it is.
    pub fn earlier(&self) -> bool {
        !self.origin.known()
    }

    /// Whether the window says what state `index` stands at. One it cannot
    /// place is no state to go back to: the records it holds do not say what
    /// going there would leave.
    pub fn placed(&self, index: usize) -> bool {
        self.points
            .get(index)
            .is_some_and(|point| point.origin.known())
    }

    /// A prompt the model got: a point before it, hung where it was sent
    /// from. One sent where a branch ended goes on with that branch: what
    /// stood there as the end of it is no end any more, and the prompt takes
    /// its row.
    fn asked(&mut self, seq: Seq, prompt: &User) {
        let origin = self.origin;
        let written = prompt.written().to_owned();
        let to = seq.saturating_sub(1);

        // The branch goes on where it ended: the end it stood at is no end
        // any more, and what goes on with it stands where that end stood.
        let continues = (self.path.last().copied()).filter(|&end| {
            let end = &self.points[end];

            matches!(end.what, What::End)
                && end.origin.known()
                && origin.known()
                && !origin.before(end.origin)
        });

        self.batch = None;

        match continues {
            Some(end) => {
                let point = &mut self.points[end];

                point.to = to;
                point.what = What::Prompt(written);
                point.origin = origin;
            }
            None => {
                let parent = self.under(origin);

                self.points.push(Point {
                    to,
                    what: What::Prompt(written),
                    parent,
                    depth: self.depth(parent),
                    origin,
                });
                self.path.push(self.points.len() - 1);
            }
        }

        self.changed(seq);
    }

    /// A message that is not a prompt: what a reply said, or what one of its
    /// calls left. The states before the calls a reply made are points of
    /// their own, hung under the prompt the reply answers.
    fn said(&mut self, seq: Seq, message: &Message) {
        if let Message::Tool(tool) = message {
            return self.answered(seq, &tool.tool_call_id, &tool.result);
        }

        self.changed(seq);
        self.batch = None;

        let (Some(first), Some(tip)) = (message.tool_calls().first(), self.path.last().copied())
        else {
            return;
        };

        self.batch = Some(Batch {
            calls: message.tool_calls().to_vec(),
            answered: 0,
            point: tip,
            parent: self.prompt_of(tip),
        });
        self.before_call(tip, first);
    }

    /// The point at `index` stands before `call`: it says what the call asks
    /// for, and hangs where every call of the reply does.
    fn before_call(&mut self, index: usize, call: &Call) {
        let parent = (self.batch.as_ref()).and_then(|batch| batch.parent);
        let depth = self.depth(parent);
        let point = &mut self.points[index];

        point.what = What::Call(Box::new(Callpoint {
            call: call.clone(),
            result: None,
        }));
        point.parent = parent;
        point.depth = depth;

        if let Some(batch) = &mut self.batch {
            batch.point = index;
        }
    }

    /// The prompt a state answers: the deepest one on the way to `index`,
    /// which the calls of a reply hang under.
    fn prompt_of(&self, index: usize) -> Option<usize> {
        (self.chain(index).into_iter().rev())
            .find(|at| matches!(self.points[*at].what, What::Prompt(_)))
    }

    /// The call `id` left `result`: the point before it says how it went, and
    /// the state it left is the point before the call after it, where one is
    /// still to come.
    fn answered(&mut self, seq: Seq, id: &str, result: &ToolResult) {
        let answered = self.batch.as_mut().filter(|batch| {
            batch
                .calls
                .get(batch.answered)
                .is_some_and(|call| call.id == id)
        });

        let Some(batch) = answered else {
            // A window that began inside the batch holds no reply to say what
            // the call was: the state is the end of the branch.
            return self.changed(seq);
        };

        let (at, next) = {
            batch.answered += 1;

            (batch.point, batch.calls.get(batch.answered).cloned())
        };

        if let What::Call(called) = &mut self.points[at].what {
            called.result = Some(result.clone());
        }

        self.changed(seq);

        match next {
            Some(call) => {
                let tip = self.path.last().copied().expect("the end moved on");

                self.before_call(tip, &call);
            }
            None => self.batch = None,
        }
    }

    /// The context grew by a message that is no prompt, or by an edit: no
    /// prompt stands at it, and the end of the branch the conversation is on
    /// is the state it left. That row moves on with the conversation, and is
    /// a new one under the prompt it left where there is none.
    fn changed(&mut self, seq: Seq) {
        self.origin = Origin::At(seq);
        self.origins.push((seq, self.origin));

        let Some(end) = self.path.last().copied() else {
            return;
        };

        // The row that stands at the end of the branch moves on with the
        // conversation; where a prompt or a call was the last thing on the
        // path, the end it left is a row of its own.
        if matches!(self.points[end].what, What::End) {
            let tip = &mut self.points[end];

            tip.to = seq;
            tip.origin = self.origin;
            return;
        }

        let (parent, depth) = (Some(end), self.points[end].depth + 1);

        self.points.push(Point {
            to: seq,
            what: What::End,
            parent,
            depth,
            origin: self.origin,
        });
        self.path.push(self.points.len() - 1);
    }

    /// The context went back to what it was at record `to`: where the
    /// conversation leaves is a point, unless one stands there already, and
    /// the path is the one to where it went.
    fn rewound(&mut self, seq: Seq, to: Seq) {
        let origin = self.origin_at(to);
        let left = self.origin;

        self.batch = None;

        // A state that is some point's already needs no point of its own:
        // going back to it is going back to that one. One the window cannot
        // place is no row either: where it hangs would be a guess.
        if left.known() && !self.stands(left) {
            let parent = self.under(left);

            self.points.push(Point {
                to: seq.saturating_sub(1),
                what: What::End,
                parent,
                depth: self.depth(parent),
                origin: left,
            });
        }

        self.origin = origin;
        self.origins.push((seq, origin));

        // The row the conversation went to is the one that names `to`, and
        // failing that the one that stands at the state `to` carries: a
        // record that changed nothing names the point before it too.
        let landed = self
            .points
            .iter()
            .position(|point| point.to == to)
            .or_else(|| {
                self.points
                    .iter()
                    .position(|point| origin.known() && point.origin == origin)
            });

        match landed {
            Some(index) => self.path = self.chain(index),
            // No row stands where the rewind went: the path is what stands
            // before it.
            None => {
                while let Some(last) = self.path.last().copied() {
                    if !self.points[last].origin.after(origin) {
                        break;
                    }
                    self.path.pop();
                }
            }
        }
    }

    /// Whether a point stands at `origin`.
    fn stands(&self, origin: Origin) -> bool {
        self.points.iter().any(|point| point.origin == origin)
    }

    /// The point a state hangs under: the deepest on the path whose context
    /// stands before it.
    fn under(&self, origin: Origin) -> Option<usize> {
        let last = self.path.last().copied()?;

        match self.points[last].origin.before(origin) {
            true => Some(last),
            false => self.points[last].parent,
        }
    }

    fn depth(&self, parent: Option<usize>) -> usize {
        parent.map_or(0, |parent| self.points[parent].depth + 1)
    }

    /// The points from the root to `index`, in that order.
    fn chain(&self, index: usize) -> Vec<usize> {
        let mut chain = vec![index];
        let mut at = index;

        while let Some(parent) = self.points[at].parent {
            chain.push(parent);
            at = parent;
        }
        chain.reverse();
        chain
    }

    /// The state record `to` carries.
    fn origin_at(&self, to: Seq) -> Origin {
        let changed = self.origins.partition_point(|(seq, _)| *seq <= to);

        changed
            .checked_sub(1)
            .map_or(self.start(), |at| self.origins[at].1)
    }

    /// The state before the window's first record: the beginning of the log
    /// where the window holds it, and what the window cannot say otherwise.
    fn start(&self) -> Origin {
        match self.begins {
            true => Origin::Start,
            false => Origin::Earlier,
        }
    }
}

pub struct Called {
    said: Said,
    index: usize,
    /// What the policy or the user decided, once anything was.
    pub decision: Option<Ruled>,
    /// The tool message, once the call has one.
    pub result: Option<Said>,
}

impl Called {
    pub fn call(&self) -> &Call {
        &self.said.tool_calls()[self.index]
    }
}

pub struct Edited {
    pub record: Changed,
    /// Tokens the provider counted for the context before and after, when a
    /// request measured each.
    pub before: Option<u64>,
    pub after: Option<u64>,
}

impl Edited {
    pub fn kind(&self) -> EditKind {
        self.record.kind
    }

    /// What a compaction wrote into the context it began: the notes of a
    /// refresh, in order, or the summary of a checkpoint.
    pub fn written(&self) -> Option<String> {
        let refresh = self.record.kind == EditKind::Compaction;
        let mut texts = Vec::new();

        for entry in &self.record.entries {
            let Entry::New(message) = entry else {
                continue;
            };

            match message.as_ref() {
                Message::Checkpoint(text) => texts.push(text.as_str()),
                Message::Note(text) if refresh => texts.push(text.as_str()),
                _ => {}
            }
        }

        (!texts.is_empty()).then(|| texts.join("\n\n"))
    }

    /// How many messages the new context kept as they were.
    pub fn kept(&self) -> usize {
        let kept = |entry: &&Entry| matches!(entry, Entry::Keep(_));
        self.record.entries.iter().filter(kept).count()
    }
}

/// How long a successful reply's reasoning took, where it was timed: from
/// the first output to the first answer, or to the last output where the
/// reply never answered apart from its reasoning.
fn thought_duration(attempt: &Attempt) -> Option<u64> {
    if attempt.error.is_some() || attempt.purpose != Purpose::Reply {
        return None;
    }

    let output = attempt.output_ms?;
    let end = attempt.answer_ms.map_or(output.last(), Stretch::first);

    Some(end.saturating_sub(output.first()))
}

pub struct History {
    first: Seq,
    next: Seq,
    nodes: Vec<Node>,
    /// A `started` record was seen, or the window begins the log.
    whole: bool,
    /// The last node is a turn that has not ended.
    open: bool,
    /// The end of every turn in the fold, in the order their `done` came.
    dones: Vec<(Seq, Id)>,
    /// Tokens of the context as the last request measured it.
    measured: Option<u64>,
    /// An edit no request has measured yet.
    unmeasured: Option<Id>,
    last_attempt: Option<(Id, u32, Purpose)>,
    /// The withholding the next attempt answers, whose row says how it went.
    last_withheld: Option<Id>,
    /// Success is not visibly empty until another attempt or Done confirms it.
    unreplied: Option<(Seq, Arc<Record>)>,
    /// How long the successful attempt still waiting for its message thought:
    /// taken by the message that carries its reasoning.
    thought_ms: Option<u64>,
    /// Where the conversation can be taken back to.
    timeline: Timeline,
}

impl History {
    /// An empty history of a window that begins at record `first`.
    pub fn new(first: Seq) -> Self {
        Self {
            first,
            next: first,
            nodes: Vec::new(),
            whole: first == 0,
            open: false,
            dones: Vec::new(),
            measured: None,
            unmeasured: None,
            last_attempt: None,
            last_withheld: None,
            unreplied: None,
            thought_ms: None,
            timeline: Timeline::new(first),
        }
    }

    pub fn of(first: Seq, records: &[Arc<Record>]) -> Self {
        let mut history = Self::new(first);

        for record in records {
            history.push(record);
        }
        history
    }

    pub fn first(&self) -> Seq {
        self.first
    }

    /// The number of the record `push` takes next.
    pub fn next(&self) -> Seq {
        self.next
    }

    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }

    /// The latest `done` record with a turn in the fold, and that turn's id.
    pub fn last_done(&self) -> Option<(Seq, Id)> {
        self.dones.last().copied()
    }

    /// Where the conversation can be taken back to: every prompt, the point
    /// before every call a reply made, and where each branch a rewind left
    /// ended.
    pub fn timeline(&self) -> &Timeline {
        &self.timeline
    }

    /// Whether the tree shows everything the window holds. If not, records
    /// before `first` are needed to show the window's first turn.
    pub fn whole(&self) -> bool {
        self.whole
    }

    /// Takes the window's next record. One the tree has no node for, or
    /// whose turn began before the window, changes nothing.
    pub fn push(&mut self, record: &Arc<Record>) {
        let seq = self.next;
        self.next += 1;

        if let Record::Started { turn, at_ms } = &**record {
            self.whole = true;
            self.open = true;
            self.last_attempt = None;
            self.last_withheld = None;
            self.unreplied = None;
            self.thought_ms = None;
            self.nodes.push(Node {
                id: Id {
                    seq,
                    part: Part::Turn,
                },
                kind: Kind::Turn(Box::new(Turn {
                    number: *turn,
                    started_ms: *at_ms,
                    usage: UsageTotal::default(),
                    first_output_ms: None,
                    end: End::Open,
                })),
                children: Vec::new(),
            });
            return;
        }
        if !self.whole {
            return;
        }

        match &**record {
            Record::Message { message, .. } => {
                match message.as_ref() {
                    Message::User(prompt) => self.timeline.asked(seq, prompt),
                    _ => self.timeline.said(seq, message),
                }

                self.message(seq, record, message);
            }
            Record::Attempt(attempt) => self.attempt(seq, record, attempt),
            Record::Policy(policy) => {
                let decision = Ruled::of(record);

                if let Some(called) = self.called(&policy.tool_call_id) {
                    called.decision = decision;
                }
            }
            Record::Edit(_) => {
                self.flush_unreplied();
                self.timeline.changed(seq);
                self.edit(seq, record);
            }
            Record::Withheld(_) => {
                let id = Id {
                    seq,
                    part: Part::Withheld,
                };
                let Some(refused) = Refused::of(record) else {
                    return;
                };

                self.timeline.changed(seq);
                let node = Node {
                    id,
                    kind: Kind::Withheld(refused),
                    children: Vec::new(),
                };
                // Inside a turn it is work; one the window holds with no turn
                // open is a row of its own, as an edit is.
                match self.work(id) {
                    Some(work) => work.push(node),
                    None => self.nodes.push(node),
                }
                self.last_withheld = Some(id);
            }
            Record::Rewind { to } => {
                self.flush_unreplied();
                self.rewind(seq, *to);
            }
            Record::Done(done) => {
                // The turn ended before the retry that left the files out was
                // answered: nothing says the provider would have refused it,
                // and the files go again.
                if let Some(id) = self.last_withheld.take()
                    && let Some(node) = find(&mut self.nodes, id)
                    && let Kind::Withheld(refused) = &mut node.kind
                {
                    refused.standing = Standing::Unanswered;
                }

                self.flush_unreplied();
                self.last_attempt = None;
                self.thought_ms = None;

                let ended = match self.turn() {
                    Some((turn, children)) => {
                        if done.outcome == Outcome::Failed
                            && let Some(failure) = &done.failure
                        {
                            drop_terminal_failure(children, failure);
                        }

                        turn.end = End::Done(done.clone());
                        true
                    }
                    None => false,
                };
                if ended && let Some(last) = self.nodes.last() {
                    self.dones.push((seq, last.id));
                }
                self.open = false;
            }
            _ => {}
        }
    }

    /// The open turn and its children.
    fn turn(&mut self) -> Option<(&mut Turn, &mut Vec<Node>)> {
        if !self.open {
            return None;
        }
        match self.nodes.last_mut() {
            Some(Node {
                kind: Kind::Turn(turn),
                children,
                ..
            }) => Some((&mut **turn, children)),
            _ => None,
        }
    }

    /// Where a thought, a call or a failure of the open turn goes: the work
    /// that is its last child, or a new one.
    fn work(&mut self, first: Id) -> Option<&mut Vec<Node>> {
        let (_, children) = self.turn()?;

        let continues = matches!(children.last(), Some(node) if matches!(node.kind, Kind::Work));
        if !continues {
            children.push(Node {
                id: begun_by(first),
                kind: Kind::Work,
                children: Vec::new(),
            });
        }

        children.last_mut().map(|work| &mut work.children)
    }

    fn message(&mut self, seq: Seq, record: &Arc<Record>, message: &Message) {
        let thought_ms = self.thought_ms.take();
        let Some(said) = Said::of(record) else {
            return;
        };
        let id = |part| Id { seq, part };
        let leaf = |part, kind| Node {
            id: id(part),
            kind,
            children: Vec::new(),
        };
        let some = |text: Option<&str>| text.is_some_and(|text| !text.is_empty());

        match message {
            Message::User(_) => {
                self.flush_unreplied();

                if let Some((_, children)) = self.turn() {
                    children.push(leaf(Part::User, Kind::User(said)));
                }
            }

            // Nobody sent a note: it tells the model what the session works
            // with, which the person set and needs no telling of.
            Message::Note(_) => self.flush_unreplied(),

            Message::Assistant(_) | Message::Checkpoint(_) => {
                let visible = some(message.reasoning())
                    || some(message.content())
                    || !message.tool_calls().is_empty();

                if visible {
                    self.unreplied = None;
                }

                if some(message.reasoning())
                    && let Some(work) = self.work(id(Part::Thought))
                {
                    let thought = match thought_ms {
                        Some(ms) => said.clone().thinking(ms),
                        None => said.clone(),
                    };
                    work.push(leaf(Part::Thought, Kind::Thought(thought)));
                }

                if some(message.content())
                    && let Some((_, children)) = self.turn()
                {
                    children.push(leaf(Part::Text, Kind::Text(said.clone())));
                }

                for index in 0..message.tool_calls().len() {
                    let called = Called {
                        said: said.clone(),
                        index,
                        decision: None,
                        result: None,
                    };
                    let part = Part::Call(index as u32);

                    if let Some(work) = self.work(id(part)) {
                        work.push(leaf(part, Kind::Call(called)));
                    }
                }
            }

            Message::Tool(tool) => {
                if let Some(called) = self.called(&tool.tool_call_id) {
                    called.result = Some(said);
                }
            }

            Message::System(_) => {}
        }
    }

    fn attempt(&mut self, seq: Seq, record: &Arc<Record>, attempt: &Attempt) {
        self.thought_ms = thought_duration(attempt);

        // The attempt that answered a withholding is what says whether the
        // files were the cause of the refusal before it.
        if let Some(id) = self.last_withheld.take()
            && let Some(node) = find(&mut self.nodes, id)
            && let Kind::Withheld(refused) = &mut node.kind
        {
            refused.standing = Standing::of(attempt.error.as_deref(), attempt.http_status);
        }

        let summary = attempt.purpose == Purpose::Summary;

        if let Some((turn, _)) = self.turn() {
            turn.usage.count(attempt);
            if attempt.purpose == Purpose::Reply && turn.first_output_ms.is_none() {
                turn.first_output_ms = attempt.output_ms.map(Stretch::first);
            }
        }

        self.flush_unreplied();

        if let Some((id, number, purpose)) = self.last_attempt {
            let same = purpose == attempt.purpose && attempt.attempt > number;

            if same
                && let Some(node) = find(&mut self.nodes, id)
                && let Kind::Failure(tried) = &mut node.kind
            {
                tried.retried = true;
            }
        }

        let id = Id {
            seq,
            part: Part::Failure,
        };
        self.last_attempt = Some((id, attempt.attempt, attempt.purpose));

        if attempt.error.is_some() {
            // A cancelled attempt is already shown by the turn's outcome (or
            // was an intentional steer), never as a separate failure row.
            if attempt.error.as_deref() != Some(Error::CANCELLED) {
                self.unseen_attempt(seq, record);
            }
            return;
        }

        if attempt.purpose == Purpose::Reply {
            self.unreplied = Some((seq, record.clone()));
        }

        // A summary request measures its own input, not the context.
        let Some(usage) = attempt.usage.filter(|_| !summary) else {
            return;
        };
        // A warm's reply is discarded and never enters the context.
        let tokens = match attempt.purpose {
            Purpose::Warm => usage.prompt_tokens,
            Purpose::Reply | Purpose::Summary => usage.prompt_tokens + usage.completion_tokens,
        };
        self.measured = Some(tokens);

        if let Some(id) = self.unmeasured.take()
            && let Some(Kind::Edit(edited)) = find(&mut self.nodes, id).map(|node| &mut node.kind)
        {
            // What the reply added is not what the edit left.
            edited.after = Some(usage.prompt_tokens);
        }
    }

    /// Makes a successful but unreplied exchange visible only when later
    /// records prove that no reply was recorded for it.
    fn flush_unreplied(&mut self) {
        if let Some((seq, record)) = self.unreplied.take() {
            self.unseen_attempt(seq, &record);
        }
    }

    /// Places an exchange with no visible reply in its chronological work group.
    fn unseen_attempt(&mut self, seq: Seq, record: &Arc<Record>) {
        let id = Id {
            seq,
            part: Part::Failure,
        };
        let Some(tried) = Tried::of(record) else {
            return;
        };
        let node = Node {
            id,
            kind: Kind::Failure(tried),
            children: Vec::new(),
        };

        if let Some(work) = self.work(id) {
            work.push(node);
        }
    }

    fn edit(&mut self, seq: Seq, record: &Arc<Record>) {
        let Some(record) = Changed::of(record) else {
            return;
        };
        let id = Id {
            seq,
            part: Part::Edit,
        };
        let node = Node {
            id,
            kind: Kind::Edit(Edited {
                record,
                before: self.measured.take(),
                after: None,
            }),
            children: Vec::new(),
        };

        // A compaction belongs to the work it interrupts, beside the calls
        // and thoughts of that stretch: it is an item of the list, never a
        // list of its own.
        if let Some(work) = self.work(id) {
            work.push(node);
        } else {
            self.nodes.push(node);
        }
        self.unmeasured = Some(id);
    }

    /// The conversation goes back to record `to`: the tree keeps what stands
    /// before it, and the timeline says where the branch that was left ended.
    fn rewind(&mut self, seq: Seq, to: Seq) {
        self.thought_ms = None;
        self.timeline.rewound(seq, to);
        self.cut(to);
        self.last_withheld = None;
        self.measured = None;
        self.unmeasured = None;
        self.open = false;
    }

    /// Takes out of the tree what was made after record `to`.
    fn cut(&mut self, to: Seq) {
        let dones = std::mem::take(&mut self.dones);

        cut(&mut self.nodes, to, &dones);
        self.dones = dones;
        self.dones.retain(|(seq, _)| *seq <= to);
    }

    /// The open turn's call `id` that has no result yet, to read.
    pub fn waiting(&self, id: &str) -> Option<&Called> {
        let turn = self.nodes.last().filter(|_| self.open)?;

        let calls = (turn.children.iter().rev())
            .filter(|node| matches!(node.kind, Kind::Work))
            .flat_map(|work| work.children.iter().rev());

        calls
            .filter_map(|node| match &node.kind {
                Kind::Call(called) => Some(called),
                _ => None,
            })
            .find(|called| called.result.is_none() && called.call().id == id)
    }

    /// The open turn's call `id` that has no result yet.
    fn called(&mut self, id: &str) -> Option<&mut Called> {
        let (_, children) = self.turn()?;

        let calls = (children.iter_mut().rev())
            .filter(|node| matches!(node.kind, Kind::Work))
            .flat_map(|work| work.children.iter_mut().rev());

        for node in calls {
            if let Kind::Call(called) = &mut node.kind
                && called.result.is_none()
                && called.call().id == id
            {
                return Some(called);
            }
        }
        None
    }
}

/// Removes a trailing non-retried failure row that duplicates the turn's terminal
/// failure footer, dropping the enclosing work group if it becomes empty.
fn drop_terminal_failure(children: &mut Vec<Node>, failure: &Failure) {
    let Some(work) = children.last_mut() else {
        return;
    };
    if !matches!(work.kind, Kind::Work) {
        return;
    }

    let redundant = matches!(
        work.children.last(),
        Some(Node {
            kind: Kind::Failure(tried),
            ..
        }) if !tried.retried
            && tried.error.is_some()
            && tried.error == failure.error
            && tried.detail == failure.detail
    );

    if redundant {
        work.children.pop();
        if work.children.is_empty() {
            children.pop();
        }
    }
}

/// The name of the work that begins with the node `first`.
fn begun_by(first: Id) -> Id {
    let place = match first.part {
        Part::Call(index) => index + 1,
        _ => 0,
    };

    Id {
        seq: first.seq,
        part: Part::Work(place),
    }
}

/// The node `id`, looked for from the end, where what is still changing is.
fn find(nodes: &mut [Node], id: Id) -> Option<&mut Node> {
    for node in nodes.iter_mut().rev() {
        if node.id == id {
            return Some(node);
        }
        if node.id.seq > id.seq {
            continue;
        }
        if let Some(found) = find(&mut node.children, id) {
            return Some(found);
        }
        // Nothing before a node made earlier holds what was made later.
        if node.id.seq < id.seq {
            return None;
        }
    }
    None
}

/// Takes out of `nodes` everything made after record `to`. A turn that
/// straddles it keeps what came before, and its end, which came after, is
/// under the rewind that moved the conversation.
fn cut(nodes: &mut Vec<Node>, to: Seq, dones: &[(Seq, Id)]) {
    nodes.retain(|node| node.id.seq <= to);

    for node in nodes.iter_mut() {
        cut(&mut node.children, to, dones);

        let id = node.id;
        let Kind::Turn(turn) = &mut node.kind else {
            continue;
        };
        let ended = dones.iter().any(|(seq, at)| *at == id && *seq <= to);

        if matches!(turn.end, End::Done(_)) && !ended {
            turn.end = End::Cut;
        }
    }
}
