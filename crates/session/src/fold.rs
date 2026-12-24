//! What a log means. [`State`] is the fold of a session's records, and the
//! only place a session's facts are kept: the context a request sends, the
//! prompts that wait, the turn that runs, the calls that are open.
//!
//! `apply` checks a record against everything before it and then takes it.
//! A record it refuses changes nothing, so the same function guards the
//! writer and validates a log read back from disk.
mod chat;
mod names;
mod notes;

use lh_client::input::{PENDING_LIMIT, valid_client};
use lh_client::{
    protocol::Glance,
    record::{
        Accepted, Completion, Done, Edit, EditKind, Entry, Header, Outcome, Record, Seq, Source,
        Standing, VERSION,
    },
    roster::{Ended, SAID},
};
use lh_core::time::Wall;
use lh_core::{
    argv::{self, Shell},
    compaction,
    conversation::{
        Assistant, Call, End, Fact, Message, PROMPT_LIMIT, Role, Skip, ToolResult, Transcript,
        child_named,
    },
    error::{Error, Result},
    grant::Grant,
    media::Media,
    policy,
    record::{Attempt, Frame, PolicyRecord, Purpose, Settings, WHY_LIMIT},
    text,
    usage::{Usage, UsageTotal},
    value::{Id, Ref, valid_loads},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    slice,
    sync::Arc,
};

#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use names::Meaning;

/// One message of a context.
#[derive(Clone, Debug)]
pub struct Slot {
    pub source: Source,
    /// The record that put it into this context: its own, or the edit or
    /// rewind that carried it over.
    pub placed: Seq,
    pub message: Arc<Message>,
    /// Cached `compaction::estimate` for `message`.
    pub(crate) tokens: u64,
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
    pub started_ms: Wall,
}

pub struct State {
    /// How many records were taken: the address of the next.
    next: Seq,
    header: Option<Header>,
    /// Active frame paired with its cached system-message and tool-definition
    /// token estimate.
    frame: Option<(Frame, u64)>,
    settings: Option<Settings>,
    grant: Option<Arc<Grant>>,

    /// Every context so far; the last is the one requests send. The earlier
    /// ones are what a rewind restores.
    contexts: Vec<Context>,
    /// Every message that was ever in a context, by its source, with its
    /// cached token estimate: what an edit's `Keep` names.
    messages: BTreeMap<Source, (Arc<Message>, u64)>,
    /// The current context's calls and results, checked as they come.
    transcript: Transcript,

    glance: Glance,
    inputs: u64,
    /// The highest key each client used.
    keys: BTreeMap<String, u64>,

    turn: Option<Turn>,
    /// The decision whose call has no result yet. Calls are decided one at
    /// a time, so there is at most one: the only call that may be running.
    decided: Option<PolicyRecord>,
    children: BTreeMap<String, String>,

    measured_len: usize,
    names: names::Names,
    /// The turns on the path to where the conversation stands.
    chat: chat::Chat,

    /// What each note told the model.
    notes: BTreeMap<Source, Vec<Fact>>,

    /// Files a provider refused, by their digest, with what it said of each
    /// and what the attempt that answered proved: no request to it carries
    /// one again until that says it was not the cause.
    withheld: BTreeMap<Provider, BTreeMap<Id, Held>>,
    /// Files a request the provider took carried, and the record that says
    /// so: a later refusal cannot be blamed on them.
    proven: BTreeMap<Provider, BTreeMap<Id, Seq>>,
    /// The withholding the request now out answers: what its retry left out.
    /// A withholding no attempt answers is no weaker for it.
    pending: Option<(Provider, Vec<Id>)>,
    /// The request for a reply that last failed in a turn, by its record:
    /// what that reply showed, if it is kept, is the record after it.
    failed_reply: Option<Seq>,
    /// When the provider last took a request: it keeps the prefix from then.
    accepted_at: Option<Wall>,
    /// What a reply that broke off had shown: text the model did not end.
    broken: BTreeSet<Source>,
    /// How the last turn ended, while no turn runs.
    ended: Option<Ended>,
    /// Child completions not yet delivered to the model, by record sequence.
    completions: BTreeMap<Seq, Completion>,
    /// The last non-empty assistant answer of the last completed/ended turn.
    last_answer: Option<Arc<str>>,
    /// The latest non-empty non-checkpoint assistant answer produced in the
    /// running turn, kept even if a deferred compaction trims it from context.
    turn_answer: Option<Arc<str>>,
}

/// Where requests go and to which model: what a file it refused is withheld
/// from, and what its having taken one proves.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Provider {
    endpoint: String,
    model: String,
}

impl Provider {
    fn of(frame: &Frame) -> Self {
        Self {
            endpoint: frame.endpoint.clone(),
            model: frame.model.clone(),
        }
    }
}

/// What is known of a file a provider refused.
#[derive(Clone, Debug)]
pub struct Withholding {
    /// The provider's own words for the request that carried it.
    pub detail: Arc<str>,
    /// What the attempt that answered the withholding proved.
    pub standing: Standing,
}

/// A file a provider refused, and where the log says so.
struct Held {
    at: Seq,
    detail: Arc<str>,
    standing: Standing,
}

impl Default for State {
    fn default() -> Self {
        Self {
            next: 0,
            header: None,
            frame: None,
            settings: None,
            grant: None,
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
            decided: None,
            children: BTreeMap::new(),
            measured_len: 0,
            names: names::Names::default(),
            chat: chat::Chat::default(),
            notes: BTreeMap::new(),
            withheld: BTreeMap::new(),
            proven: BTreeMap::new(),
            pending: None,
            failed_reply: None,
            accepted_at: None,
            broken: BTreeSet::new(),
            ended: None,
            completions: BTreeMap::new(),
            last_answer: None,
            turn_answer: None,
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

/// Whether the provider took the request, as [`Standing::took`] reads an
/// answer, of a purpose whose files the log names.
fn accepted(attempt: &Attempt) -> bool {
    attempt.purpose != Purpose::Summary
        && Standing::took(attempt.error.as_deref(), attempt.http_status)
}

fn message_tokens(message: &Message) -> u64 {
    compaction::estimate(slice::from_ref(message))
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

    /// How the last turn ended, while no turn runs.
    pub fn ended(&self) -> Option<&Ended> {
        self.ended.as_ref()
    }

    /// When the provider last took a request.
    pub fn accepted_at(&self) -> Option<Wall> {
        self.accepted_at
    }

    /// When the session goes on by itself, as the person had it do.
    pub fn resumes(&self) -> Option<Wall> {
        self.ended.as_ref().and_then(|ended| ended.resume_ms)
    }

    /// The last non-empty assistant answer in the last ended turn.
    pub fn last_answer(&self) -> Option<&Arc<str>> {
        self.last_answer.as_ref()
    }

    pub fn frame(&self) -> Option<&Frame> {
        self.frame.as_ref().map(|(frame, _)| frame)
    }

    /// The cached token estimate of the message from `source`: nothing
    /// where the log has none.
    pub(crate) fn tokens_at(&self, source: Source) -> u64 {
        self.messages.get(&source).map_or(0, |(_, tokens)| *tokens)
    }

    /// Cached system-message and tool-definition token estimate for the active frame.
    pub(crate) fn frame_overhead(&self) -> Option<u64> {
        self.frame.as_ref().map(|(_, overhead)| *overhead)
    }

    /// The grant in force: the last the log holds.
    pub fn grant(&self) -> Option<&Arc<Grant>> {
        self.grant.as_ref()
    }

    pub fn settings(&self) -> Option<&Settings> {
        self.settings.as_ref()
    }

    /// The shells now, in the profile's order.
    pub fn shells(&self) -> &[Shell] {
        let chosen = self.settings.as_ref().and_then(|s| s.shells.as_deref());
        let began = self.header.as_ref().map(|header| header.shells.as_slice());

        chosen.or(began).unwrap_or_default()
    }

    /// The shell `name` now: what its commands run through, and where and
    /// how they run.
    pub fn shell(&self, name: &str) -> Option<&Shell> {
        (self.shells().iter()).find(|shell| shell.name == name)
    }

    /// Where the session began, which its shells' relative directories read.
    pub fn directory(&self) -> Option<&std::path::Path> {
        self.header
            .as_ref()
            .map(|header| header.directory.as_path())
    }

    /// The messages the next request sends, after the frame's instructions.
    pub fn context(&self) -> &[Slot] {
        &self.current().slots
    }

    /// Where the requests go now, and to which model.
    fn provider(&self) -> Option<Provider> {
        self.frame.as_ref().map(|(frame, _)| Provider::of(frame))
    }

    /// What this provider says of a file it refused, if it refused it now.
    pub fn withheld(&self, file: &Id) -> Option<Withholding> {
        let held = self.withheld_for()?.get(file)?;

        Some(Withholding {
            detail: held.detail.clone(),
            standing: held.standing,
        })
    }

    /// The files of `carried` the provider has not taken: what a request it
    /// refused may be blamed on.
    pub fn unproven(&self, carried: &[Media]) -> Vec<Media> {
        let proven = self.proven_for();
        let known = |file: &Media| proven.is_some_and(|taken| taken.contains_key(file.id()));

        carried
            .iter()
            .filter(|file| !known(file))
            .cloned()
            .collect()
    }

    fn withheld_for(&self) -> Option<&BTreeMap<Id, Held>> {
        self.withheld.get(&self.provider()?)
    }

    fn proven_for(&self) -> Option<&BTreeMap<Id, Seq>> {
        self.proven.get(&self.provider()?)
    }

    /// The digests of the files the context carries, without those no
    /// request sends: what a request of it would carry.
    fn carried(&self) -> Vec<Id> {
        let withheld = self.withheld_for();
        let files = self.context().iter().flat_map(|slot| slot.message.files());
        let sent = files.filter(|file| !withheld.is_some_and(|held| held.contains_key(file.id())));

        sent.map(|file| file.id().clone()).collect()
    }

    /// What a name a call gives means now.
    pub fn meaning(&self, name: &str) -> Option<Meaning> {
        self.names.meaning(name)
    }

    /// Everything `load` can name now, with `mounts`, a line each, left out
    /// the names `refused` holds: a call of the reply that was to store one
    /// produced no value, so it holds nothing rather than its older value.
    pub fn listing_without(&self, mounts: &[&str], refused: &BTreeSet<String>) -> String {
        self.names.listing(mounts, refused)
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

    /// Child completions the model has not been told of yet, oldest first.
    pub fn unread_completions(&self) -> Vec<(Seq, &Completion)> {
        self.completions
            .iter()
            .map(|(seq, completion)| (*seq, completion))
            .collect()
    }

    pub(crate) fn check_input(&self, input: &Accepted) -> Result<()> {
        require(input.id == self.next_input())?;
        require(valid_client(&input.client) && !self.taken(&input.client, input.key))?;
        require(
            (!input.text.is_empty() || !input.files.is_empty()) && input.text.len() <= PROMPT_LIMIT,
        )?;
        require(input.own.is_none_or(|own| input.text.is_char_boundary(own)))?;
        require(input.files.len() <= lh_core::media::FILES_LIMIT)?;
        require(input.origin.valid() && self.queue().len() < PENDING_LIMIT)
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

        let reply =
            (self.context().iter().rev()).find(|slot| !slot.message.tool_calls().is_empty());
        let Some(reply) = reply else {
            return Vec::new();
        };

        (reply.message.tool_calls().iter())
            .filter(|call| pending.contains(&call.id))
            .collect()
    }

    /// The decision about `call`, while it has no result.
    pub fn decision(&self, call: &str) -> Option<&PolicyRecord> {
        (self.decided.as_ref()).filter(|policy| policy.tool_call_id == call)
    }

    /// Whether `result` may follow what was decided about `call`. Nothing
    /// runs, or may have run, without a decision that let it; a call skipped
    /// for a reason has the decision that gives that reason. A call that
    /// cannot run at all needs none.
    fn follows(&self, call: &str, result: &ToolResult) -> bool {
        let decided = self.decision(call);
        let action = decided.and_then(|policy| policy.decision);
        let approval = decided.and_then(|policy| policy.approval);

        let Ok(expected) = policy::skip_reason(action, approval) else {
            return false;
        };

        match &result.end {
            End::Skipped {
                reason: Skip::Invalid,
                ..
            } => true,
            End::Skipped { reason, .. } => Some(*reason) == expected,
            _ => expected.is_none(),
        }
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
    /// Whether the message from `source` is what a reply showed before it
    /// broke off: the model never ended it.
    pub fn broken(&self, source: Source) -> bool {
        self.broken.contains(&source)
    }

    pub fn check_reply(&self, reply: &Assistant) -> Result<()> {
        self.transcript.check_reply(reply)
    }

    /// The context as it was after record `to`: what `Rewind { to }`
    /// restores. A request sends it where it ends a reply whole; where it
    /// ends with calls the reply made whose results are still to come, the
    /// turn goes on with them.
    pub fn context_at(&self, to: Seq) -> Option<Vec<Slot>> {
        if to >= self.next {
            return None;
        }

        let context = (self.contexts.iter().rev()).find(|context| context.from <= to)?;

        let slots: Vec<Slot> = (context.slots.iter())
            .filter(|slot| slot.placed <= to)
            .cloned()
            .collect();

        let messages = slots.iter().map(|slot| &*slot.message);
        Transcript::new(messages).ok().map(|_| slots)
    }

    /// The calls of the last reply whose results are still to come, in the
    /// order the model made them: what a turn goes on with where the context
    /// it stands in ends with them.
    pub fn pending_calls(&self) -> Vec<Call> {
        let pending = self.transcript.pending();
        if pending.is_empty() {
            return Vec::new();
        }

        let reply = (self.context().iter().rev())
            .map(|slot| &slot.message)
            .find(|message| message.role() == Role::Assistant && !message.tool_calls().is_empty());
        let Some(reply) = reply else {
            return Vec::new();
        };

        (reply.tool_calls().iter())
            .filter(|call| pending.contains(&call.id))
            .cloned()
            .collect()
    }

    pub fn apply(&mut self, record: &Record) -> Result<()> {
        let seq = self.next;

        if let Record::Session(header) = record {
            require(seq == 0 && header.version == VERSION)?;
            require(argv::kept(&header.shells) && header.directory.is_absolute())?;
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
                self.set_frame(frame);
                self.measured_len = 0;
            }

            Record::Settings(settings) => {
                require(settings.valid())?;
                self.settings = Some(settings.clone());
            }

            Record::Grant(grant) => {
                self.grant = Some(Arc::new((**grant).clone()));
            }

            Record::Input(input) => {
                self.check_input(input)?;

                self.inputs = input.id;
                self.keys.insert(input.client.clone(), input.key);
            }

            Record::Withdrawn { inputs } => {
                let queued = |id: &u64| self.queue().iter().any(|input| input.id == *id);
                require(!inputs.is_empty() && inputs.iter().all(queued))?;
            }

            Record::Started { turn, at_ms } => {
                require(self.turn.is_none() && *turn == self.turns() + 1)?;
                require(self.frame.is_some())?;

                self.ended = None;
                self.last_answer = None;
                self.turn_answer = None;
                self.turn = Some(Turn {
                    number: *turn,
                    started_ms: *at_ms,
                });
                self.chat.started(seq, *turn);
            }

            Record::Message {
                message,
                input,
                completions,
            } => {
                require(self.turn.is_some())?;
                self.transcript.check(message)?;
                require(self.names.fits(message))?;

                if let Message::Tool(tool) = message.as_ref() {
                    let (call, result) = (&tool.tool_call_id, &tool.result);
                    require(result.values_valid() && self.follows(call, result))?;
                }

                // Only a prompt has a part that is its sender's own, and
                // that is the part the session took it with.
                let own = message.own();
                match input {
                    Some(id) => {
                        let queued = self.queue().iter().find(|input| input.id == *id);
                        let queued = queued.ok_or_else(invalid)?;
                        require(message.typed())?;
                        require(own == queued.own && message.files() == queued.files)?;
                    }
                    None => require(own.is_none())?,
                }

                if !completions.is_empty() {
                    let mut seen = BTreeSet::new();
                    let delivered = completions
                        .iter()
                        .all(|seq| self.completions.contains_key(seq) && seen.insert(*seq));
                    let note = matches!(message.as_ref(), Message::Note(_));
                    require(delivered && note && input.is_none())?;
                }

                if matches!(message.as_ref(), Message::Note(_)) {
                    self.noted(Source::record(seq));
                }
                for delivered in completions {
                    self.completions.remove(delivered);
                }

                self.transcript.commit(message);

                if let Message::Tool(tool) = message.as_ref() {
                    if self.decision(&tool.tool_call_id).is_some() {
                        self.decided = None;
                    }
                    self.names.result(seq, &tool.tool_call_id, &tool.result);
                }
                // What a broken reply showed is the model's, and the record
                // after the request that failed: nothing said later is it.
                let failed = self.failed_reply.take();
                let shown = failed.is_some_and(|failed| failed + 1 == seq);

                if shown && message.role() == Role::Assistant {
                    self.broken.insert(Source::record(seq));
                }
                if let Message::Assistant(reply) = message.as_ref()
                    && let Some(text) = reply.content.as_deref().filter(|text| !text.is_empty())
                {
                    self.turn_answer = Some(Arc::from(text));
                }
                self.chat.message(seq, message, !completions.is_empty());
                self.place(Source::record(seq), seq, Arc::new((**message).clone()));
            }

            Record::Attempt(attempt) => {
                require(attempt.valid())?;

                // The attempt that answers a withholding is what says whether
                // the media was the cause of the refusal before it.
                self.judge(attempt);

                // A summary request measures its own input, not the context.
                let measures = attempt.error.is_none()
                    && attempt.purpose != Purpose::Summary
                    && attempt.usage.is_some();
                if measures {
                    self.measured_len = self.context().len();
                }

                // What the provider took, it takes: the files such a request
                // carried are ones no later refusal can be blamed on. A
                // summary carries messages the log does not name, so nothing
                // it took is known from here.
                if accepted(attempt) {
                    self.accepted_at = attempt.ended_unix_ms;
                }
                if accepted(attempt)
                    && let Some(provider) = self.provider()
                {
                    let carried = self.carried();
                    let proven = self.proven.entry(provider).or_default();

                    for digest in carried {
                        proven.entry(digest).or_insert(seq);
                    }
                }

                // Only a reply inside a turn can leave a broken reply after it.
                let broke = self.turn.is_some()
                    && attempt.purpose == Purpose::Reply
                    && attempt.error.is_some();
                self.failed_reply = broke.then_some(seq);
            }

            Record::Withheld(withheld) => {
                require(withheld.valid() && self.turn.is_some())?;

                let provider = self.provider().ok_or_else(invalid)?;
                let held = self.withheld.entry(provider.clone()).or_default();
                let fresh = |file: &Media| !held.contains_key(file.id());
                require(withheld.files.iter().all(fresh))?;

                let detail: Arc<str> = Arc::from(withheld.detail.as_str());
                let digests: Vec<Id> = (withheld.files.iter())
                    .map(|file| {
                        let digest = file.id().clone();

                        held.insert(
                            digest.clone(),
                            Held {
                                at: seq,
                                detail: detail.clone(),
                                standing: Standing::Out,
                            },
                        );
                        digest
                    })
                    .collect();

                // What the request now out left behind: the attempt that
                // answers it is what says whether it was the cause.
                self.pending = Some((provider, digests));
            }

            Record::Policy(policy) => {
                let open = self.transcript.pending().contains(&policy.tool_call_id);
                let bounded = policy.why.as_ref().is_none_or(|why| why.len() <= WHY_LIMIT);
                let decides = policy.decision.is_some()
                    && policy::skip_reason(policy.decision, policy.approval).is_ok();

                // One call at a time: the decision before this one has its result.
                require(open && self.decided.is_none() && bounded && decides)?;

                // The layer that decided is one of the grant in force.
                let layers = self.grant.as_ref().map_or(1, |grant| grant.depth());
                require((policy.layer as usize) < layers)?;

                let given = |load| self.names.gives(load);
                require(valid_loads(&policy.loads) && policy.loads.iter().all(given))?;

                self.decided = Some(policy.clone());
            }

            Record::Edit(edit) => {
                self.edit(seq, edit)?;

                if edit.kind == EditKind::Compaction {
                    self.chat.refreshed(seq);
                }
            }

            Record::Rewind { to } => {
                require(self.turn.is_none())?;
                let slots = self.context_at(*to).ok_or_else(invalid)?;

                self.names.rewound(seq, *to, &slots);
                self.begin(seq, slots);
                self.rewound(*to);
                self.chat.rewound(seq, *to);
                self.ended = None;
                self.last_answer = None;
                self.turn_answer = None;
            }

            Record::Child { name, profile, .. } => {
                require(child_named(name) && !profile.is_empty())?;
                let known = self.children.get(name);
                require(known.is_none_or(|known| known == profile))?;

                self.children.insert(name.clone(), profile.clone());
            }

            Record::Completion(completion) => {
                require(completion.valid())?;
                require(self.child(&completion.child).is_some())?;
                if let Some(value) = &completion.value {
                    self.names.bound(seq, &completion.load, value.clone());
                }
                self.completions.insert(seq, completion.clone());
            }

            Record::Done(done) => {
                self.done(seq, done)?;
                self.chat.done(seq, done.outcome);

                // A turn that ended with a withholding waiting for the retry
                // that answers it: nothing said the media was the cause, so
                // the files go again, as they do when the retry is refused.
                self.unanswered();
            }

            Record::Resume { at_ms } => {
                require(self.turn.is_none())?;
                let ended = self.ended.as_mut().ok_or_else(invalid)?;
                require(at_ms.is_none() || ended.resets_ms.is_some())?;

                ended.resume_ms = *at_ms;
            }
        }

        self.glance.apply(record);
        self.next += 1;
        Ok(())
    }

    fn current(&self) -> &Context {
        self.contexts.last().expect("a state always has a context")
    }

    fn set_frame(&mut self, frame: &Frame) {
        let system = message_tokens(&frame.system());
        let overhead = system.saturating_add(compaction::overhead(frame));
        self.frame = Some((frame.clone(), overhead));
    }

    /// Reads the attempt that answers a withholding. One that got past the
    /// refusal confirms the files were the cause; one refused the same way
    /// says they were not, and they go again.
    fn judge(&mut self, attempt: &Attempt) {
        let Some((provider, digests)) = self.pending.take() else {
            return;
        };
        // A summary or a warm answers no reply, and says nothing of a file:
        // the withholding stands as the record left it.
        if attempt.purpose != Purpose::Reply {
            return;
        }

        let standing = Standing::of(attempt.error.as_deref(), attempt.http_status);
        let Some(held) = self.withheld.get_mut(&provider) else {
            return;
        };

        if standing != Standing::Refused {
            for digest in &digests {
                if let Some(one) = held.get_mut(digest) {
                    one.standing = standing;
                }
            }

            return;
        }

        for digest in &digests {
            held.remove(digest);
        }
        if held.is_empty() {
            self.withheld.remove(&provider);
        }
    }

    /// Releases a withholding no attempt answered: the turn it was written in
    /// ended first, so nothing says the media was the cause, and the files are
    /// as unknown to the provider as they were before it.
    fn unanswered(&mut self) {
        let Some((provider, digests)) = self.pending.take() else {
            return;
        };
        let Some(held) = self.withheld.get_mut(&provider) else {
            return;
        };

        for digest in &digests {
            let unconfirmed = held
                .get(digest)
                .is_some_and(|one| one.standing == Standing::Out);

            if unconfirmed {
                held.remove(digest);
            }
        }
        if held.is_empty() {
            self.withheld.remove(&provider);
        }
    }

    /// Forgets what the records after `to` said of refusals: a file withheld
    /// after that point is one the provider knows nothing of again.
    fn rewound(&mut self, to: Seq) {
        self.pending = None;

        for taken in self.proven.values_mut() {
            taken.retain(|_, at| *at <= to);
        }
        self.proven.retain(|_, taken| !taken.is_empty());

        let held = |one: &Held| one.at <= to;
        for files in self.withheld.values_mut() {
            files.retain(|_, one| held(one));
        }
        self.withheld.retain(|_, files| !files.is_empty());
    }

    fn place(&mut self, source: Source, placed: Seq, message: Arc<Message>) {
        let tokens = message_tokens(&message);
        self.names.message(source, &message);
        self.messages.insert(source, (message.clone(), tokens));

        let context = self.contexts.last_mut().expect("a context");
        context.slots.push(Slot {
            source,
            placed,
            message,
            tokens,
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

        self.transcript = Transcript::new(slots.iter().map(|slot| &*slot.message))
            .expect("the caller checked that the context is a transcript");
        self.contexts.push(Context { from: seq, slots });
        self.decided = None;
        self.measured_len = 0;
    }

    fn edit(&mut self, seq: Seq, edit: &Edit) -> Result<()> {
        require(self.transcript.pending().is_empty() && !edit.entries.is_empty())?;
        require(edit.frame.as_ref().is_none_or(Frame::valid))?;

        let mut slots = Vec::with_capacity(edit.entries.len());

        for (index, entry) in edit.entries.iter().enumerate() {
            let (source, message, tokens) = match entry {
                Entry::Keep(source) => {
                    let (kept, tokens) = self.messages.get(source).ok_or_else(invalid)?;
                    (*source, kept.clone(), *tokens)
                }
                Entry::New(message) => {
                    let source = Source {
                        seq,
                        entry: index as u32 + 1,
                    };
                    let tokens = message_tokens(message);
                    (source, Arc::new((**message).clone()), tokens)
                }
            };

            slots.push(Slot {
                source,
                placed: seq,
                message,
                tokens,
            });
        }

        Transcript::sendable(slots.iter().map(|slot| &*slot.message))?;

        for slot in &slots {
            self.messages
                .insert(slot.source, (slot.message.clone(), slot.tokens));
        }
        if let Some(frame) = &edit.frame {
            self.set_frame(frame);
        }
        self.names.edited(seq, &slots);

        // A note the edit wrote: a context a checkpoint begins says what
        // the session works with before anything it keeps.
        let wrote =
            |slot: &Slot| slot.source.seq == seq && matches!(*slot.message, Message::Note(_));
        let notes: Vec<_> = slots.iter().filter(|slot| wrote(slot)).collect();
        let notes: Vec<_> = notes.into_iter().map(|slot| slot.source).collect();

        self.begin(seq, slots);

        for note in notes {
            self.noted(note);
        }

        Ok(())
    }

    fn done(&mut self, seq: Seq, done: &Done) -> Result<()> {
        let turn = self.turn.ok_or_else(invalid)?;

        require(done.turn == turn.number && done.timing.valid())?;
        require(self.transcript.pending().is_empty())?;
        require((done.outcome == Outcome::Failed) == done.failure.is_some())?;
        require(done.resets_ms.is_none() || done.failure.is_some())?;

        let answer = self.turn_answer.take();

        let failure = done.failure.as_ref();
        let begins = |answer: &Arc<str>| text::prefix(answer.trim_start(), SAID).to_owned();

        self.ended = Some(Ended {
            seq,
            outcome: done.outcome,
            error: failure.and_then(|failure| failure.error.clone()),
            said: answer.as_ref().map(begins),
            resets_ms: done.resets_ms,
            resume_ms: None,
        });
        self.last_answer = answer;
        self.turn = None;
        self.decided = None;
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
            {"type": "session", "version": VERSION, "shells": [{"name": "shell", "launcher": ["sh", "-c"]}],
             "directory": "/", "created_ms": 1},
            {"type": "frame", "endpoint": "https://example.test/v1", "wire": "chat_completions",
             "model": "m", "max_tokens": null, "instructions": "be brief",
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
            .map(|slot| slot.message.content().unwrap_or_default())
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
    fn a_rewind_may_stand_before_a_call_whose_result_is_still_to_come() {
        let mut log = opening().as_array().unwrap().clone();

        log.extend([
            json!({"type": "started", "turn": 1, "at_ms": 2}),
            user("run it"),
            json!({"type": "message", "message": {"role": "assistant", "tool_calls": [
                {"id": "c1", "type": "function",
                 "function": {"name": "shell", "arguments": "{\"command\":\"true\"}"}}
            ]}}),
            json!({"type": "policy", "tool_call_id": "c1", "decision": "allow", "approval": null}),
            json!({"type": "message", "message": {
                "role": "tool", "tool_call_id": "c1", "content": "exit 0",
                "result": {"status": "exited", "exit_code": 0}
            }}),
            assistant("ran"),
            done(1),
        ]);

        let state = State::replay(&records(Value::Array(log.clone()))).unwrap();

        assert!(state.context_at(3).is_some(), "after the prompt");
        assert!(state.context_at(6).is_some(), "after its result");
        assert!(state.context_at(9).is_none(), "not written yet");

        // A point before the call's result keeps the reply and drops what
        // came after it: no request sends that, and the turn goes on with
        // the call the reply made.
        let mut rewound = State::replay(&records(Value::Array(log))).unwrap();
        let rewind = records(json!([{"type": "rewind", "to": 4}]));
        rewound.apply(&rewind[0]).unwrap();

        assert_eq!(texts(rewound.context()), ["run it", ""]);
        let pending = rewound.pending_calls();
        let ids: Vec<&str> = (pending.iter()).map(|call| &*call.id).collect();
        assert_eq!(ids, ["c1"]);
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

    #[test]
    fn cached_token_estimates_match_compaction_estimate_across_inserts_edits_and_rewinds() {
        assert_eq!(State::default().frame_overhead(), None);

        let assert_cached = |state: &State| {
            let frame = state.frame().expect("frame present");
            let expected_overhead =
                compaction::estimate(&[frame.system()]).saturating_add(compaction::overhead(frame));
            assert_eq!(state.frame_overhead(), Some(expected_overhead));

            let messages: Vec<Message> = state
                .context()
                .iter()
                .map(|slot| (*slot.message).clone())
                .collect();
            let cached_sum = state
                .context()
                .iter()
                .fold(0_u64, |sum, slot| sum.saturating_add(slot.tokens));

            for slot in state.context() {
                let expected = compaction::estimate(slice::from_ref(slot.message.as_ref()));
                assert_eq!(slot.tokens, expected);
            }
            assert_eq!(cached_sum, compaction::estimate(&messages));
        };

        let mut state = State::replay(&two_turns()).unwrap();
        assert_cached(&state);

        // A refused Frame leaves frame_overhead unchanged.
        let before_overhead = state.frame_overhead();
        let bad_frame = records(json!([{
            "type": "frame",
            "endpoint": "https://example.test/v1",
            "wire": "chat_completions",
            "model": "m",
            "max_tokens": 0,
            "instructions": "should not take effect",
            "tools": [],
            "extra_body": null,
            "cache_ttl": null
        }]));
        assert!(state.apply(&bad_frame[0]).is_err());
        assert_eq!(state.frame_overhead(), before_overhead);
        assert_cached(&state);

        // A refused Edit with a valid replacement frame leaves frame_overhead unchanged.
        let bad_edit = records(json!([{
            "type": "edit",
            "kind": "manual",
            "entries": [999],
            "frame": {
                "endpoint": "https://example.test/v1",
                "wire": "chat_completions",
                "model": "m-refused",
                "max_tokens": null,
                "instructions": "should also not take effect",
                "tools": [{"name": "shell"}],
                "extra_body": null,
                "cache_ttl": null
            }
        }]));
        assert!(state.apply(&bad_edit[0]).is_err());
        assert_eq!(state.frame_overhead(), before_overhead);
        assert_cached(&state);

        // Record 10: a new frame with tool definitions updates frame_overhead.
        let new_frame = records(json!([{
            "type": "frame",
            "endpoint": "https://example.test/v1",
            "wire": "chat_completions",
            "model": "m",
            "max_tokens": null,
            "instructions": "be thorough and cite sources",
            "tools": [{
                "name": "shell",
                "description": "run a command",
                "parameters": {"type": "object", "properties": {"command": {"type": "string"}}}
            }],
            "extra_body": null,
            "cache_ttl": null
        }]));
        state.apply(&new_frame[0]).unwrap();
        assert_cached(&state);

        // Record 11: an edit with a new checkpoint, a kept slot, and a replacement frame.
        let edit = records(json!([{
            "type": "edit",
            "kind": "compaction",
            "entries": [
                {"role": "assistant", "content": "summary of turn one", "prompt": "checkpoint"},
                7,
                8
            ],
            "frame": {
                "endpoint": "https://example.test/v1",
                "wire": "chat_completions",
                "model": "m2",
                "max_tokens": null,
                "instructions": "short",
                "tools": [],
                "extra_body": null,
                "cache_ttl": null
            }
        }]));
        state.apply(&edit[0]).unwrap();
        assert_cached(&state);

        // Record 12: another edit keeping the checkpoint and an older slot not in current context.
        let edit2 = records(json!([{
            "type": "edit",
            "kind": "manual",
            "entries": [[11, 1], 3]
        }]));
        state.apply(&edit2[0]).unwrap();
        assert_cached(&state);

        // Record 13: rewind back to turn 1.
        let rewind_back = records(json!([{"type": "rewind", "to": 5}]));
        state.apply(&rewind_back[0]).unwrap();
        assert_cached(&state);

        // Record 14: rewind forward to the first edit.
        let rewind_forward = records(json!([{"type": "rewind", "to": 11}]));
        state.apply(&rewind_forward[0]).unwrap();
        assert_cached(&state);
    }
}
