//! What a session did, for a person: the fold of its records into one tree.
//! What lh tells the model of what the session works with (a note) is the
//! model's, and is no node.
//!
//! No record removes anything from it. An edit or a rewind changes what the
//! model is sent; here each is one more node, and what it left behind stays
//! where it was (an edit) or folds under it (a rewind).
//!
//! A view holds a window of the log that ends at its head, and pages
//! backwards. The tree begins at the window's first `started` record: what
//! lies before it is the rest of a turn the view has not read yet. So every
//! turn shown is whole, and a node is the same node whatever the window.
use crate::record::{Done, Edit, EditKind, Entry, Outcome, Record, Seq};
use lh_core::{
    conversation::{Call, Message, Prompt, Role},
    error::Error,
    record::{Attempt, Failure, PolicyRecord, Purpose},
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
    Rewind,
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
    /// The context went back to what it was after record `to`. Its children
    /// are what was said and done after that, which the model no longer sees.
    Rewind {
        to: Seq,
    },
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

held!(
    /// A `message` record's message.
    Said, Message, Record::Message { message, .. } => message
);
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

#[derive(Clone)]
pub struct Turn {
    pub number: u64,
    pub started_ms: u64,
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
    /// A rewind took the rest: the turn's end is under that rewind.
    Cut,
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
        &self.said.tool_calls[self.index]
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

    /// The summary a compaction wrote.
    pub fn summary(&self) -> Option<&str> {
        self.record.entries.iter().find_map(|entry| match entry {
            Entry::New(message) if message.prompt == Some(Prompt::Checkpoint) => {
                message.content.as_deref()
            }
            _ => None,
        })
    }

    /// How many messages the new context kept as they were.
    pub fn kept(&self) -> usize {
        let kept = |entry: &&Entry| matches!(entry, Entry::Keep(_));
        self.record.entries.iter().filter(kept).count()
    }
}

pub struct History {
    first: Seq,
    next: Seq,
    nodes: Vec<Node>,
    /// A `started` record was seen, or the window begins the log.
    whole: bool,
    /// The last node is a turn that has not ended.
    open: bool,
    /// The last completion this window could attach to its turn.
    last_done: Option<(Seq, Id)>,
    /// Tokens of the context as the last request measured it.
    measured: Option<u64>,
    /// An edit no request has measured yet.
    unmeasured: Option<Id>,
    last_attempt: Option<(Id, u32, Purpose)>,
    /// Success is not visibly empty until another attempt or Done confirms it.
    unreplied: Option<(Seq, Arc<Record>)>,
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
            last_done: None,
            measured: None,
            unmeasured: None,
            last_attempt: None,
            unreplied: None,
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
        self.last_done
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
            self.unreplied = None;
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
            Record::Message { message, .. } => self.message(seq, record, message),
            Record::Attempt(attempt) => self.attempt(seq, record, attempt),
            Record::Policy(policy) => {
                let decision = Ruled::of(record);

                if let Some(called) = self.called(&policy.tool_call_id) {
                    called.decision = decision;
                }
            }
            Record::Edit(_) => {
                self.flush_unreplied();
                self.edit(seq, record);
            }
            Record::Rewind { to } => {
                self.flush_unreplied();
                self.rewind(seq, *to);
            }
            Record::Done(done) => {
                self.flush_unreplied();
                self.last_attempt = None;

                if let Some((turn, children)) = self.turn() {
                    if done.outcome == Outcome::Failed
                        && let Some(failure) = &done.failure
                    {
                        drop_terminal_failure(children, failure);
                    }

                    turn.end = End::Done(done.clone());
                    self.last_done = self.nodes.last().map(|node| (seq, node.id));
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
        let Some(said) = Said::of(record) else {
            return;
        };
        let id = |part| Id { seq, part };
        let leaf = |part, kind| Node {
            id: id(part),
            kind,
            children: Vec::new(),
        };
        let some = |text: &Option<String>| text.as_ref().is_some_and(|text| !text.is_empty());

        match message.role {
            Role::User => {
                self.flush_unreplied();

                // Nobody sent a note: it tells the model what the session
                // works with, which the person set and needs no telling of.
                if message.prompt == Some(Prompt::Note) {
                    return;
                }

                if let Some((_, children)) = self.turn() {
                    children.push(leaf(Part::User, Kind::User(said)));
                }
            }

            Role::Assistant => {
                let visible = some(&message.reasoning)
                    || some(&message.content)
                    || !message.tool_calls.is_empty();

                if visible {
                    self.unreplied = None;
                }

                if some(&message.reasoning)
                    && let Some(work) = self.work(id(Part::Thought))
                {
                    work.push(leaf(Part::Thought, Kind::Thought(said.clone())));
                }

                if some(&message.content)
                    && let Some((_, children)) = self.turn()
                {
                    children.push(leaf(Part::Text, Kind::Text(said.clone())));
                }

                for index in 0..message.tool_calls.len() {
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

            Role::Tool => {
                let call = message.tool_call_id.as_deref().unwrap_or_default();

                if let Some(called) = self.called(call) {
                    called.result = Some(said);
                }
            }

            Role::System => {}
        }
    }

    fn attempt(&mut self, seq: Seq, record: &Arc<Record>, attempt: &Attempt) {
        let summary = attempt.purpose == Purpose::Summary;

        if let Some((turn, _)) = self.turn() {
            turn.usage.count(attempt);
            if attempt.purpose == Purpose::Reply && turn.first_output_ms.is_none() {
                turn.first_output_ms = attempt.output_ms.map(|[first, _]| first);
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

        match self.turn() {
            Some((_, children)) => children.push(node),
            None => self.nodes.push(node),
        }
        self.unmeasured = Some(id);
    }

    fn rewind(&mut self, seq: Seq, to: Seq) {
        let left = split(&mut self.nodes, to);

        self.nodes.push(Node {
            id: Id {
                seq,
                part: Part::Rewind,
            },
            kind: Kind::Rewind { to },
            children: left,
        });
        self.measured = None;
        self.unmeasured = None;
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
        // A rewind's children were made before it; any other node's after.
        if node.id.seq > id.seq || matches!(node.kind, Kind::Rewind { .. }) {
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

/// Takes out of `nodes` everything made after record `to`. A node that
/// straddles it stays with its earlier children, and a node like it leaves
/// with the later ones.
fn split(nodes: &mut Vec<Node>, to: Seq) -> Vec<Node> {
    let mut left = Vec::new();

    for mut node in std::mem::take(nodes) {
        if node.id.seq > to {
            left.push(node);
            continue;
        }

        let later = split(&mut node.children, to);

        if let Some(first) = later.first() {
            let rest = match &mut node.kind {
                Kind::Turn(turn) => {
                    let rest = turn.clone();
                    turn.end = End::Cut;
                    Kind::Turn(rest)
                }
                Kind::Work => Kind::Work,
                // Only a turn and a work have children a rewind can part:
                // a rewind's own are all before it.
                _ => unreachable!("a leaf has no children"),
            };

            let id = match rest {
                Kind::Work => begun_by(first.id),
                _ => Id {
                    seq: first.id.seq,
                    part: node.id.part,
                },
            };

            left.push(Node {
                id,
                kind: rest,
                children: later,
            });
        }
        nodes.push(node);
    }

    left
}
