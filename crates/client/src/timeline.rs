//! Where a conversation can stand again: the tree its records make.
//!
//! Every record that changes the context leaves a state, which hangs under
//! the state it came from; a rewind moves between states and makes none. The
//! timeline is that tree as a list. The conversation, and what it would go
//! on with, reads straight down; a way it left stands one step in, right
//! after what it left from.
use crate::record::{Record, Seq};
use lh_core::conversation::{Call, Message, ToolResult};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

/// One place the conversation can stand at again.
pub struct Point {
    /// The record whose context going there restores.
    pub to: Seq,
    pub what: What,
    /// How far in it stands: the row it stands under is the nearest one
    /// before it that stands less far in.
    pub depth: usize,
    /// The conversation is in this state: going there moves nothing.
    pub here: bool,
}

/// What a point is: what going there does.
pub enum What {
    /// Before a prompt: its words are the person's to send again.
    Prompt(String),
    /// Before a call: it runs when the turn goes on.
    Call {
        call: Box<Call>,
        /// What it left, where it ran.
        result: Option<Box<ToolResult>>,
    },
    /// Where the conversation stands or a way it left ended.
    End,
}

impl Point {
    /// What the person wrote, where a prompt stands here.
    pub fn prompt(&self) -> Option<&str> {
        match &self.what {
            What::Prompt(text) => Some(text),
            _ => None,
        }
    }
}

/// A state, by the number of the record after the one that made it. `None`
/// is one from before the window.
type State = Option<Seq>;

/// The points of a log, or of a window of it.
pub struct Timeline {
    points: Vec<Point>,
    now: Option<usize>,
    earlier: bool,
}

/// The states a window of the log holds.
struct States<'a> {
    first: Seq,
    records: &'a [Arc<Record>],
    /// The state after each record.
    after: Vec<State>,
    /// The records that made a state, by the state they came from.
    children: BTreeMap<State, Vec<Seq>>,
    /// The last record that left the conversation in each state: its end
    /// holds the end of the turn too.
    last: BTreeMap<State, Seq>,
    head: State,
}

impl<'a> States<'a> {
    fn of(first: Seq, records: &'a [Arc<Record>]) -> Self {
        let mut states = Self {
            first,
            records,
            after: Vec::with_capacity(records.len()),
            children: BTreeMap::new(),
            last: BTreeMap::new(),
            head: Some(first),
        };

        for (seq, record) in (first..).zip(records) {
            match &**record {
                Record::Message { .. } | Record::Edit(_) => {
                    states.children.entry(states.head).or_default().push(seq);
                    states.head = Some(seq + 1);
                }
                Record::Rewind { to } => {
                    states.head = match to.checked_sub(first) {
                        Some(at) => states.after.get(at as usize).copied().flatten(),
                        None => (to + 1 == first).then_some(first),
                    };
                }
                _ => {}
            }
            if !matches!(**record, Record::Rewind { .. }) {
                states.last.insert(states.head, seq);
            }
            states.after.push(states.head);
        }
        states
    }

    fn message(&self, seq: Seq) -> Option<&'a Message> {
        match &**self.records.get((seq - self.first) as usize)? {
            Record::Message { message, .. } => Some(message),
            _ => None,
        }
    }

    /// The state record `seq` was written in.
    fn before(&self, seq: Seq) -> State {
        match seq.checked_sub(self.first + 1) {
            Some(at) => self.after[at as usize],
            None => Some(self.first),
        }
    }

    /// The records that made the states on the way to the head.
    fn way(&self) -> BTreeSet<Seq> {
        let mut way = BTreeSet::new();
        let mut state = self.head;

        while let Some(made) = state.filter(|state| *state > self.first) {
            way.insert(made - 1);
            state = self.before(made - 1);
        }
        way
    }
}

/// A record still to be listed, with what the rows above it say of it.
struct Next<'a> {
    seq: Seq,
    /// How far in the way it is on stands.
    depth: usize,
    /// The calls of the reply it answers that have no result yet, and the
    /// row of the first of them.
    calls: Option<(&'a [Call], usize)>,
}

/// Puts the records `made` in one state on `left`, the next to list last.
/// The way goes on straight down where the conversation went, or would go;
/// every other one stands one step in, before that.
fn follow<'a>(
    made: &[Seq],
    depth: usize,
    calls: Option<(&'a [Call], usize)>,
    way: &BTreeSet<Seq>,
    went: Option<Seq>,
    left: &mut Vec<Next<'a>>,
) {
    let straight = (made.iter().position(|seq| way.contains(seq)))
        .or_else(|| made.iter().position(|seq| went == seq.checked_sub(1)))
        .unwrap_or(made.len().saturating_sub(1));

    if let Some(seq) = made.get(straight).copied() {
        left.push(Next { seq, depth, calls });
    }
    for (at, seq) in made.iter().copied().enumerate().rev() {
        if at != straight {
            left.push(Next {
                seq,
                depth: depth + 1,
                calls,
            });
        }
    }
}

impl Timeline {
    pub fn of(first: Seq, records: &[Arc<Record>]) -> Self {
        let states = States::of(first, records);
        let way = states.way();
        // Of several prompts sent from one state, the one last gone back to
        // is the one the conversation stands before.
        let went = match records.last().map(|record| &**record) {
            Some(Record::Rewind { to }) => Some(*to),
            _ => None,
        };

        let mut points: Vec<Point> = Vec::new();
        let mut left: Vec<Next<'_>> = Vec::new();

        // The end of `state`, where nothing else stands for it: `depth` in.
        let end = |state: State, points: &mut Vec<Point>, depth| {
            let made = states.children.get(&state);
            let prompt = |seq: &Seq| matches!(states.message(*seq), Some(Message::User(_)));
            let stands = states.head == state || made.is_none();

            if stands
                && !made.is_some_and(|made| made.iter().any(prompt))
                && let Some(to) = states.last.get(&state)
            {
                points.push(Point {
                    to: *to,
                    what: What::End,
                    depth,
                    here: states.head == state,
                });
            }
        };

        // A log that begins here begins in one state, and a window of one
        // may hold ways from states before it as well.
        let mut roots = Vec::new();
        for state in [None, Some(first)] {
            roots.extend(states.children.get(&state).into_iter().flatten().copied());
        }
        roots.sort_unstable();
        if !roots.is_empty() {
            end(Some(first), &mut points, 0);
        }
        follow(&roots, 0, None, &way, went, &mut left);

        while let Some(Next { seq, depth, calls }) = left.pop() {
            let state = Some(seq + 1);
            let mut going = None;

            match states.message(seq) {
                Some(Message::User(prompt)) => points.push(Point {
                    to: seq.saturating_sub(1),
                    what: What::Prompt(prompt.written().to_owned()),
                    depth,
                    here: states.head == states.before(seq),
                }),
                Some(Message::Tool(tool)) => {
                    if let Some(([call, rest @ ..], row)) = calls
                        && call.id == tool.tool_call_id
                    {
                        // A call run again leaves another result: the one the
                        // conversation has is the one to show.
                        if let What::Call { result, .. } = &mut points[row].what
                            && (result.is_none() || way.contains(&seq))
                        {
                            *result = Some(Box::new(tool.result.clone()));
                        }
                        going = Some(rest);
                    }
                }
                Some(message) => going = Some(message.tool_calls()),
                None => {}
            }

            let calls = going.and_then(|calls| {
                points.push(Point {
                    to: seq,
                    what: What::Call {
                        call: Box::new(calls.first()?.clone()),
                        result: None,
                    },
                    depth: depth + 1,
                    here: states.head == state,
                });
                Some((calls, points.len() - 1))
            });

            if calls.is_none() {
                end(state, &mut points, depth);
            }
            if let Some(made) = states.children.get(&state) {
                follow(made, depth, calls, &way, went, &mut left);
            }
        }

        let here = |point: &Point| point.here;
        let now = (points.iter())
            .position(|point| point.here && Some(point.to) == went)
            .or_else(|| points.iter().rposition(here));

        Self {
            points,
            now,
            earlier: states.head.is_none(),
        }
    }

    /// Every point, in the order they are listed.
    pub fn points(&self) -> &[Point] {
        &self.points
    }

    /// The point the conversation stands at. There is one, unless it stands
    /// before the window or nothing was said yet.
    pub fn now(&self) -> Option<usize> {
        self.now
    }

    /// Whether the conversation stands before the window's first record.
    pub fn earlier(&self) -> bool {
        self.earlier
    }

    /// The point going to record `to` stands at.
    pub fn point(&self, to: Seq) -> Option<&Point> {
        let at = || self.points.iter().filter(|point| point.to == to);

        at().find(|point| point.prompt().is_some())
            .or_else(|| at().next())
    }

    /// The row the one at `at` stands under.
    pub fn parent(&self, at: usize) -> Option<usize> {
        let depth = self.points.get(at)?.depth;

        self.points[..at]
            .iter()
            .rposition(|point| point.depth < depth)
    }
}
