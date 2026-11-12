//! The conversation a log holds, and the records that change it. Every
//! record is checked against the history before it, so a log either loads
//! whole or not at all.
use crate::conversation::{artifact, artifact_index};
use crate::record::valid_failure;
use crate::{
    conversation::{
        self, AgentAction, CAPTURE_FAILED, CLEANUP_FAILED, Call, McpArguments, Message,
        PROMPT_LIMIT, REASON_LIMIT, Role, SERVER_FAILED, SPAWN_FAILED, Skip, Status, Tool,
        ToolResult, Transcript,
    },
    text,
    usage::UsageTotal,
};
use crate::{
    error::{Error, Result},
    policy,
    url::Url,
    wire,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use crate::record::{
    Child, Entry, Frame, Header, McpRecord, Outcome, PolicyRecord, REPLAY_LIMIT, Record, Settings,
    WHY_LIMIT,
};

#[derive(Default)]
pub struct History {
    header: Option<Header>,
    /// Chronological display order; message sources survive context edits.
    pub display: Vec<crate::projection::Display>,
    /// One past the last row a view opens on. A refresh bill does append a row,
    /// but a trailing one never advances this: an initial read would then scan a
    /// dense suffix of bills it does not show.
    pub display_end: usize,
    /// Semantic replay start for each chronological display item.
    pub display_contexts: Vec<usize>,
    // Conservatively retain call/thinking context until a user boundary. The
    // owner does not implement Markdown to guess whether a reply closes it.
    display_group: bool,
    pub sources: Vec<crate::projection::Source>,
    archived: BTreeMap<crate::projection::Source, Message>,
    source_end: u64,
    boundaries: BTreeSet<u64>,
    context: Vec<(u64, ContextChange)>,
    pub rewind_points: Vec<RewindPoint>,
    /// End of the newest context edit; fences private context reads.
    /// Display ranks remain chronological across this revision.
    pub order: u64,
    pub epoch: u64,
    pub completed: Option<u64>,
    pub dispatches: BTreeMap<String, crate::record::Dispatch>,
    /// Durable child admission evidence, independent of edits and input retirement.
    pub delegated: BTreeSet<crate::record::Dispatch>,
    policy_end: u64,
    policy_turn: u64,
    batch_source: crate::projection::Source,
    /// Original unresolved sends survive authoring independently of active IDs.
    original_children: BTreeMap<(u64, crate::projection::Source, String), OriginalChild>,
    pub messages: Vec<Message>,
    /// Tool declarations required by the active conversation, maintained on edits.
    pub used_mcp: bool,
    pub used_agent: bool,
    /// Typed prompt indices in the active conversation, rebuilt only on an edit.
    pub prompts: Vec<usize>,
    /// Delivery state is independent of the active conversation.
    pub inputs: crate::input::Ledger,
    /// Pending calls mean the process stopped mid-batch; the next turn
    /// records them as interrupted.
    pub transcript: Transcript,
    pub tool_index: usize,
    artifacts: BTreeSet<usize>,
    /// The output each name refers to, by number: set by the newest result
    /// of a call that gave the name, and gone when that call made none.
    /// Edits keep them, as they keep output numbers.
    pub outputs: HashMap<String, usize>,
    pub usage: UsageTotal,
    /// Provider input usage and the projection length it measured. Summary
    /// requests are billed, but never replace this context measurement.
    usage_context: Option<(u64, usize)>,
    /// Cache-refresh billing, kept apart from inference context and speeds.
    pub warming: UsageTotal,
    pub warm_requests: usize,
    /// The newest frame: what requests carry besides the messages.
    pub frame: Option<Frame>,
    pub settings: Option<Settings>,
    /// Turns begun, and whether the last one has no `done` yet.
    pub turns: u64,
    /// When the newest turn began, as its record timed it.
    pub started_ms: Option<u64>,
    pub open: bool,
    /// Metadata validation state, reset at every turn boundary.
    traced: bool,
    /// How the last turn that ended did: its outcome, else its error.
    pub ended: Option<std::result::Result<Outcome, String>>,
    /// The children `agent` calls sent messages, by name.
    pub children: BTreeMap<String, Child>,
    /// The log ended in a line cut short, which the next write drops.
    pub torn: bool,
    /// The newest records, up to the tail limit's messages, when kept; and
    /// how many messages fell out before them.
    pub tail: VecDeque<Record>,
    pub skipped: usize,
    shown: usize,
    /// Even an idle session retains at most REPLAY_LIMIT warm exchanges in its
    /// display tail. Lifetime accounting above always folds every record.
    tail_warms: usize,
    /// Whether `tail` keeps a copy of each record applied.
    pub keep: bool,
    /// Messages the tail keeps; `None` is `REPLAY_LIMIT`, `Some(usize::MAX)`
    /// keeps every message. Warm exchange metadata is capped separately.
    tail_limit: Option<usize>,
    /// What the last policy record allows the next tool result to be.
    expected: HashMap<String, Expected>,
    /// Once results begin, no additional decision may be added to this batch.
    resolving: bool,
    batch_profiles: BTreeMap<String, String>,
}
enum ContextChange {
    Append(crate::projection::Source),
    System(crate::projection::Source),
    Replace(Vec<crate::projection::Source>),
}

pub struct RewindPoint {
    pub to: u64,
    pub source: crate::projection::Source,
}

struct OriginalChild {
    name: String,
    profile: String,
    dispatch: crate::record::Dispatch,
}
/// What the policy record allowed for the next tool result.
#[derive(Clone, Copy)]
enum Expected {
    Execution(usize),
    Skipped(Skip),
}
impl History {
    /// A history whose tail keeps `limit` messages, `None` for the web
    /// replay limit.
    pub fn keeping(limit: Option<usize>) -> Self {
        Self {
            tail_limit: limit,
            ..Self::default()
        }
    }
    /// The messages this tail keeps, as the scan that made it set.
    pub fn limit(&self) -> Option<usize> {
        self.tail_limit
    }
    /// Keep `limit` messages: the first line of a log makes a new history,
    /// which must keep the scan's setting.
    pub fn set_limit(&mut self, limit: Option<usize>) {
        self.tail_limit = limit;
    }
    /// A history of `header` alone: its first frame makes the system
    /// message.
    pub fn new(header: Header) -> Self {
        Self {
            header: Some(header),
            ..Self::default()
        }
    }
    /// The number of the output `name` refers to: for a number, that output;
    /// else the one last saved under the name.
    pub fn output(&self, name: &str) -> Option<usize> {
        if !conversation::number(name) {
            return self.outputs.get(name).copied();
        }
        let number: usize = name.parse().ok()?;
        (self.artifacts.contains(&number) && number.to_string() == name).then_some(number)
    }
    /// Slot reserved by the original allow before any effect. A whole
    /// batch may have issued before its flush-only result suffix was lost.
    /// Authored/edit-only calls have no slot and may claim no artifact.
    pub fn call_artifact(&self, id: &str) -> Option<usize> {
        match self.expected.get(id) {
            Some(Expected::Execution(number)) => Some(*number),
            _ => None,
        }
    }
    /// Reconcile an unresolved original call without authorizing an effect.
    /// Only a durable original allow is possibly issued. A missing decision
    /// is NotRun, never a fictitious interruption or an artifact claim.
    pub fn unfinished(&self, id: &str) -> ToolResult {
        match self.expected.get(id) {
            Some(Expected::Execution(_)) => ToolResult::new(Status::Interrupted),
            Some(Expected::Skipped(skip)) => ToolResult::skipped(*skip),
            None => ToolResult::skipped(Skip::NotRun),
        }
    }
    /// Outstanding original child occurrences, not calls authored by Edit.
    /// The source key remains private; callers receive only bounded request facts.
    pub fn unresolved_children(
        &self,
    ) -> impl Iterator<Item = (&str, &str, &crate::record::Dispatch)> {
        self.original_children
            .values()
            .map(|child| (child.name.as_str(), child.profile.as_str(), &child.dispatch))
    }
    /// An unresolved original allowed child send, addressed by its original
    /// durable batch fence. An Edit clears permission even if it reuses an ID.
    pub fn child_dispatch(&self, id: &str) -> Option<(String, String, crate::record::Dispatch)> {
        self.call_artifact(id)?;
        let Tool::Agent(args) = self.pending(id)?.tool(true, true, true).ok()? else {
            return None;
        };
        let AgentAction::Send { name, profile, .. } = args.action else {
            return None;
        };
        let profile = profile.or_else(|| self.batch_profiles.get(&name).cloned())?;
        let dispatch = crate::record::Dispatch {
            turn: self.policy_turn,
            tool_call_id: id.into(),
            parent_bytes: self.policy_end,
        };
        dispatch.valid().then_some((name, profile, dispatch))
    }
    /// The file in the session's directory that `load` `name` reads: the
    /// output `name` refers to, else the newest file the user attached under
    /// that name.
    pub fn load(&self, name: &str) -> Option<String> {
        let attached = || {
            let mut files = self.messages.iter().rev().flat_map(|m| &m.files);
            files
                .find(|file| file.name.as_deref() == Some(name))
                .map(|file| file.file())
        };
        self.output(name).map(artifact).or_else(attached)
    }
    pub fn header(&self) -> Option<&Header> {
        self.header.as_ref()
    }
    /// The shell its commands run through: one `/shell` recorded after the
    /// header, else the header's.
    pub fn shell(&self) -> Option<&crate::argv::Argv> {
        let recorded = self.settings.as_ref().and_then(|s| s.shell.as_ref());
        recorded.or(self.header.as_ref().map(|header| &header.shell))
    }
    /// Applies a fixture record with a stable synthetic source. Log writers
    /// commit records with their physical source instead.
    pub fn apply(&mut self, record: Record) -> Result<()> {
        self.check(&record)?;
        let end = self
            .source_end
            .checked_add(1)
            .ok_or(Error::new("LogOffsetOverflow"))?;
        let source = crate::projection::Source {
            start: self.source_end,
            end,
            slot: 0,
        };
        self.commit_source(record, source);
        Ok(())
    }
    /// Whether `apply` takes `record`. Changes nothing: a writer checks a
    /// record, writes it, then commits it.
    pub fn check(&self, record: &Record) -> Result<()> {
        if self.header.is_none() {
            return Err(Error::new("InvalidSession"));
        }
        let valid = match record {
            Record::Frame(frame) => frame.valid(),
            // Every other record follows the first frame.
            _ if self.frame.is_none() => false,
            Record::Settings(settings) => settings.valid(),
            Record::Attempt(attempt) => self.open && attempt.valid(),
            Record::Warm(warm) => warm.valid(),
            Record::Diagnostic(diagnostic) => diagnostic.valid(),
            Record::Trace(trace) => self.open && !self.traced && trace.valid(),
            Record::Done {
                outcome,
                error,
                detail,
                at,
                timing,
            } => {
                self.open
                    && outcome.is_some() != error.is_some()
                    && valid_failure(error, detail, at)
                    && timing.valid()
            }
            Record::Child {
                name,
                profile,
                dispatch,
            } => {
                dispatch.as_ref().is_none_or(crate::record::Dispatch::valid)
                    && conversation::child_named(name)
                    && text::valid_label(profile)
                    && (self.children.get(name)).is_none_or(|child| child.profile == *profile)
            }
            _ => true,
        };
        if !valid {
            return Err(Error::new("InvalidRecord"));
        }
        match record {
            Record::Accepted {
                input,
                client,
                id,
                text,
                origin,
                ..
            } => self.inputs.check_accept(*input, client, *id, text, origin),
            Record::Started { inputs, .. } => self.inputs.check_fence(inputs),
            Record::Acked { inputs } => self.inputs.check_ack(inputs),
            Record::Message { message, input } => {
                if let Some(input) = input {
                    let accepted = self
                        .inputs
                        .get(*input)
                        .ok_or_else(|| Error::new("InvalidInputMessage"))?;
                    if !self.open
                        || message.role != Role::User
                        || message.prompt.is_some()
                        || message.content.as_deref() != Some(accepted.text.as_ref())
                    {
                        return Err(Error::new("InvalidInputMessage"));
                    }
                }
                self.check_message(message)
            }
            Record::Policy(policy) => self.check_policy(policy).map(drop),
            Record::Rewind { to } => self.context_at(*to).map(drop),
            Record::Edit {
                messages, frame, ..
            } => {
                if frame.as_ref().is_some_and(|frame| !frame.valid()) {
                    return Err(Error::new("InvalidRecord"));
                }
                self.check_edit(messages).map(drop)
            }
            _ => Ok(()),
        }
    }
    /// Applies a record `check` took; it cannot fail. `check_edit` and `check`
    /// are the only validators that admit an edit; committing one unchecked is
    /// an invariant violation.
    pub fn commit_source(&mut self, record: Record, source: crate::projection::Source) {
        use crate::projection::Display;
        self.source_end = self.source_end.max(source.end);
        self.boundaries.insert(source.end);
        let previous_display = self.display.len();
        let context_change = matches!(&record, Record::Edit { .. } | Record::Rewind { .. });
        let checkpoint = matches!(&record, Record::Message { message, .. }
            if message.role == Role::User || (!self.display_group && message.role == Role::Assistant
                && message.content.as_deref().is_some_and(|text| !text.trim().is_empty())));
        match &record {
            Record::Message { message, .. } if message.role == Role::User => {
                self.display_group = false
            }
            Record::Message { message, .. }
                if !message.tool_calls.is_empty() || message.role == Role::Tool =>
            {
                self.display_group = true
            }
            Record::Attempt(attempt) if attempt.error.is_none() && attempt.thinking().is_some() => {
                self.display_group = true
            }
            _ => {}
        }
        match &record {
            Record::Message { .. } => {
                self.display.push(Display::Message {
                    index: self.messages.len(),
                    source,
                });
                self.sources.push(source);
                self.context
                    .push((source.end, ContextChange::Append(source)));
            }
            Record::Frame(_) => {
                // A private frame moves no display rank, so it moves no order.
                // A multi-part frame read continues from the encoding the
                // owner held when it began; a competing read that displaces
                // that encoding makes the continuation name the frame held
                // now, so such a read fails or shows a frame that is already
                // superseded, never a log that is not.
                if self.messages.is_empty() {
                    self.sources.push(source);
                }
            }
            Record::Edit { messages, .. } => {
                self.order = source.end;
                self.display_group = false;
                self.display.push(Display::Metadata {
                    record: Box::new(crate::wire::Recorded::from_record(&record).unwrap()),
                    source,
                });
                for (slot, entry) in messages.iter().enumerate() {
                    if let Entry::New(message) = entry
                        && message.role != Role::System
                    {
                        self.display.push(Display::Message {
                            index: slot,
                            source: crate::projection::Source {
                                slot: slot as u64,
                                ..source
                            },
                        });
                    }
                }
            }
            Record::Rewind { .. } => {
                self.order = source.end;
                self.display_group = false;
            }
            Record::Policy(_) => {
                self.policy_end = source.end;
                self.policy_turn = self.turns;
            }
            Record::Child {
                name,
                dispatch: Some(dispatch),
                ..
            } => {
                self.dispatches.insert(name.clone(), dispatch.clone());
                self.original_children
                    .retain(|_, child| child.dispatch != *dispatch);
            }
            _ => {}
        }
        if matches!(&record, Record::Done { .. }) {
            self.completed = Some(source.end);
        }
        if !matches!(&record, Record::Message { .. } | Record::Edit { .. })
            && let Some(record) = crate::wire::Recorded::from_record(&record)
        {
            self.display.push(Display::Metadata {
                record: Box::new(record),
                source,
            });
        }
        if !matches!(&record, Record::Warm(_))
            && (self.display.len() != previous_display || matches!(&record, Record::Edit { .. }))
        {
            self.display_end = self.display.len();
        }
        let hidden = matches!(&record, Record::Accepted { .. } | Record::Acked { .. });
        let kept = (self.keep && !hidden).then(|| record.clone());
        match record {
            Record::Accepted {
                input,
                client,
                id,
                text,
                origin,
                ..
            } => {
                if let crate::record::InputOrigin::Parent { dispatch } = &origin {
                    self.delegated.insert(dispatch.clone());
                }
                self.inputs.accept(input, client, id, text, origin);
            }
            Record::Acked { inputs } => {
                for input in inputs {
                    self.inputs.retire(input);
                }
            }
            Record::Message { message, input } => {
                if let Some(input) = input {
                    self.inputs.retire(input);
                }
                let typed = message.typed();
                let assistant = message.role == Role::Assistant;
                self.message(message);
                if typed || (assistant && Transcript::sendable(self.messages[1..].iter()).is_ok()) {
                    self.rewind_points.push(RewindPoint {
                        to: if typed { source.start } else { source.end },
                        source,
                    });
                }
            }
            Record::Policy(policy) => {
                let skip = policy::skip_reason(policy.decision, policy.approval);
                let skip = skip.ok().flatten();
                if let Some(profile) = &policy.agent
                    && let Some(call) = self.pending(&policy.tool_call_id)
                    && let Ok(Tool::Agent(args)) = call.tool(true, true, true)
                    && let AgentAction::Send { name, .. } = args.action
                {
                    self.batch_profiles
                        .entry(name)
                        .or_insert_with(|| profile.clone());
                }
                let expected = match skip {
                    Some(skip) => Expected::Skipped(skip),
                    None => {
                        let number = self.tool_index;
                        self.tool_index += 1;
                        Expected::Execution(number)
                    }
                };
                self.expected.insert(policy.tool_call_id.clone(), expected);
                // Every policy belongs to the same immutable source occurrence.
                // Advance earlier sends to the final whole-batch policy fence.
                for ((turn, source, _), child) in &mut self.original_children {
                    if *turn == self.policy_turn && *source == self.batch_source {
                        child.dispatch.parent_bytes = self.policy_end;
                    }
                }
                if let Some((name, profile, dispatch)) = self.child_dispatch(&policy.tool_call_id) {
                    self.original_children.insert(
                        (self.policy_turn, self.batch_source, policy.tool_call_id),
                        OriginalChild {
                            name,
                            profile,
                            dispatch,
                        },
                    );
                }
            }
            Record::Edit {
                messages, frame, ..
            } => {
                self.edit(messages, source);
                if let Some(frame) = frame {
                    self.archived
                        .insert(self.sources[0], self.messages[0].clone());
                    self.sources[0] = source;
                    self.messages[0] = frame.system();
                    self.frame = Some(frame);
                }
                self.context
                    .push((source.end, ContextChange::Replace(self.sources.clone())));
            }
            Record::Rewind { to } => {
                let sources = self.context_at(to).expect("checked rewind");
                let entries = sources.into_iter().map(Entry::Keep).collect();
                self.edit(entries, source);
                self.context
                    .push((source.end, ContextChange::Replace(self.sources.clone())));
            }
            Record::Frame(frame) => {
                self.usage_context = None;
                match self.messages.first_mut() {
                    Some(system) => {
                        self.archived.insert(self.sources[0], system.clone());
                        self.sources[0] = source;
                        *system = frame.system();
                    }
                    None => self.messages.push(frame.system()),
                }
                self.frame = Some(frame);
                self.context
                    .push((source.end, ContextChange::System(source)));
            }
            Record::Settings(settings) => self.settings = Some(settings),
            // After a crash a turn may begin while the last one never ended.
            Record::Started { at_ms, inputs } => {
                self.inputs.fence(&inputs);
                (self.turns, self.open) = (self.turns + 1, true);
                self.traced = false;
                self.started_ms = Some(at_ms);
            }
            Record::Trace(_) => self.traced = true,
            Record::Diagnostic(_) => {}
            Record::Attempt(attempt) => {
                if !attempt.summary
                    && let Some(usage) = attempt.usage
                {
                    self.usage_context = Some((usage.prompt_tokens, self.messages.len()));
                }
                attempt.count(&mut self.usage);
            }
            Record::Warm(warm) => {
                warm.count(&mut self.warming);
                self.warm_requests += 1;
            }
            Record::Done { outcome, error, .. } => {
                self.open = false;
                self.ended = Some(outcome.ok_or_else(|| error.unwrap_or_default()));
            }
            Record::Child { name, profile, .. } => {
                let child = self
                    .children
                    .entry(name)
                    .or_insert(Child { profile, sent: 0 });
                child.sent += 1;
            }
        }
        let context = if checkpoint || context_change {
            previous_display
        } else {
            self.display_contexts.last().copied().unwrap_or(0)
        };
        self.display_contexts.resize(self.display.len(), context);
        if let Some(record) = kept {
            self.shown += usize::from(matches!(record, Record::Message { .. }));
            self.tail_warms += usize::from(matches!(record, Record::Warm(_)));
            self.tail.push_back(record);
            self.trim_tail();
        }
    }
    /// A source remains readable after it leaves the model context.
    pub fn message_at(&self, source: crate::projection::Source) -> Option<&Message> {
        self.sources
            .iter()
            .position(|current| *current == source)
            .and_then(|index| self.messages.get(index))
            .or_else(|| self.archived.get(&source))
    }
    /// Current provider input usage plus estimated additions since it was
    /// measured. Edits and frames invalidate the measurement, not the bill.
    pub fn context_tokens(&self) -> u64 {
        match self.usage_context {
            Some((tokens, from)) => {
                tokens.saturating_add(crate::compaction::estimate(&self.messages[from..]))
            }
            None => {
                let tools = self.frame.as_ref().map_or(0, crate::compaction::overhead);
                crate::compaction::estimate(&self.messages).saturating_add(tools)
            }
        }
    }

    /// Entries addressing the current model context by immutable source.
    pub fn kept(&self) -> Vec<Entry> {
        self.sources.iter().copied().map(Entry::Keep).collect()
    }

    /// Restore a past context without replaying effects. An incomplete batch
    /// snaps to its last sendable prefix, before its assistant decision.
    pub fn context_at(&self, to: u64) -> Result<Vec<crate::projection::Source>> {
        if !self.boundaries.contains(&to) {
            return Err(Error::new("InvalidRewind"));
        }
        let mut sources = Vec::new();
        for (at, change) in &self.context {
            if *at > to {
                break;
            }
            match change {
                ContextChange::Append(source) => sources.push(*source),
                ContextChange::System(source) => {
                    if sources.is_empty() {
                        sources.push(*source);
                    } else {
                        sources[0] = *source;
                    }
                }
                ContextChange::Replace(replacement) => sources.clone_from(replacement),
            }
        }
        if sources.is_empty() {
            return Err(Error::new("InvalidRewind"));
        }
        let mut transcript = Transcript::default();
        let mut safe = 1;
        for (index, source) in sources.iter().enumerate().skip(1) {
            let message = self
                .message_at(*source)
                .ok_or(Error::new("InvalidRewind"))?;
            transcript.check(message)?;
            transcript.commit(message);
            if transcript.pending().is_empty() {
                safe = index + 1;
            }
        }
        sources.truncate(safe);
        Ok(sources)
    }

    fn trim_tail(&mut self) {
        let message = |record: &Record| matches!(record, Record::Message { .. });
        while self.shown > self.tail_limit.unwrap_or(REPLAY_LIMIT) {
            match self.tail.pop_front() {
                Some(record) if message(&record) => {
                    (self.shown, self.skipped) = (self.shown - 1, self.skipped + 1);
                }
                Some(Record::Warm(_)) => self.tail_warms -= 1,
                Some(_) | None => {}
            }
        }
        while self.tail_warms > REPLAY_LIMIT {
            let first = self
                .tail
                .iter()
                .position(|record| matches!(record, Record::Warm(_)))
                .expect("counted warm record");
            self.tail.remove(first);
            self.tail_warms -= 1;
        }
    }
    fn check_message(&self, message: &Message) -> Result<()> {
        check(message)?;
        if let Some(result) = &message.result {
            let expected = message
                .tool_call_id
                .as_ref()
                .and_then(|id| self.expected.get(id))
                .copied();
            validate_result(result, expected)?;
            let index = result.artifact.as_deref().map(artifact_index);
            if index.is_some_and(|index| match expected {
                Some(Expected::Execution(number)) => index != Some(number),
                _ => true,
            }) {
                return Err(Error::new("InvalidArtifact"));
            }
        }
        // A reply answers something.
        if message.role == Role::Assistant && self.messages.len() == 1 {
            return Err(Error::new("InvalidRecord"));
        }
        self.transcript.check(message)
    }
    fn message(&mut self, message: Message) {
        if message.typed() {
            self.prompts.push(self.messages.len());
        }
        self.used_mcp |= conversation::used(std::slice::from_ref(&message), "mcp");
        self.used_agent |= conversation::used(std::slice::from_ref(&message), "agent");
        let artifact = message
            .result
            .as_ref()
            .and_then(|result| result.artifact.as_deref())
            .and_then(artifact_index);
        let named = (message.tool_call_id.as_deref())
            .and_then(|id| self.pending(id))
            .and_then(Call::store);
        if message.role == Role::Assistant && !message.tool_calls.is_empty() {
            self.batch_source = self.sources.last().copied().unwrap_or_default();
            self.resolving = false;
            self.expected.clear();
            self.batch_profiles.clear();
        }
        self.transcript.commit(&message);
        if message.role == Role::Tool {
            self.resolving = true;
            if let Some(id) = &message.tool_call_id {
                self.expected.remove(id);
                self.original_children
                    .remove(&(self.policy_turn, self.batch_source, id.clone()));
            }
        }
        if let Some(number) = artifact {
            self.artifacts.insert(number);
        }
        match (named, artifact) {
            (Some(name), Some(number)) => _ = self.outputs.insert(name, number),
            (Some(name), None) => _ = self.outputs.remove(&name),
            (None, _) => {}
        }
        self.messages.push(message);
    }
    fn check_policy(&self, policy: &PolicyRecord) -> Result<()> {
        let invalid = || Error::new("InvalidRecord");
        let id = &policy.tool_call_id;
        if self.resolving || self.expected.contains_key(id) || self.tool_index == usize::MAX {
            return Err(invalid());
        }
        let call = self.pending(id).ok_or_else(invalid)?;
        let tool = (call.tool(true, true, true)).map_err(|_| Error::new("InvalidToolArguments"))?;
        let same = match tool {
            Tool::Shell(args) => {
                policy.mcp.is_none() && policy.agent.is_none() && policy.command == args.command
            }
            Tool::Agent(args) => {
                let sends = matches!(args.action, AgentAction::Send { .. });
                // A known child's message may leave its profile out.
                let profile = match args.action {
                    AgentAction::Send { name, profile, .. } => profile
                        .or_else(|| self.children.get(&name).map(|c| c.profile.clone()))
                        .or_else(|| self.batch_profiles.get(&name).cloned()),
                    AgentAction::Wait { .. } | AgentAction::Stop { .. } => None,
                };
                policy.command.is_none()
                    && policy.mcp.is_none()
                    && policy.agent == profile
                    && (!sends || profile.is_some() || policy.decision.is_none())
            }
            Tool::Mcp(args) => {
                let McpArguments {
                    server,
                    tool,
                    arguments,
                    load,
                    ..
                } = args;
                let mcp = McpRecord {
                    server,
                    tool,
                    arguments,
                    load,
                };

                policy.command.is_none() && policy.agent.is_none() && policy.mcp == Some(mcp)
            }
        };
        if !same {
            return Err(invalid());
        }
        let rules = 1..=policy::RULES as u32;
        if policy
            .rule
            .is_some_and(|rule| !rules.contains(&rule) || policy.decision.is_none())
            || (policy.why.as_deref())
                .is_some_and(|why| !text::valid(why, WHY_LIMIT) || policy.decision.is_none())
        {
            return Err(invalid());
        }
        policy::skip_reason(policy.decision, policy.approval).map(drop)
    }
    fn pending(&self, id: &str) -> Option<&Call> {
        let pending = self.transcript.pending();
        if !pending.iter().any(|pending| pending == id) {
            return None;
        }
        // Pending calls always belong to the latest assistant message.
        (self.messages.iter().rev())
            .find(|m| m.role == Role::Assistant)
            .and_then(|m| m.tool_calls.iter().find(|c| c.id == id))
    }
    /// Replace authored context without issuing or balancing calls. Keep
    /// retains an exact occurrence; New never inherits execution permission.
    /// Artifact numbers, delivery state and actual spending stay independent.
    fn check_edit(&self, entries: &[Entry]) -> Result<Transcript> {
        let messages = self.resolve_edit(entries)?;
        Transcript::authored(messages[1..].iter().copied())
    }
    /// Resolve and check every entry, retaining the system message at index 0.
    /// The per-entry checks are the load path's, which stays lenient about
    /// call balance so older logs still open.
    fn resolve_edit<'a>(&'a self, entries: &'a [Entry]) -> Result<Vec<&'a Message>> {
        let invalid = || Error::new("InvalidRecord");
        let mut messages = Vec::with_capacity(entries.len());
        let mut kept = BTreeSet::new();
        for entry in entries {
            let message = match entry {
                Entry::Keep(source) if kept.insert(*source) => {
                    self.message_at(*source).ok_or_else(invalid)?
                }
                Entry::Keep(_) => return Err(invalid()),
                Entry::New(message) => {
                    check(message)?;
                    let result = message.result.as_ref();
                    if result.is_some_and(|r| !self.retained_result(message) && !self.edited(r)) {
                        return Err(Error::new("InvalidToolResult"));
                    }
                    message
                }
            };
            let first = messages.is_empty();
            if first != (message.role == Role::System) {
                return Err(invalid());
            }
            messages.push(message);
        }
        if messages.is_empty() {
            return Err(invalid());
        }
        Ok(messages)
    }
    /// Refuse an edit that would turn a sendable history into an unsendable
    /// one. A history that is already unsendable may be repaired in part.
    pub fn check_sendable(&self, entries: &[Entry]) -> Result<()> {
        let messages = self.resolve_edit(entries)?;
        let current = self
            .messages
            .get(1..)
            .is_some_and(|current| Transcript::sendable(current.iter()).is_ok());
        if current {
            Transcript::sendable(messages[1..].iter().copied())?;
        }
        Ok(())
    }
    fn edit(&mut self, entries: Vec<Entry>, source: crate::projection::Source) {
        let transcript = match self.check_edit(&entries) {
            Ok(transcript) => transcript,
            Err(_) => unreachable!("commit follows check"),
        };
        let mut available = std::mem::take(&mut self.archived);
        available.extend(
            std::mem::take(&mut self.sources)
                .into_iter()
                .zip(std::mem::take(&mut self.messages)),
        );
        for (slot, entry) in entries.into_iter().enumerate() {
            let (message, origin) = match entry {
                Entry::Keep(origin) => (available.remove(&origin).expect("checked source"), origin),
                Entry::New(message) => (
                    *message,
                    crate::projection::Source {
                        slot: slot as u64,
                        ..source
                    },
                ),
            };
            self.messages.push(message);
            self.sources.push(origin);
        }
        self.archived = available;
        self.prompts = self
            .messages
            .iter()
            .enumerate()
            .filter_map(|(n, m)| m.typed().then_some(n))
            .collect();
        self.used_mcp = conversation::used(&self.messages, "mcp");
        self.used_agent = conversation::used(&self.messages, "agent");
        self.transcript = transcript;
        self.expected.clear();
        self.resolving = false;
        self.batch_source = Default::default();
        self.batch_profiles.clear();
        self.usage.last = None;
        self.usage_context = None;
    }
    /// Retaining a factual result in authored context needs its original ID
    /// AND envelope, not a matching value attached to a different call. This
    /// grants no execution permission: Edit always clears `expected`.
    fn retained_result(&self, message: &Message) -> bool {
        self.messages.iter().any(|old| {
            old.role == Role::Tool
                && old.tool_call_id == message.tool_call_id
                && old.result == message.result
        })
    }
    /// A result the user wrote: nothing but an existing artifact.
    fn edited(&self, result: &ToolResult) -> bool {
        let artifact = result.artifact.as_deref().map(artifact_index);
        result.status == Status::Edited
            && result.reason.is_none()
            && result.exit_code.is_none()
            && result.signal.is_none()
            && result.output_bytes == 0
            && result.error.is_none()
            && artifact.is_none_or(|n| n.is_some_and(|n| self.artifacts.contains(&n)))
    }
}

/// Checks a message on its own; the transcript checks its place.
fn check(message: &Message) -> Result<()> {
    let content = message.content.as_deref();
    if content.is_some_and(|s| s.len() > conversation::TEXT_LIMIT) {
        return Err(Error::new("InvalidRecord"));
    }
    wire::check(message)?;
    let valid = match message.role {
        Role::System => false,
        Role::User => content.is_some_and(|s| {
            (!s.is_empty() || !message.files.is_empty()) && s.len() <= PROMPT_LIMIT
        }),
        Role::Assistant => true,
        Role::Tool => message.result.is_some(),
    };
    // A state says where it came from, as a frame does.
    let origin = (message.provider_state.as_ref()).is_none_or(|state| {
        Url::endpoint(&state.endpoint).is_ok() && text::valid(&state.model, 256)
    });
    if valid && origin {
        Ok(())
    } else {
        Err(Error::new("InvalidRecord"))
    }
}
/// Without an original policy a call is invalid or NotRun. Only an allow
/// can justify Interrupted and its reserved artifact after a crash.
fn validate_result(result: &ToolResult, expected: Option<Expected>) -> Result<()> {
    let (status, code, signal) = (result.status, result.exit_code, result.signal);
    let quiet = code.is_none() && signal.is_none() && result.output_bytes == 0;
    let error = result.error.as_deref();
    let ran = result.artifact.is_some()
        && result.output_bytes <= conversation::OUTPUT_LIMIT
        && !(code.is_some() && signal.is_some())
        && (status != Status::Exited || code.is_some())
        && (status != Status::Signaled || signal.is_some());
    let valid = match (status, result.reason, expected) {
        (Status::Skipped, Some(Skip::Invalid), None | Some(Expected::Execution(_))) => {
            quiet
                && result.artifact.is_none()
                && error.is_some_and(|e| text::valid(e, REASON_LIMIT))
        }
        (Status::Interrupted, None, Some(Expected::Execution(_))) => quiet && error.is_none(),
        (Status::Skipped, Some(Skip::NotRun), None) => {
            quiet && result.artifact.is_none() && error.is_none()
        }
        (Status::Skipped, Some(Skip::NotRun), Some(Expected::Execution(_))) => {
            quiet && result.artifact.is_none() && error.is_none()
        }
        // Only a deny says why: its program's reason.
        (Status::Skipped, Some(reason), Some(Expected::Skipped(skip))) => {
            reason == skip
                && quiet
                && result.artifact.is_none()
                && error.is_none_or(|e| reason == Skip::Denied && text::valid(e, REASON_LIMIT))
        }
        // The executor's own failure ran the call; the harness's came first.
        (Status::Failed, None, Some(Expected::Execution(_))) => match error {
            Some(SPAWN_FAILED | CAPTURE_FAILED | CLEANUP_FAILED | SERVER_FAILED) => ran,
            _ => quiet && error.is_some_and(|e| text::valid(e, 256)),
        },
        (Status::Limit, None, Some(Expected::Execution(_))) => {
            ran && matches!(error, Some("OutputLimit" | "FileLimit"))
        }
        (
            Status::Exited | Status::Signaled | Status::Timeout | Status::Cancelled,
            None,
            Some(Expected::Execution(_)),
        ) => {
            // A view call that succeeded may say why it gave no file.
            let fine = status == Status::Exited && code == Some(0);
            ran && error.is_none_or(|e| fine && text::valid(e, REASON_LIMIT))
        }
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(Error::new("InvalidToolResult"))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::record::{Attempt, Warm};
    use crate::usage::{Rate, Speed, Usage};
    use serde_json::{Value, json};

    #[test]
    fn rewind_restores_context_before_at_and_after_two_compactions() {
        let mut history = framed("rules");
        let mut points = Vec::new();
        for turn in 0..2 {
            let before = history.sources.clone();
            history.apply(say("user", &format!("goal-{turn}"))).unwrap();
            let prompt = *history.sources.last().unwrap();
            points.push((prompt.start, before));
            history.apply(say("assistant", "work")).unwrap();
            points.push((history.source_end, history.sources.clone()));
            let system = history.sources[0];
            history
                .apply(Record::Edit {
                    kind: crate::record::EditKind::Compaction,
                    tokens: None,
                    frame: None,
                    messages: vec![
                        Entry::Keep(system),
                        Entry::New(Box::new(Message::text(
                            Role::Assistant,
                            "checkpoint".into(),
                        ))),
                    ],
                })
                .unwrap();
            points.push((history.source_end, history.sources.clone()));
        }
        assert_eq!(history.rewind_points.len(), 4);
        let rows = history.display.len();
        for (to, expected) in points {
            history.apply(Record::Rewind { to }).unwrap();
            assert_eq!(history.sources, expected);
            assert!(history.expected.is_empty());
        }
        assert_eq!(history.display.len(), rows + 6);
        let first_user = history.rewind_points[0].source;
        let system = history.sources[0];
        history
            .apply(Record::Edit {
                kind: crate::record::EditKind::Manual,
                tokens: None,
                frame: None,
                messages: vec![Entry::Keep(system), Entry::Keep(first_user)],
            })
            .unwrap();
        assert_eq!(history.messages[1].content.as_deref(), Some("goal-0"));
    }

    #[test]
    fn rewind_inside_a_tool_batch_snaps_before_its_decision() {
        let mut history = framed("rules");
        history.apply(say("user", "work")).unwrap();
        let before = history.sources.clone();
        let mut assistant = Message::text(Role::Assistant, String::new());
        assistant
            .tool_calls
            .push(Call::shell("one".into(), "{}".into()));
        assistant
            .tool_calls
            .push(Call::shell("two".into(), "{}".into()));
        history
            .apply(Record::Message {
                input: None,
                message: assistant,
            })
            .unwrap();
        let inside = history.source_end;
        let result = Message::tool(
            "one".into(),
            ToolResult::skipped(Skip::NotRun),
            "not run".into(),
        );
        history
            .apply(Record::Message {
                input: None,
                message: result,
            })
            .unwrap();
        let partial = history.source_end;
        for to in [inside, partial] {
            history.apply(Record::Rewind { to }).unwrap();
            assert_eq!(history.sources, before);
            assert!(history.transcript.pending().is_empty());
            assert!(history.expected.is_empty());
        }
        assert_eq!(history.rewind_points.len(), 1);
        assert_eq!(history.display.len(), 5);
    }

    #[test]
    fn only_an_edit_moves_the_order() {
        let mut history = framed("rules");
        let frame = Record::Frame(history.frame.clone().unwrap());
        let source = |start, end| crate::projection::Source {
            start,
            end,
            slot: 0,
        };
        let before = history.order;
        history.commit_source(frame, source(10, 20));
        assert_eq!(history.order, before, "a frame moves no order");
        history.commit_source(
            Record::Edit {
                kind: crate::record::EditKind::Manual,
                tokens: None,
                frame: None,
                messages: vec![Entry::Keep(history.sources[0])],
            },
            source(20, 30),
        );
        assert_eq!(history.order, 30, "an edit's own end is the order");
    }

    pub(crate) fn log<T: serde::de::DeserializeOwned>(value: Value) -> T {
        serde_json::from_value(value).unwrap()
    }
    fn say(role: &str, text: &str) -> Record {
        log(json!({"type":"message","message":{"role":role,"content":text}}))
    }
    fn apply(history: &mut History, records: Value) {
        for value in records.as_array().unwrap() {
            let record = fixture_record(history, value.clone());
            history.apply(record).unwrap();
        }
    }
    pub(crate) fn fixture_record(history: &History, mut value: Value) -> Record {
        if value["type"] == "edit" {
            value["kind"] = json!("manual");
            for entry in value["messages"].as_array_mut().unwrap() {
                if let Some(index) = entry.as_u64() {
                    *entry = json!(history.sources[index as usize]);
                }
            }
        }
        log(value)
    }
    pub(crate) fn framed(instructions: &str) -> History {
        let shell = vec!["/bin/sh".into(), "-c".into()].try_into().unwrap();
        let mut history = History::new(Header {
            shell,
            created_ms: 0,
        });
        history.keep = true;
        apply(
            &mut history,
            json!([{"type":"frame","endpoint":"http://127.0.0.1:1/model","wire":"chat_completions",
                "model":"fixture","instructions":instructions,"tools":[]}]),
        );
        history
    }
    fn warming_history() -> History {
        framed("instructions")
    }
    fn warm(phase: &str) -> Warm {
        log(
            json!({"at_ms":5,"phase":phase,"source":1,"exchange":{"attempt":1,"http_status":200,
            "error":"EmptyResponse","bytes":0,"ms":0,"body_sha256":"0123456789abcdef",
            "usage":{"prompt_tokens":10,"completion_tokens":1,"cost":0.125}}}),
        )
    }

    #[test]
    fn delegated_evidence_survives_consumption_and_an_authored_rebinding() {
        let mut history = warming_history();
        let dispatch = json!({"turn":7,"tool_call_id":"original","parent_bytes":876});
        apply(
            &mut history,
            json!([
                {"type":"accepted","input":1,"client":"0000000000000001","id":1,"text":"delegated",
                    "at_ms":0,"origin":{"kind":"parent","dispatch":dispatch}},
                {"type":"started","inputs":[1],"at_ms":0},
                {"type":"message","input":1,"message":{"role":"user","content":"delegated"}},
                {"type":"edit","messages":[0,{"role":"user","content":"authored"}]},
            ]),
        );
        assert!(history.inputs.pending().next().is_none());
        let mut dispatch: crate::record::Dispatch = log(dispatch);
        assert!(history.delegated.contains(&dispatch));
        dispatch.parent_bytes = 877;
        assert!(!history.delegated.contains(&dispatch));
        assert_eq!(history.tool_index, 0);
    }

    #[test]
    fn batch_profile_resolution_is_first_wins_without_weakening_policy_equality() {
        let mut history = warming_history();
        let call = |id: &str, profile: Option<&str>| {
            let mut arguments = json!({"name":"w","prompt":"work"});
            if let Some(profile) = profile {
                arguments["profile"] = json!(profile);
            }
            json!({"id":id,"type":"function","function":{"name":"agent","arguments":arguments.to_string()}})
        };
        let calls = [
            call("one", Some("A")),
            call("two", Some("B")),
            call("three", None),
        ];
        apply(
            &mut history,
            json!([{"type":"message","message":{"role":"user","content":"work"}},
                {"type":"message","message":{"role":"assistant","content":"","tool_calls":calls}}]),
        );
        let policy = |id: &str, profile: &str| -> Record {
            log(
                json!({"type":"policy","tool_call_id":id,"agent":profile,"decision":"allow","approval":null}),
            )
        };
        history.apply(policy("one", "A")).unwrap();
        history.apply(policy("two", "B")).unwrap();
        let mismatch = history.check(&policy("three", "B"));
        assert_eq!(mismatch.unwrap_err().name(), "InvalidRecord");
        history.apply(policy("three", "A")).unwrap();
        assert!(history.children.is_empty(), "policy is not child creation");
    }

    #[test]
    fn warming_is_metadata_inside_and_outside_a_turn_and_survives_edits() {
        let mut history = warming_history();
        let messages = history.messages.clone();
        let frame = history.frame.clone();
        history.apply(Record::Warm(warm("idle"))).unwrap();
        assert!(!history.open);
        assert_eq!(history.turns, 0);
        apply(&mut history, json!([{"type":"started","at_ms":8}]));
        let mut inference = warm("streaming").exchange;
        inference.error = None;
        history.apply(Record::Attempt(inference)).unwrap();
        let usage = history.usage.clone();
        history.apply(Record::Warm(warm("streaming"))).unwrap();
        assert!(history.open);
        assert_eq!(history.started_ms, Some(8));
        assert_eq!(history.usage, usage);
        let done = Record::done(&Ok(Outcome::Completed), 1);
        history.apply(done).unwrap();
        history.apply(Record::Warm(warm("idle"))).unwrap();
        assert_eq!(history.messages, messages);
        assert_eq!(history.frame, frame);
        assert_eq!(history.tool_index, 0);
        assert!(history.transcript.pending().is_empty());
        assert_eq!(history.turns, 1);
        assert!(!history.open);
        assert_eq!(history.ended, Some(Ok(Outcome::Completed)));
        let warmed = |history: &History| {
            assert_eq!(history.warm_requests, 3);
            assert_eq!(history.warming.cost_usd, 0.375);
        };
        warmed(&history);
        history.apply(say("user", "prompt")).unwrap();
        apply(&mut history, json!([{"type":"edit","messages":[0,1]}]));
        warmed(&history);
        let warm = |record: &Record| matches!(record, Record::Warm(_));
        assert!(history.tail.iter().any(warm));
    }

    #[test]
    fn warming_requires_a_frame_and_valid_metadata_without_mutating_on_failure() {
        let mut history = warming_history();
        let frame = history.frame.take().unwrap();
        let record = warm("idle");
        assert!(history.apply(Record::Warm(record.clone())).is_err());
        history.frame = Some(frame);
        let mut invalid = record;
        invalid.exchange.attempt = 0;
        assert!(history.apply(Record::Warm(invalid)).is_err());
        assert_eq!(history.warm_requests, 0);
        assert_eq!(history.warming, UsageTotal::default());
    }

    #[test]
    fn idle_warm_tail_is_bounded_without_trimming_messages_or_lifetime_usage() {
        let mut history = warming_history();
        history.tail_limit = Some(usize::MAX);
        history.apply(say("user", "keep me")).unwrap();
        for at_ms in 0..(REPLAY_LIMIT as u64 + 3) {
            let mut warm = warm("idle");
            warm.at_ms = at_ms;
            history.apply(Record::Warm(warm)).unwrap();
        }
        assert_eq!(history.warm_requests, REPLAY_LIMIT + 3);
        assert_eq!(history.warming.prompt, (REPLAY_LIMIT as u64 + 3) * 10);
        assert_eq!(history.tail_warms, REPLAY_LIMIT);
        assert_eq!(history.tail.len(), REPLAY_LIMIT + 2);
        assert_eq!(history.skipped, 0);
        let third = history.tail.get(2);
        assert!(matches!(third, Some(Record::Warm(Warm { at_ms: 3, .. }))));
        history.tail_limit = Some(0);
        history.trim_tail();
        assert_eq!(history.tail_warms, REPLAY_LIMIT);
        assert_eq!(history.skipped, 1);
    }

    #[test]
    fn edits_preserve_the_chronological_display_tail() {
        let mut history = framed("instructions\n");
        history.tail_limit = Some(usize::MAX);
        for (role, text) in [
            ("user", "one"),
            ("assistant", "a1"),
            ("user", "two"),
            ("assistant", "a2"),
        ] {
            history.apply(say(role, text)).unwrap();
        }
        assert_eq!(history.tail.len(), 5);
        apply(&mut history, json!([{"type":"edit","messages":[0,1,2]}]));
        assert_eq!(history.messages.len(), 3);
        let text = |record: &Record| match record {
            Record::Message { message, .. } => message.content.clone(),
            _ => None,
        };
        let shown: Vec<String> = history.tail.iter().filter_map(text).collect();
        assert_eq!(shown, ["one", "a1", "two", "a2"]);
        assert_eq!(history.display.len(), 5);
        for item in &history.display {
            if let crate::projection::Display::Message { source, .. } = item {
                assert!(history.message_at(*source).is_some());
            }
        }
        assert_eq!(history.skipped, 0);
    }

    #[test]
    fn completion_outcomes_keep_their_persisted_spellings() {
        for (outcome, encoded) in [
            (Outcome::Completed, "\"completed\""),
            (Outcome::ApprovalRequired, "\"approval_required\""),
        ] {
            assert_eq!(serde_json::to_string(&outcome).unwrap(), encoded);
            assert_eq!(serde_json::from_str::<Outcome>(encoded).unwrap(), outcome);
        }
        assert!(serde_json::from_str::<Outcome>("\"unknown\"").is_err());
    }

    #[test]
    fn canonical_attempt_usage_rejects_unknown_fields() {
        let usage = Usage::parse(&json!({"prompt_tokens": 3, "completion_tokens": 2})).unwrap();
        let attempt = Attempt {
            attempt: 1,
            http_status: 200,
            usage: Some(usage),
            body_sha256: "0123456789abcdef".into(),
            ..Attempt::default()
        };
        assert!(attempt.valid());
        let mut record = serde_json::to_value(Record::Attempt(attempt)).unwrap();
        assert!(serde_json::from_value::<Record>(record.clone()).is_ok());
        record["usage"]["unexpected"] = json!({"nested": true});
        assert!(serde_json::from_value::<Record>(record.clone()).is_err());
        // Provider parsing deliberately accepts fields outside canonical Usage.
        assert_eq!(Usage::parse(&record["usage"]).unwrap(), usage);
    }

    #[test]
    fn done_carries_a_required_completion_time_and_a_checked_partition() {
        let result = Ok(Outcome::Completed);
        let record = Record::done(&result, 50);
        let Record::Done { timing, .. } = &record else {
            unreachable!()
        };
        assert_eq!(timing.total_ms, 50);
        assert_eq!(timing.ended_unix_ms, 0);
        assert!(timing.valid());
        let mut encoded = serde_json::to_value(record).unwrap();
        assert!(encoded.get("ms").is_none());
        encoded["ended_unix_ms"] = json!(123);
        let read = serde_json::from_value::<Record>(encoded).unwrap();
        assert!(matches!(read, Record::Done { timing, .. } if timing.ended_unix_ms == 123));
    }

    #[test]
    fn an_edit_may_not_make_a_sendable_history_unsendable() {
        let mut history = warming_history();
        apply(
            &mut history,
            json!([
                {"type":"message","message":{"role":"user","content":"first"}},
                {"type":"message","message":{"role":"assistant","content":"second"}},
            ]),
        );
        let base = vec![
            Entry::Keep(history.sources[0]),
            Entry::Keep(history.sources[1]),
            Entry::Keep(history.sources[2]),
        ];
        assert!(history.check_sendable(&base).is_ok());

        let mut call = Message::text(Role::Assistant, String::new());
        call.tool_calls
            .push(Call::shell("pending".into(), "{}".into()));
        let trailing = vec![
            Entry::Keep(history.sources[0]),
            Entry::Keep(history.sources[1]),
            Entry::Keep(history.sources[2]),
            Entry::New(Box::new(call)),
        ];
        assert!(
            history.check_edit(&trailing).is_ok(),
            "the load path stays lenient"
        );
        assert_eq!(
            history.check_sendable(&trailing).unwrap_err().name(),
            "InvalidTranscript"
        );

        let ghost = log::<Message>(json!({"role":"tool","content":"out",
            "tool_call_id":"ghost","result":{"status":"edited"}}));
        let result = vec![
            Entry::Keep(history.sources[0]),
            Entry::Keep(history.sources[1]),
            Entry::Keep(history.sources[2]),
            Entry::New(Box::new(ghost)),
        ];
        assert!(history.check_edit(&result).is_ok());
        assert_eq!(
            history.check_sendable(&result).unwrap_err().name(),
            "UnexpectedToolResult"
        );

        assert_eq!(
            history.check_edit(&[]).err().unwrap().name(),
            "InvalidRecord"
        );
        assert_eq!(
            history.check_sendable(&[]).unwrap_err().name(),
            "InvalidRecord"
        );
    }

    #[test]
    fn an_edit_may_repair_an_unsendable_history_in_part() {
        let mut history = warming_history();
        apply(
            &mut history,
            json!([
                {"type":"message","message":{"role":"user","content":"first"}},
                {"type":"message","message":{"role":"assistant","content":"","tool_calls":[
                    {"id":"pending","type":"function","function":{"name":"shell","arguments":"{}"}}
                ]}},
            ]),
        );
        let still = vec![
            Entry::Keep(history.sources[0]),
            Entry::Keep(history.sources[1]),
            Entry::Keep(history.sources[2]),
        ];
        assert!(history.check_sendable(&still).is_ok(), "damage may stay");
        let repaired = vec![
            Entry::Keep(history.sources[0]),
            Entry::Keep(history.sources[1]),
        ];
        assert!(
            history.check_sendable(&repaired).is_ok(),
            "a partial repair is not trapped"
        );
    }

    #[test]
    fn a_checked_edit_commits_the_same_transcript() {
        let mut history = warming_history();
        apply(
            &mut history,
            json!([
                {"type":"message","message":{"role":"user","content":"first"}},
                {"type":"message","message":{"role":"assistant","content":"second"}},
            ]),
        );
        let entries = vec![
            Entry::Keep(history.sources[0]),
            Entry::New(log(json!({"role":"assistant","content":"edited"}))),
        ];
        let expected = history.check_edit(&entries).unwrap();
        history.edit(
            entries,
            crate::projection::Source {
                start: 100,
                end: 101,
                slot: 0,
            },
        );
        assert_eq!(history.transcript.pending(), expected.pending());
        assert_eq!(history.messages.len(), 2);
        assert_eq!(history.messages[1].content.as_deref(), Some("edited"));
    }

    #[test]
    #[should_panic(expected = "commit follows check")]
    fn an_unchecked_edit_is_an_invariant_violation() {
        let mut history = History::default();
        history.edit(
            vec![Entry::New(log(
                json!({"role":"user","content":"no system first"}),
            ))],
            crate::projection::Source::default(),
        );
    }

    #[test]
    fn decode_is_measured_over_the_output_that_was_timed() {
        let usage = |completion_tokens: u64, reasoning_tokens: Option<u64>| -> Usage {
            log(
                json!({"prompt_tokens":10,"completion_tokens":completion_tokens,
                "reasoning_tokens":reasoning_tokens}),
            )
        };
        let attempt = |usage, output_ms, answer_ms, timings| Attempt {
            usage: Some(usage),
            output_ms,
            answer_ms,
            timings,
            ..Attempt::default()
        };
        let (output, answer) = (Some([0, 3000]), Some([2000, 3000]));
        let decode = |usage| attempt(usage, output, answer, None).speed().decode;
        let rate = |tokens, ms| {
            let measured = true;
            Some(Rate {
                tokens,
                ms,
                measured,
            })
        };
        let streamed = decode(usage(101, None));
        assert_eq!(streamed, rate(100, 3000), "reasoning streamed");
        let apart = decode(usage(101, Some(40)));
        assert_eq!(apart, rate(60, 1000), "reasoning apart");
        let burst = attempt(usage(101, None), Some([0, 300]), Some([200, 300]), None);
        assert_eq!(burst.speed().decode, None, "a burst is timed by buffering");
        assert_eq!(decode(usage(1, None)), None, "one token leaves no interval");
        let server = Speed {
            encode: Some(Rate::default()),
            decode: Some(Rate::default()),
        };
        let timed = attempt(usage(101, None), output, answer, Some(server));
        assert_eq!(timed.speed(), server, "the server's wins");
        let untimed = attempt(usage(101, None), None, None, None);
        assert_eq!(untimed.speed().decode, None);
    }
}
