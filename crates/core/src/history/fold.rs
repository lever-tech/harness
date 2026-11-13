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
