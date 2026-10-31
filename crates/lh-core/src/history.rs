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
use std::collections::{BTreeMap, HashMap, VecDeque};

use crate::record::{
    Child, Entry, Frame, Header, McpRecord, Outcome, PolicyRecord, REPLAY_LIMIT, Record, Settings,
    WHY_LIMIT,
};

/// The conversation a log holds: its records applied in order.
#[derive(Default)]
pub struct History {
    header: Option<Header>,
    pub messages: Vec<Message>,
    /// Pending calls mean the process stopped mid-batch; the next turn
    /// records them as interrupted.
    pub transcript: Transcript,
    pub tool_index: usize,
    /// The output each name refers to, by number: set by the newest result
    /// of a call that gave the name, and gone when that call made none.
    /// Edits keep them, as they keep output numbers.
    pub outputs: HashMap<String, usize>,
    pub usage: UsageTotal,
    /// Cache-refresh billing, kept apart from inference context and speeds.
    pub warming: UsageTotal,
    pub warm_requests: usize,
    /// The newest frame: what requests carry besides the messages.
    pub frame: Option<Frame>,
    /// The newest settings, if any were recorded.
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
    expected: Option<Expected>,
}
/// What the policy record allowed for the next tool result.
#[derive(Clone, Copy)]
enum Expected {
    Execution,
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
        (number < self.tool_index && number.to_string() == name).then_some(number)
    }
    /// The file in the session's directory that `input` `name` reads: the
    /// output `name` refers to, else the newest file the user attached under
    /// that name.
    pub fn input(&self, name: &str) -> Option<String> {
        let attached = || {
            let mut files = self.messages.iter().rev().flat_map(|m| &m.files);
            files
                .find(|file| file.name.as_deref() == Some(name))
                .map(|file| file.file())
        };
        self.output(name).map(artifact).or_else(attached)
    }
    /// The session record: where its commands run.
    pub fn header(&self) -> Option<&Header> {
        self.header.as_ref()
    }
    /// Applies one record, or fails and changes nothing.
    pub fn apply(&mut self, record: Record) -> Result<()> {
        self.check(&record)?;
        self.commit(record);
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
            Record::Trace(trace) => self.open && !self.traced && trace.valid(),
            Record::Done {
                outcome,
                error,
                detail,
                at,
                ..
            } => {
                self.open
                    && outcome.is_some() != error.is_some()
                    && valid_failure(error, detail, at)
            }
            Record::Child { name, profile } => {
                conversation::child_named(name)
                    && text::valid_label(profile)
                    && (self.children.get(name)).is_none_or(|child| child.profile == *profile)
            }
            _ => true,
        };
        if !valid {
            return Err(Error::new("InvalidRecord"));
        }
        match record {
            Record::Message { message } => self.check_message(message),
            Record::Policy(policy) => self.check_policy(policy).map(drop),
            Record::Edit { messages } => self.check_edit(messages).map(drop),
            _ => Ok(()),
        }
    }
    /// Applies a record `check` took; it cannot fail.
    pub fn commit(&mut self, record: Record) {
        let kept = self.keep.then(|| record.clone());
        let mut edited = false;
        match record {
            Record::Message { message } => self.message(message),
            Record::Policy(policy) => {
                let skip = policy::skip_reason(policy.decision, policy.approval);
                let skip = skip.ok().flatten();
                self.expected = Some(skip.map_or(Expected::Execution, Expected::Skipped));
            }
            Record::Edit { messages } => {
                self.edit(messages);
                edited = true;
            }
            Record::Frame(frame) => {
                match self.messages.first_mut() {
                    Some(system) => *system = frame.system(),
                    None => self.messages.push(frame.system()),
                }
                self.frame = Some(frame);
            }
            Record::Settings(settings) => self.settings = Some(settings),
            // After a crash a turn may begin while the last one never ended.
            Record::Started { at_ms } => {
                (self.turns, self.open) = (self.turns + 1, true);
                self.traced = false;
                self.started_ms = Some(at_ms);
            }
            Record::Trace(_) => self.traced = true,
            Record::Attempt(attempt) => attempt.count(&mut self.usage),
            Record::Warm(warm) => {
                warm.count(&mut self.warming);
                self.warm_requests += 1;
            }
            Record::Done { outcome, error, .. } => {
                self.open = false;
                self.ended = Some(outcome.ok_or_else(|| error.unwrap_or_default()));
            }
            Record::Child { name, profile } => {
                let child = self
                    .children
                    .entry(name)
                    .or_insert(Child { profile, sent: 0 });
                child.sent += 1;
            }
        }
        if let Some(record) = kept {
            if edited {
                self.rebuild_tail();
            } else {
                let message = |record: &Record| matches!(record, Record::Message { .. });
                self.shown += message(&record) as usize;
                self.tail_warms += matches!(record, Record::Warm(_)) as usize;
                self.tail.push_back(record);
                self.trim_tail();
            }
        }
    }
    /// An edit replaces the conversation; the records of what it dropped
    /// must not be shown again. Keep one message record per message it left,
    /// oldest first, within the tail limit.
    fn rebuild_tail(&mut self) {
        self.tail.clear();
        self.tail_warms = 0;
        self.shown = self.messages.len();
        self.skipped = 0;
        self.tail.extend(
            self.messages
                .iter()
                .cloned()
                .map(|message| Record::Message { message }),
        );
        self.trim_tail();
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
            validate_result(result, self.expected)?;
            let index = result.artifact.as_deref().map(artifact_index);
            if index.is_some_and(|index| index != Some(self.tool_index)) {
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
        let artifact = (message.result.as_ref()).is_some_and(|result| result.artifact.is_some());
        let named = (message.tool_call_id.as_deref())
            .and_then(|id| self.pending(id))
            .and_then(Call::output);
        self.transcript.commit(&message);
        if message.role == Role::Tool {
            self.expected = None;
        }
        match (named, artifact) {
            (Some(name), true) => _ = self.outputs.insert(name, self.tool_index),
            (Some(name), false) => _ = self.outputs.remove(&name),
            (None, _) => {}
        }
        self.tool_index += artifact as usize;
        self.messages.push(message);
    }
    fn check_policy(&self, policy: &PolicyRecord) -> Result<()> {
        let invalid = || Error::new("InvalidRecord");
        let id = &policy.tool_call_id;
        if self.expected.is_some() || self.transcript.pending().front() != Some(id) {
            return Err(invalid());
        }
        let call = self.pending(id).ok_or_else(invalid)?;
        let tool = (call.tool(true, true, true)).map_err(|_| Error::new("InvalidToolArguments"))?;
        let same = match tool {
            Tool::Shell(args) => {
                policy.mcp.is_none()
                    && policy.agent.is_none()
                    && policy.command == Some(args.command)
            }
            Tool::Agent(args) => {
                let sends = matches!(args.action, AgentAction::Send { .. });
                // A known child's message may leave its profile out.
                let profile = match args.action {
                    AgentAction::Send { name, profile, .. } => {
                        profile.or_else(|| Some(self.children.get(&name)?.profile.clone()))
                    }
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
                    ..
                } = args;
                let mcp = McpRecord {
                    server,
                    tool,
                    arguments,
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
    /// The call `id`, if it is pending.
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
    /// Replace the conversation. Kept messages stay in order; new ones are
    /// checked where they stand, and every call needs its result. Artifact
    /// numbers and spent usage stay.
    fn check_edit(&self, entries: &[Entry]) -> Result<Transcript> {
        let invalid = || Error::new("InvalidRecord");
        let (mut messages, mut last) = (Vec::with_capacity(entries.len()), None);
        for entry in entries {
            let message = match entry {
                Entry::Keep(n) if last.is_none_or(|last| *n > last) => {
                    last = Some(*n);
                    self.messages.get(*n).ok_or_else(invalid)?
                }
                Entry::Keep(_) => return Err(invalid()),
                Entry::New(message) => {
                    check(message)?;
                    let result = message.result.as_ref();
                    if result.is_some_and(|r| !self.answered(r) && !self.edited(r)) {
                        return Err(Error::new("InvalidToolResult"));
                    }
                    message
                }
            };
            let first = messages.is_empty();
            if first != (message.role == Role::System)
                || (messages.len() == 1 && message.role != Role::User)
            {
                return Err(invalid());
            }
            messages.push(message);
        }
        let transcript = Transcript::new(messages.get(1..).ok_or_else(invalid)?.iter().copied())?;
        if !transcript.pending().is_empty() {
            return Err(Error::new("UnansweredCall"));
        }
        Ok(transcript)
    }
    fn edit(&mut self, entries: Vec<Entry>) {
        let transcript = self.check_edit(&entries).unwrap_or_default();
        let mut old: Vec<_> = std::mem::take(&mut self.messages)
            .into_iter()
            .map(Some)
            .collect();
        self.messages = (entries.into_iter())
            .map(|entry| match entry {
                Entry::Keep(n) => old[n].take().unwrap(),
                Entry::New(message) => *message,
            })
            .collect();
        self.transcript = transcript;
        self.expected = None;
        self.usage.last = None;
    }
    /// A result already in the conversation.
    fn answered(&self, result: &ToolResult) -> bool {
        self.messages
            .iter()
            .any(|m| m.result.as_ref() == Some(result))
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
            && artifact.is_none_or(|n| n.is_some_and(|n| n < self.tool_index))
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
/// A result without a policy record can only be `interrupted`, when the
/// process stopped before or while the call ran (naming the artifact if one
/// exists), or skipped as `invalid`, for a call that cannot run.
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
        (Status::Skipped, Some(Skip::Invalid), None) => {
            quiet
                && result.artifact.is_none()
                && error.is_some_and(|e| text::valid(e, REASON_LIMIT))
        }
        (Status::Interrupted, None, _) => quiet && error.is_none(),
        // Only a deny says why: its program's reason.
        (Status::Skipped, Some(reason), Some(Expected::Skipped(skip))) => {
            reason == skip
                && quiet
                && result.artifact.is_none()
                && error.is_none_or(|e| reason == Skip::Denied && text::valid(e, REASON_LIMIT))
        }
        // The executor's own failure ran the call; the harness's came first.
        (Status::Failed, None, Some(Expected::Execution)) => match error {
            Some(SPAWN_FAILED | CAPTURE_FAILED | CLEANUP_FAILED | SERVER_FAILED) => ran,
            _ => quiet && error.is_some_and(|e| text::valid(e, 256)),
        },
        (Status::Limit, None, Some(Expected::Execution)) => {
            ran && matches!(error, Some("OutputLimit" | "FileLimit"))
        }
        (
            Status::Exited | Status::Signaled | Status::Timeout | Status::Cancelled,
            None,
            Some(Expected::Execution),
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
mod tests {
    use super::*;
    use crate::record::{Attempt, Warm};
    use crate::usage::{Rate, Speed, Usage};
    use crate::wire::Wire;
    fn warming_history() -> History {
        let mut history = History::new(Header {
            environment: vec!["/bin/sh".into(), "-c".into()].try_into().unwrap(),
            created_ms: 0,
        });
        history.keep = true;
        history
            .apply(Record::Frame(Frame {
                endpoint: "http://127.0.0.1:1/model".into(),
                wire: Wire::ChatCompletions,
                model: "fixture".into(),
                effort: None,
                max_tokens: None,
                instructions: "instructions".into(),
                tools: Vec::new(),
                extra_body: None,
                cache_ttl: None,
            }))
            .unwrap();
        history
    }

    fn warm(phase: crate::warming::Phase) -> Warm {
        Warm {
            at_ms: 5,
            phase,
            source: 1,
            exchange: Attempt {
                attempt: 1,
                http_status: 200,
                error: Some("EmptyResponse".into()),
                usage: Some(
                    Usage::parse(&serde_json::json!({
                        "prompt_tokens": 10, "completion_tokens": 1, "cost": 0.125
                    }))
                    .unwrap(),
                ),
                body_sha256: "0123456789abcdef".into(),
                ..Attempt::default()
            },
        }
    }

    #[test]
    fn warming_is_metadata_inside_and_outside_a_turn_and_survives_edits() {
        use crate::warming::Phase;
        let mut history = warming_history();
        let messages = history.messages.clone();
        let frame = history.frame.clone();
        history.apply(Record::Warm(warm(Phase::Idle))).unwrap();
        assert!(!history.open);
        assert_eq!(history.turns, 0);
        history.apply(Record::Started { at_ms: 8 }).unwrap();
        let mut inference = warm(Phase::Streaming).exchange;
        inference.error = None;
        history.apply(Record::Attempt(inference)).unwrap();
        let usage = history.usage.clone();
        history.apply(Record::Warm(warm(Phase::Streaming))).unwrap();
        assert!(history.open);
        assert_eq!(history.started_ms, Some(8));
        assert_eq!(history.usage, usage);
        history
            .apply(Record::done(&Ok(Outcome::Completed), 1))
            .unwrap();
        history.apply(Record::Warm(warm(Phase::Idle))).unwrap();
        assert_eq!(history.messages, messages);
        assert_eq!(history.frame, frame);
        assert_eq!(history.tool_index, 0);
        assert!(history.transcript.pending().is_empty());
        assert_eq!(history.turns, 1);
        assert!(!history.open);
        assert_eq!(history.ended, Some(Ok(Outcome::Completed)));
        assert_eq!(history.warm_requests, 3);
        assert_eq!(history.warming.cost_usd, 0.375);
        history
            .apply(Record::Message {
                message: Message::text(Role::User, "prompt".into()),
            })
            .unwrap();
        history
            .apply(Record::Edit {
                messages: vec![Entry::Keep(0), Entry::Keep(1)],
            })
            .unwrap();
        assert_eq!(history.warm_requests, 3);
        assert_eq!(history.warming.cost_usd, 0.375);
        assert!(
            history
                .tail
                .iter()
                .all(|record| !matches!(record, Record::Warm(_)))
        );
    }

    #[test]
    fn warming_requires_a_frame_and_valid_metadata_without_mutating_on_failure() {
        let mut history = warming_history();
        let frame = history.frame.take().unwrap();
        let record = warm(crate::warming::Phase::Idle);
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
        history
            .apply(Record::Message {
                message: Message::text(Role::User, "keep me".into()),
            })
            .unwrap();
        for at_ms in 0..(REPLAY_LIMIT as u64 + 3) {
            let mut warm = warm(crate::warming::Phase::Idle);
            warm.at_ms = at_ms;
            history.apply(Record::Warm(warm)).unwrap();
        }
        assert_eq!(history.warm_requests, REPLAY_LIMIT + 3);
        assert_eq!(history.warming.prompt, (REPLAY_LIMIT as u64 + 3) * 10);
        assert_eq!(history.tail_warms, REPLAY_LIMIT);
        assert_eq!(history.tail.len(), REPLAY_LIMIT + 2);
        assert_eq!(history.skipped, 0);
        assert!(matches!(
            history.tail.get(2),
            Some(Record::Warm(Warm { at_ms: 3, .. }))
        ));
        history.tail_limit = Some(0);
        history.trim_tail();
        assert_eq!(history.tail_warms, REPLAY_LIMIT);
        assert_eq!(history.skipped, 1);
    }

    #[test]
    fn an_edit_drops_removed_messages_from_the_display_tail() {
        let header = Header {
            environment: vec!["/bin/sh".into(), "-c".into()].try_into().unwrap(),
            created_ms: 0,
        };
        let mut history = History::new(header);
        history.keep = true;
        history.tail_limit = Some(usize::MAX);
        let frame = Frame {
            endpoint: "http://127.0.0.1:1/model".into(),
            wire: Wire::ChatCompletions,
            model: "fixture".into(),
            effort: None,
            max_tokens: None,
            instructions: "instructions\n".into(),
            tools: Vec::new(),
            extra_body: None,
            cache_ttl: None,
        };
        history.apply(Record::Frame(frame)).unwrap();
        for (role, text) in [
            (Role::User, "one"),
            (Role::Assistant, "a1"),
            (Role::User, "two"),
            (Role::Assistant, "a2"),
        ] {
            history
                .apply(Record::Message {
                    message: Message::text(role, text.into()),
                })
                .unwrap();
        }
        assert_eq!(history.tail.len(), 5);
        history
            .apply(Record::Edit {
                messages: vec![Entry::Keep(0), Entry::Keep(1), Entry::Keep(2)],
            })
            .unwrap();
        assert_eq!(history.messages.len(), 3);
        let shown: Vec<String> = history
            .tail
            .iter()
            .filter_map(|record| match record {
                Record::Message { message } => message.content.clone(),
                _ => None,
            })
            .collect();
        assert_eq!(shown, ["instructions", "one", "a1"]);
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
        let usage = Usage::parse(&serde_json::json!({
            "prompt_tokens": 3, "completion_tokens": 2
        }))
        .unwrap();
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
        record["usage"]["unexpected"] = serde_json::json!({"nested": true});
        assert!(serde_json::from_value::<Record>(record.clone()).is_err());
        // Provider parsing deliberately accepts fields outside canonical Usage.
        assert_eq!(Usage::parse(&record["usage"]).unwrap(), usage);
    }

    #[test]
    fn done_completion_time_is_optional_and_the_helper_leaves_it_unset() {
        let result = Ok(Outcome::Completed);
        let mut record = serde_json::to_value(Record::done(&result, 50)).unwrap();
        assert!(record.get("at_ms").is_none());
        assert!(matches!(
            serde_json::from_value::<Record>(record.clone()).unwrap(),
            Record::Done {
                ms: 50,
                at_ms: None,
                ..
            }
        ));
        record["at_ms"] = serde_json::json!(123);
        assert!(matches!(
            serde_json::from_value::<Record>(record).unwrap(),
            Record::Done {
                ms: 50,
                at_ms: Some(123),
                ..
            }
        ));
    }

    #[test]
    fn decode_is_measured_over_the_output_that_was_timed() {
        let usage = |completion_tokens, reasoning_tokens| Usage {
            prompt_tokens: 10,
            completion_tokens,
            cached_tokens: None,
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
            reasoning_tokens,
            cost_usd: None,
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
        let rate = |tokens, ms| Rate {
            tokens,
            ms,
            measured: true,
        };
        assert_eq!(
            decode(usage(101, None)),
            Some(rate(100, 3000)),
            "reasoning streamed"
        );
        assert_eq!(
            decode(usage(101, Some(40))),
            Some(rate(60, 1000)),
            "reasoning apart"
        );
        let burst = attempt(usage(101, None), Some([0, 300]), Some([200, 300]), None);
        assert_eq!(burst.speed().decode, None, "a burst is timed by buffering");
        assert_eq!(decode(usage(1, None)), None, "one token leaves no interval");
        let server = Speed {
            encode: Some(Rate::default()),
            decode: Some(Rate::default()),
        };
        let timed = attempt(usage(101, None), output, answer, Some(server));
        assert_eq!(timed.speed(), server, "the server's wins");
        assert_eq!(
            attempt(usage(101, None), None, None, None).speed().decode,
            None
        );
    }
}
