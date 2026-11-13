//! What a log means. [`State`] is the fold of a session's records, and the
//! only place a session's facts are kept: the context a request sends, the
//! prompts that wait, the turn that runs, the calls that are open.
//!
//! `apply` checks a record against everything before it and then takes it.
//! A record it refuses changes nothing, so the same function guards the
//! writer and validates a log read back from disk.
mod addresses;
mod names;

use crate::{
    protocol::Glance,
    record::{Accepted, Done, Edit, Entry, Header, Outcome, Record, Seq, Source, VERSION},
};
use lh_core::{
    argv::Argv,
    conversation::{Call, Message, PROMPT_LIMIT, ToolResult, Transcript, child_named},
    error::{Error, Result},
    input::{PENDING_LIMIT, valid_client},
    record::{Frame, PolicyRecord, Settings, WHY_LIMIT},
    usage::{Usage, UsageTotal},
    value::Ref,
};
use std::{collections::BTreeMap, sync::Arc};

#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use names::Meaning;

/// The recorded execution addresses a worker needs without reading the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Addresses {
    /// Zero-based ordinal among original message calls, never reused by edits.
    pub number: usize,
    /// A recorded output or attachment file; mounts keep the parsed load name.
    pub load: Option<String>,
}

/// One message of a context.
#[derive(Clone, Debug)]
pub struct Slot {
    pub source: Source,
    /// The record that put it into this context: its own, or the edit or
    /// rewind that carried it over.
    pub placed: Seq,
    pub message: Arc<Message>,
}

/// A context the session had, from the record that began it. Within one,
/// messages are only added: an edit or a rewind begins the next.
struct Context {
    from: Seq,
    slots: Vec<Slot>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Turn {
    pub number: u64,
    pub started_ms: u64,
}

pub struct State {
    /// How many records were taken: the address of the next.
    next: Seq,
    header: Option<Header>,
    frame: Option<Frame>,
    settings: Option<Settings>,

    /// Every context so far; the last is the one requests send. The earlier
    /// ones are what a rewind restores.
    contexts: Vec<Context>,
    /// Every message that was ever in a context, by its source: what an
    /// edit's `Keep` names.
    messages: BTreeMap<Source, Arc<Message>>,
    /// The current context's calls and results, checked as they come.
    transcript: Transcript,

    glance: Glance,
    inputs: u64,
    /// The highest key each client used.
    keys: BTreeMap<String, u64>,

    turn: Option<Turn>,
    /// Decisions for calls that have no result yet.
    decided: BTreeMap<String, PolicyRecord>,
    children: BTreeMap<String, String>,

    measured_len: usize,
    addresses: addresses::Index,
    names: names::Names,
}

impl Default for State {
    fn default() -> Self {
        Self {
            next: 0,
            header: None,
            frame: None,
            settings: None,
            contexts: vec![Context {
                from: 0,
                slots: Vec::new(),
            }],
            messages: BTreeMap::new(),
            transcript: Transcript::default(),
            glance: Glance::default(),
            inputs: 0,
            keys: BTreeMap::new(),
            turn: None,
            decided: BTreeMap::new(),
            children: BTreeMap::new(),
            measured_len: 0,
            addresses: addresses::Index::default(),
            names: names::Names::default(),
        }
    }
}

#[track_caller]
fn invalid() -> Error {
    Error::new("InvalidRecord")
}

#[track_caller]
fn require(holds: bool) -> Result<()> {
    if holds { Ok(()) } else { Err(invalid()) }
}

impl State {
    /// The state a whole log folds to, or the first record it cannot take.
    pub fn replay<'a>(records: impl IntoIterator<Item = &'a Record>) -> Result<Self> {
        let mut state = Self::default();

        for record in records {
            state.apply(record)?;
        }

        Ok(state)
    }

    pub fn next(&self) -> Seq {
        self.next
    }

    /// What a view shows besides history, from the same checked records.
    pub fn glance(&self) -> &Glance {
        &self.glance
    }

    pub fn frame(&self) -> Option<&Frame> {
        self.frame.as_ref()
    }

    pub fn settings(&self) -> Option<&Settings> {
        self.settings.as_ref()
    }

    /// What commands run through now.
    pub fn shell(&self) -> Option<&Argv> {
        let chosen = self.settings.as_ref().and_then(|s| s.shell.as_ref());
        chosen.or(self.header.as_ref().map(|header| &header.shell))
    }

    /// The messages the next request sends, after the frame's instructions.
    pub fn context(&self) -> &[Slot] {
        &self.current().slots
    }

    /// Execution addresses from this fold, including earlier results in the batch.
    pub fn addresses(&self, call: &str) -> Option<Addresses> {
        self.addresses.get(call)
    }

    /// What a name a call gives means now (`docs/contract.md`, section 4).
    pub fn meaning(&self, name: &str) -> Option<Meaning> {
        self.names.meaning(name)
    }

    /// The ordinal of a call of the current context: its place among every
    /// call the session ever made.
    pub fn ordinal(&self, call: &str) -> Option<usize> {
        self.names.ordinal(call)
    }

    /// Every stored name's value as it was after record `seq`.
    pub fn bindings_at(&self, seq: Seq) -> BTreeMap<String, Ref> {
        self.names.bindings_at(seq)
    }

    pub fn queue(&self) -> &[Accepted] {
        &self.glance.queue
    }

    /// The number the next accepted prompt gets.
    pub fn next_input(&self) -> u64 {
        self.inputs + 1
    }

    /// Whether `client` already sent a prompt under `key` or a later one.
    pub fn taken(&self, client: &str, key: u64) -> bool {
        self.keys.get(client).is_some_and(|last| key <= *last)
    }

    pub fn turn(&self) -> Option<Turn> {
        self.turn
    }

    pub fn turns(&self) -> u64 {
        self.glance.turns
    }

    /// The calls of the last reply that have no result yet, in order.
    pub fn open_calls(&self) -> Vec<&Call> {
        let pending = self.transcript.pending();

        let reply = (self.context().iter().rev()).find(|slot| !slot.message.tool_calls.is_empty());
        let Some(reply) = reply else {
            return Vec::new();
        };

        (reply.message.tool_calls.iter())
            .filter(|call| pending.contains(&call.id))
            .collect()
    }

    pub fn decision(&self, call: &str) -> Option<&PolicyRecord> {
        self.decided.get(call)
    }

    /// Child names and their established profiles, for resolving a call before it runs.
    pub(crate) fn children(&self) -> &BTreeMap<String, String> {
        &self.children
    }

    pub fn child(&self, name: &str) -> Option<&str> {
        self.children.get(name).map(String::as_str)
    }

    pub fn usage(&self) -> &UsageTotal {
        &self.glance.usage
    }

    /// Context slots already covered by the current provider measurement.
    pub fn measured_len(&self) -> usize {
        self.measured_len
    }

    pub fn measured(&self) -> Option<&Usage> {
        self.glance.measured.as_ref()
    }

    /// Whether a reply could be recorded now: it answers nothing open and
    /// reuses no call ID.
    pub fn check_reply(&self, message: &Message) -> Result<()> {
        self.transcript.check(message)
    }

    /// The context as it was after record `to`, if a request could send it:
    /// what `Rewind { to }` restores.
    pub fn context_at(&self, to: Seq) -> Option<Vec<Slot>> {
        if to >= self.next {
            return None;
        }

        let context = (self.contexts.iter().rev()).find(|context| context.from <= to)?;

        let slots: Vec<Slot> = (context.slots.iter())
            .filter(|slot| slot.placed <= to)
            .cloned()
            .collect();

        let sendable = Transcript::sendable(slots.iter().map(|slot| &*slot.message)).is_ok();
        sendable.then_some(slots)
    }

    pub fn apply(&mut self, record: &Record) -> Result<()> {
        let seq = self.next;

        if let Record::Session(header) = record {
            require(seq == 0 && header.version == VERSION)?;
            header.shell.shell()?;
            self.header = Some(header.clone());
            self.glance.apply(record);
            self.next += 1;
            return Ok(());
        }
        require(self.header.is_some())?;

        match record {
            Record::Session(_) => unreachable!("taken above"),

            Record::Frame(frame) => {
                require(frame.valid())?;
                self.frame = Some(frame.clone());
                self.measured_len = 0;
            }

            Record::Settings(settings) => {
                require(settings.valid())?;
                self.settings = Some(settings.clone());
            }

            Record::Input(input) => {
                require(input.id == self.next_input())?;
                require(valid_client(&input.client) && !self.taken(&input.client, input.key))?;
                require(!input.text.is_empty() && input.text.len() <= PROMPT_LIMIT)?;
                require(input.origin.valid() && self.queue().len() < PENDING_LIMIT)?;

                self.inputs = input.id;
                self.keys.insert(input.client.clone(), input.key);
            }

            Record::Withdrawn { inputs } => {
                let queued = |id: &u64| self.queue().iter().any(|input| input.id == *id);
                require(!inputs.is_empty() && inputs.iter().all(queued))?;
            }

            Record::Started { turn, .. } => {
                require(self.turn.is_none() && *turn == self.turns() + 1)?;
                require(self.frame.is_some())?;

                self.turn = Some(Turn {
                    number: *turn,
                    started_ms: match record {
                        Record::Started { at_ms, .. } => *at_ms,
                        _ => 0,
                    },
                });
            }

            Record::Message { message, input } => {
                require(self.turn.is_some())?;
                self.transcript.check(message)?;
                require(self.addresses.fits(message) && self.names.fits(message))?;
                require(message.result.as_ref().is_none_or(ToolResult::values_valid))?;

                if let Some(id) = input {
                    let queued = self.queue().iter().any(|input| input.id == *id);
                    require(queued && message.typed())?;
                }

                self.transcript.commit(message);
                if let Some(call) = &message.tool_call_id {
                    self.decided.remove(call);

                    if let Some(result) = &message.result {
                        self.names.result(seq, call, result);
                    }
                }
                self.place(Source::record(seq), seq, Arc::new((**message).clone()));
            }

            Record::Attempt(attempt) => {
                require(self.turn.is_some() && attempt.valid())?;

                // A summary request measures its own input, not the context.
                let measures = attempt.error.is_none() && !attempt.summary;
                if measures && attempt.usage.is_some() {
                    self.measured_len = self.context().len();
                }
            }

            Record::Policy(policy) => {
                let open = self.transcript.pending().contains(&policy.tool_call_id);
                let fresh = !self.decided.contains_key(&policy.tool_call_id);
                let bounded = policy.why.as_ref().is_none_or(|why| why.len() <= WHY_LIMIT);
                require(open && fresh && bounded)?;

                self.decided
                    .insert(policy.tool_call_id.clone(), policy.clone());
            }

            Record::Edit(edit) => self.edit(seq, edit)?,

            Record::Rewind { to } => {
                require(self.turn.is_none())?;
                let slots = self.context_at(*to).ok_or_else(invalid)?;

                self.names.rewound(seq, *to, &slots);
                self.begin(seq, slots);
            }

            Record::Child { name, profile, .. } => {
                require(child_named(name) && !profile.is_empty())?;
                let known = self.children.get(name);
                require(known.is_none_or(|known| known == profile))?;

                self.children.insert(name.clone(), profile.clone());
            }

            Record::Warm(warm) => {
                require(self.frame.is_some() && warm.valid())?;
            }

            Record::Done(done) => {
                self.done(done)?;
            }
        }

        self.glance.apply(record);
        self.next += 1;
        Ok(())
    }

    fn current(&self) -> &Context {
        self.contexts.last().expect("a state always has a context")
    }

    fn place(&mut self, source: Source, placed: Seq, message: Arc<Message>) {
        self.addresses.message(source, &message);
        self.names.message(source, &message);
        self.messages.insert(source, message.clone());

        let context = self.contexts.last_mut().expect("a context");
        context.slots.push(Slot {
            source,
            placed,
            message,
        });
    }

    /// Begins the next context with `slots`, all placed by record `seq`.
    fn begin(&mut self, seq: Seq, slots: Vec<Slot>) {
        let slots: Vec<Slot> = (slots.into_iter())
            .map(|slot| Slot {
                placed: seq,
                ..slot
            })
            .collect();

        self.transcript = Transcript::sendable(slots.iter().map(|slot| &*slot.message))
            .expect("the caller checked that the context is sendable");
        self.addresses.replace(&slots);
        self.contexts.push(Context { from: seq, slots });
        self.decided.clear();
        self.measured_len = 0;
    }

    fn edit(&mut self, seq: Seq, edit: &Edit) -> Result<()> {
        require(self.transcript.pending().is_empty() && !edit.entries.is_empty())?;
        require(edit.frame.as_ref().is_none_or(Frame::valid))?;

        let mut slots = Vec::with_capacity(edit.entries.len());

        for (index, entry) in edit.entries.iter().enumerate() {
            let (source, message) = match entry {
                Entry::Keep(source) => {
                    let kept = self.messages.get(source).ok_or_else(invalid)?;
                    (*source, kept.clone())
                }
                Entry::New(message) => {
                    let source = Source {
                        seq,
                        entry: index as u32 + 1,
                    };
                    (source, Arc::new((**message).clone()))
                }
            };

            slots.push(Slot {
                source,
                placed: seq,
                message,
            });
        }

        Transcript::sendable(slots.iter().map(|slot| &*slot.message))?;

        for slot in &slots {
            self.messages.insert(slot.source, slot.message.clone());
        }
        if let Some(frame) = &edit.frame {
            self.frame = Some(frame.clone());
        }
        self.names.edited(&slots);
        self.begin(seq, slots);

        Ok(())
    }

    fn done(&mut self, done: &Done) -> Result<()> {
        let turn = self.turn.ok_or_else(invalid)?;

        require(done.turn == turn.number && done.timing.valid())?;
        require(self.transcript.pending().is_empty())?;
        require((done.outcome == Outcome::Failed) == done.failure.is_some())?;

        self.turn = None;
        self.decided.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn records(values: Value) -> Vec<Record> {
        serde_json::from_value(values).unwrap()
    }

    fn opening() -> Value {
        json!([
            {"type": "session", "version": VERSION, "shell": ["sh", "-c"], "created_ms": 1},
            {"type": "frame", "endpoint": "https://example.test/v1", "wire": "chat_completions",
             "model": "m", "effort": null, "max_tokens": null, "instructions": "be brief",
             "tools": [], "extra_body": null, "cache_ttl": null},
        ])
    }

    fn done(turn: u64) -> Value {
        json!({"type": "done", "turn": turn, "outcome": "completed",
               "timing": {"total_ms": 0, "ended_unix_ms": 9, "by_phase": {}}})
    }

    fn user(text: &str) -> Value {
        json!({"type": "message", "message": {"role": "user", "content": text}})
    }

    fn assistant(text: &str) -> Value {
        json!({"type": "message", "message": {"role": "assistant", "content": text}})
    }

    /// Two finished turns: records 2..=5 and 6..=9.
    fn two_turns() -> Vec<Record> {
        let mut log = opening().as_array().unwrap().clone();

        log.extend([
            json!({"type": "started", "turn": 1, "at_ms": 2}),
            user("one"),
            assistant("first"),
            done(1),
            json!({"type": "started", "turn": 2, "at_ms": 3}),
            user("two"),
            assistant("second"),
            done(2),
        ]);

        records(Value::Array(log))
    }

    fn texts(slots: &[Slot]) -> Vec<&str> {
        (slots.iter())
            .map(|slot| slot.message.content.as_deref().unwrap_or_default())
            .collect()
    }

    #[test]
    fn a_log_folds_to_its_context() {
        let state = State::replay(&two_turns()).unwrap();

        assert_eq!(state.next(), 10);
        assert_eq!(texts(state.context()), ["one", "first", "two", "second"]);
        assert_eq!(state.context()[2].source, Source::record(7));
        assert_eq!(state.turn(), None);
        assert_eq!(state.turns(), 2);
    }

    #[test]
    fn a_refused_record_changes_nothing() {
        let mut state = State::replay(&two_turns()).unwrap();

        let stray = records(json!([user("outside a turn")]));
        assert!(state.apply(&stray[0]).is_err());

        assert_eq!(state.next(), 10);
        assert_eq!(state.context().len(), 4);
    }

    #[test]
    fn an_edit_keeps_by_source_and_a_rewind_restores_what_it_left_out() {
        let mut state = State::replay(&two_turns()).unwrap();

        // Record 10: a compaction keeps the last exchange after a summary.
        let edit = records(json!([{
            "type": "edit",
            "kind": "compaction",
            "entries": [{"role": "user", "content": "summary of one"}, 7, 8],
        }]));
        state.apply(&edit[0]).unwrap();

        assert_eq!(texts(state.context()), ["summary of one", "two", "second"]);
        assert_eq!(state.context()[0].source, Source { seq: 10, entry: 1 });
        assert_eq!(state.context()[1].source, Source::record(7));

        // A later edit may keep the summary, and a message no context holds now.
        let again = records(json!([{
            "type": "edit",
            "kind": "manual",
            "entries": [[10, 1], 3],
        }]));
        state.apply(&again[0]).unwrap();
        assert_eq!(texts(state.context()), ["summary of one", "one"]);

        // Record 12: back to the end of the first turn, across both edits.
        let rewind = records(json!([{"type": "rewind", "to": 5}]));
        state.apply(&rewind[0]).unwrap();
        assert_eq!(texts(state.context()), ["one", "first"]);

        // And forward again to the compacted context: nothing was lost.
        let forward = records(json!([{"type": "rewind", "to": 10}]));
        state.apply(&forward[0]).unwrap();
        assert_eq!(texts(state.context()), ["summary of one", "two", "second"]);
    }

    #[test]
    fn a_rewind_needs_a_point_where_no_call_is_open() {
        let mut log = opening().as_array().unwrap().clone();

        log.extend([
            json!({"type": "started", "turn": 1, "at_ms": 2}),
            user("run it"),
            json!({"type": "message", "message": {"role": "assistant", "tool_calls": [
                {"id": "c1", "type": "function",
                 "function": {"name": "shell", "arguments": "{\"command\":\"true\"}"}}
            ]}}),
            json!({"type": "message", "message": {
                "role": "tool", "tool_call_id": "c1", "content": "exit 0",
                "result": {"status": "exited", "exit_code": 0}
            }}),
            assistant("ran"),
            done(1),
        ]);

        let state = State::replay(&records(Value::Array(log))).unwrap();

        assert!(state.context_at(3).is_some(), "after the prompt");
        assert!(state.context_at(4).is_none(), "the call has no result yet");
        assert!(state.context_at(5).is_some(), "after its result");
        assert!(state.context_at(8).is_none(), "not written yet");
    }

    #[test]
    fn a_prompt_is_taken_once_and_waits_until_a_message_consumes_it() {
        const TUI: &str = "00000000000000aa";

        let mut log = opening().as_array().unwrap().clone();

        log.push(
            json!({"type": "input", "id": 1, "client": "00000000000000aa", "key": 4,
                        "text": "hello", "at_ms": 5}),
        );
        let mut state = State::replay(&records(Value::Array(log))).unwrap();

        assert!(state.taken(TUI, 4) && state.taken(TUI, 3));
        assert!(!state.taken(TUI, 5) && !state.taken("00000000000000bb", 1));
        assert_eq!(state.queue().len(), 1);

        let turn = records(json!([
            {"type": "started", "turn": 1, "at_ms": 6},
            {"type": "message", "input": 1, "message": {"role": "user", "content": "hello"}},
        ]));
        state.apply(&turn[0]).unwrap();
        state.apply(&turn[1]).unwrap();

        assert!(state.queue().is_empty());
    }
}
