//! What a session did, for a person: the fold of its records into one tree.
//! What lh tells the model of what the session works with (a note) is the
//! model's, and is no node.
//!
//! It holds the records on the way to where the conversation stands
//! ([`Rewinds`]): an edit is one more node, and a rewind folds the way to
//! where it went, back or forward. What it left behind is not drawn, and is
//! the timeline's to say ([`Timeline`]).
//!
//! A view holds a window of the log that ends at its head, and pages
//! backwards. The tree begins at the window's first `started` record: what
//! lies before it is the rest of a turn the view has not read yet. So every
//! turn shown is whole, and a node is the same node whatever the window.
use crate::{
    path::Rewinds,
    record::{Done, Edit, EditKind, Entry, Outcome, Record, Seq, Standing, Withheld},
    timeline::Timeline,
};
use lh_core::{
    conversation::{Call, Message},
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
    records: Vec<Arc<Record>>,
    rewinds: Rewinds,
    tree: Tree,
}

/// What the records on the way to where the conversation stands make.
#[derive(Default)]
struct Tree {
    nodes: Vec<Node>,
    /// A `started` record was seen, or the way begins where a turn may.
    whole: bool,
    /// The last node is a turn that has not ended.
    open: bool,
    /// The latest `done` record, and the turn it ended.
    done: Option<(Seq, Id)>,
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
}

impl History {
    /// An empty history of a window that begins at record `first`.
    pub fn new(first: Seq) -> Self {
        Self::of(first, &[])
    }

    pub fn of(first: Seq, records: &[Arc<Record>]) -> Self {
        let mut rewinds = Rewinds::default();

        for (seq, record) in (first..).zip(records) {
            if let Record::Rewind { to } = **record {
                rewinds.push(seq, to);
            }
        }

        let mut history = Self {
            first,
            records: records.to_vec(),
            rewinds,
            tree: Tree::default(),
        };

        history.fold();
        history
    }

    /// Takes the window's next record.
    pub fn push(&mut self, record: &Arc<Record>) {
        let seq = self.next();
        self.records.push(record.clone());

        match **record {
            Record::Rewind { to } => {
                self.rewinds.push(seq, to);
                self.fold();
            }
            _ => self.tree.push(seq, record),
        }
    }

    /// Folds the way to where the conversation stands anew.
    fn fold(&mut self) {
        let mut tree = Tree {
            whole: self.first == 0,
            ..Tree::default()
        };
        let next = self.next();

        for span in self.rewinds.path(next) {
            let from = span.start.max(self.first);

            // A rewind ends a span, and comes only between turns: what
            // begins after one is whole.
            if span.start > self.first && from < span.end {
                tree.whole = true;
            }
            for seq in from..span.end {
                tree.push(seq, &self.records[(seq - self.first) as usize]);
            }
            if span.end < next {
                tree.leave();
            }
        }
        self.tree = tree;
    }

    /// The records of the window.
    pub fn records(&self) -> &[Arc<Record>] {
        &self.records
    }

    pub fn first(&self) -> Seq {
        self.first
    }

    /// The number of the record `push` takes next.
    pub fn next(&self) -> Seq {
        self.first + self.records.len() as Seq
    }

    pub fn nodes(&self) -> &[Node] {
        &self.tree.nodes
    }

    /// The latest `done` record on the way, and the id of the turn it ended.
    pub fn last_done(&self) -> Option<(Seq, Id)> {
        self.tree.done
    }

    /// Where the conversation can stand again.
    pub fn timeline(&self) -> Timeline {
        Timeline::of(self.first, &self.records)
    }

    /// Whether the tree shows everything the window holds. If not, records
    /// before `first` are needed to show the window's first turn.
    pub fn whole(&self) -> bool {
        self.tree.whole
    }

    /// The call `id` that has no result yet, to read.
    pub fn waiting(&self, id: &str) -> Option<&Called> {
        (self.tree.nodes.iter().rev())
            .filter(|node| matches!(node.kind, Kind::Turn(_)))
            .take(2)
            .flat_map(|turn| turn.children.iter().rev())
            .filter(|node| matches!(node.kind, Kind::Work))
            .flat_map(|work| work.children.iter().rev())
            .filter_map(|node| match &node.kind {
                Kind::Call(called) => Some(called),
                _ => None,
            })
            .find(|called| called.result.is_none() && called.call().id == id)
    }
}

impl Tree {
    /// Takes the next record of the way. One the tree has no node for, or
    /// whose turn began before the window, changes nothing.
    fn push(&mut self, seq: Seq, record: &Arc<Record>) {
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
                    self.done = Some((seq, last.id));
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

    /// The conversation left the way here. A turn it left stops here, and one
    /// nothing was said or done in is none.
    fn leave(&mut self) {
        self.flush_unreplied();
        self.last_attempt = None;
        self.last_withheld = None;
        self.thought_ms = None;

        if let Some((turn, children)) = self.turn() {
            turn.end = End::Cut;

            if children.is_empty() {
                self.nodes.pop();
            }
        }
        self.open = false;
    }

    /// The call `id` that has no result yet. It is the open turn's, or that
    /// of the turn before it: the conversation went back to before a call,
    /// and a new turn runs it.
    fn called(&mut self, id: &str) -> Option<&mut Called> {
        let calls = (self.nodes.iter_mut().rev())
            .filter(|node| matches!(node.kind, Kind::Turn(_)))
            .take(2)
            .flat_map(|turn| turn.children.iter_mut().rev())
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
