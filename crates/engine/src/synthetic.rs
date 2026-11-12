//! An effect-free host and scenario runner. Provider bytes and expected facts
//! come from the same tables as the native binary runner. No decoder or
//! execution controller is substituted; only transport and effects are scripted.
use crate::{
    Engine,
    host::{Boundary, ChildWatch, Host, Inbox, Ran, Renewal, Ruling},
    input::{Accepted, Completion, Id, Intent},
    model::{ModelRequest, log},
    settings::EngineSettings,
    tools::Request,
};
use lh_core::{
    conversation::{AgentAction, Message, Role, Status, ToolResult},
    digest::Digest,
    error::{Error, Result},
    event::{Event, Task},
    history::History,
    media::{Kind, Urls},
    policy::{Action, Approval},
    record::{Frame, Header, Outcome, Record, Settings},
    time::Moment,
    usage::Usage,
    wire::{Wire, stream::Head},
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};

#[derive(Clone, Debug, Default)]
pub struct Reply {
    pub status: u16,
    pub elapsed_ms: u64,
    pub text: String,
    pub raw: Option<String>,
    pub usage: Option<Usage>,
    pub retry_after: Option<u64>,
    pub affinity: Option<String>,
    pub hold: bool,
    pub stop: bool,
}
impl Reply {
    pub fn text(text: &str) -> Self {
        Self {
            status: 200,
            text: text.into(),
            ..Self::default()
        }
    }
    pub fn status(status: u16) -> Self {
        Self {
            status,
            ..Self::default()
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sent {
    pub session: String,
    pub key: usize,
    pub affinity: Option<String>,
    pub body: Vec<u8>,
}

/// Scripted uncommitted arrivals at an idle boundary, not accepted bodies.
#[derive(Default)]
pub struct Idle {
    pub inputs: Vec<Accepted>,
    pub intent: Intent,
    pub settings: Option<EngineSettings>,
    pub close: bool,
}
pub struct SyntheticHost {
    engine: Option<Engine>,
    history: History,
    pub records: Vec<Record>,
    pub events: Vec<Event>,
    pub sent: Vec<Sent>,
    replies: VecDeque<Reply>,
    body: Option<Vec<u8>>,
    operation: u64,
    media_calls: usize,
    watch_calls: usize,
    release_after: Option<usize>,
    receipts: usize,
    routes: BTreeMap<u64, (Accepted, Intent)>,
    route: u64,
    pub renewals: VecDeque<Renewal>,
    pub approvals: VecDeque<Approval>,
    pub questions: Vec<String>,
    /// Counts at the real synthetic discovery/effect boundaries, not a log fold.
    pub discoveries: usize,
    pub effects: Vec<String>,
    /// (record count, effect count) at the actual durable policy seam.
    pub decision_fences: Vec<(usize, usize)>,
    pub unavailable: BTreeMap<String, String>,
    pub files: BTreeMap<String, String>,
    /// Fail the request's media read at this call, counting from one.
    pub fail_media_at: Option<usize>,
    /// Fail the child watch registration at this call, counting from one.
    pub fail_watch_at: Option<usize>,
    pub delivered: Vec<Id>,
    pub children: Vec<Vec<Record>>,
    /// Initial facts, then independent changes at child-event boundaries.
    pub child_activity: VecDeque<crate::ChildActivity>,
    activity: crate::ChildActivity,
    activity_loaded: bool,
    pub child_stops: Vec<String>,
    pub child_waiting: Vec<bool>,
    pub child_probes: usize,
    pub child_snapshots: Vec<Option<ChildWatch>>,
    child_watch: Option<ChildWatch>,
    pub child_registrations: Vec<Vec<String>>,
    pub child_boundaries: Vec<Option<Moment>>,
    /// Whether each child boundary waited through the run's stop.
    pub child_stopped: Vec<bool>,
    pub child_unwatches: Vec<ChildWatch>,
    pub child_inboxes: VecDeque<Idle>,
    end: u64,
    /// A deterministic arrival: after this many requests, at the next mailbox boundary.
    pub arrivals: VecDeque<(usize, Accepted, Intent)>,
    pending: Vec<u64>,
    intent: Intent,
    /// Deliveries precisely after a completed journal transaction.
    pub idle: VecDeque<Idle>,
    pub fail_done: bool,
    pub cancel_retry: bool,
    faulted: bool,
    now: Moment,
    key: usize,
    session: String,
    settings: Option<EngineSettings>,
    child_settings: Option<EngineSettings>,
    child_frame: Option<Frame>,
    digest: Digest,
}
impl SyntheticHost {
    pub fn new(frame: Frame, replies: Vec<Reply>) -> Self {
        let header = Header {
            shell: vec!["/bin/sh".into(), "-c".into()]
                .try_into()
                .expect("fixture launcher"),
            created_ms: 0,
        };
        let mut history = History::new(header);
        history
            .apply(Record::Frame(frame))
            .expect("valid fixture frame");
        Self {
            engine: None,
            history,
            records: Vec::new(),
            events: Vec::new(),
            sent: Vec::new(),
            replies: replies.into(),
            body: None,
            operation: 0,
            media_calls: 0,
            watch_calls: 0,
            release_after: None,
            receipts: 0,
            routes: BTreeMap::new(),
            route: 0,
            renewals: VecDeque::new(),
            approvals: VecDeque::new(),
            questions: Vec::new(),
            discoveries: 0,
            effects: Vec::new(),
            decision_fences: Vec::new(),
            unavailable: BTreeMap::new(),
            files: BTreeMap::new(),
            fail_media_at: None,
            fail_watch_at: None,
            delivered: Vec::new(),
            children: Vec::new(),
            child_activity: VecDeque::new(),
            activity: Default::default(),
            activity_loaded: false,
            child_stops: Vec::new(),
            child_waiting: Vec::new(),
            child_probes: 0,
            child_snapshots: Vec::new(),
            child_watch: None,
            child_registrations: Vec::new(),
            child_boundaries: Vec::new(),
            child_stopped: Vec::new(),
            child_unwatches: Vec::new(),
            child_inboxes: VecDeque::new(),
            end: 0,
            arrivals: VecDeque::new(),
            pending: Vec::new(),
            intent: Intent::Run,
            idle: VecDeque::new(),
            fail_done: false,
            cancel_retry: false,
            faulted: false,
            now: Moment::default(),
            key: 0,
            session: "root".into(),
            settings: None,
            child_settings: None,
            child_frame: None,
            digest: lh_testkit::sha256,
        }
    }
    fn serve(
        &mut self,
        settings: EngineSettings,
        task: Task,
        initial: Option<Accepted>,
    ) -> Result<Outcome> {
        let mut engine = match self.engine.take() {
            Some(mut engine) => {
                engine.configure(settings);
                engine
            }
            None => Engine::open(settings, lh_testkit::sha256, b"synthetic-session"),
        };
        let result = engine.serve(self, task, initial);
        self.engine = Some(engine);
        result
    }
    pub fn stop(&mut self) {
        self.intent = Intent::Stop;
    }
    pub fn resume(&mut self) {
        self.intent = Intent::Run;
    }
    fn accept_fixture(&mut self, accepted: &Accepted) -> Result<u64> {
        if let Some(known) = self.history.inputs.retry(
            &accepted.id.client,
            accepted.id.id,
            &accepted.text,
            &lh_core::record::InputOrigin::View,
        )? {
            return Ok(known.input);
        }
        let input = self.history.inputs.next()?;
        self.append(Record::Accepted {
            input,
            client: accepted.id.client.clone(),
            id: accepted.id.id,
            text: accepted.text.clone(),
            origin: lh_core::record::InputOrigin::View,
            at_ms: self.now.millis(),
        })?;
        Ok(input)
    }
    fn execute_tool(&mut self, request: &Request) -> (Message, Option<Error>) {
        let id = request.tool_call_id().to_owned();
        if matches!(request, Request::Mcp(_)) {
            self.discoveries += 1;
        }
        match self.effect(request) {
            Ok(text) => {
                let result = ToolResult {
                    exit_code: Some(0),
                    elapsed_ms: Some(0),
                    output_bytes: text.len(),
                    artifact: Some(lh_core::conversation::artifact(
                        self.history.call_artifact(&id).expect("durable allow"),
                    )),
                    ..ToolResult::new(Status::Exited)
                };
                let content = if text.is_empty() {
                    result.headline()
                } else {
                    format!("{}\n{text}", result.headline())
                };
                (Message::tool(id, result, content), None)
            }
            Err(error) => {
                let result = ToolResult {
                    error: Some(error.name().into()),
                    ..ToolResult::new(Status::Failed)
                };
                (Message::tool(id, result, error.name().into()), Some(error))
            }
        }
    }
    fn effect(&mut self, request: &Request) -> Result<String> {
        match request {
            Request::Shell(call) => {
                self.effects.push(format!(
                    "shell:{}",
                    call.command.as_deref().unwrap_or("load")
                ));
                // These are explicit fixture effects, never a shell interpreter.
                match call.command.as_deref().unwrap_or("load") {
                    "touch effect && printf made" => {
                        self.files.insert("effect".into(), String::new());
                        Ok("made".into())
                    }
                    "touch effect" => {
                        self.files.insert("effect".into(), String::new());
                        Ok(String::new())
                    }
                    "printf x >> counter" => {
                        self.files.entry("counter".into()).or_default().push('x');
                        Ok(String::new())
                    }
                    other => Err(Error::new("UnscriptedTool")
                        .with(lh_core::error::Fact::Reason(other.into()))),
                }
            }
            Request::Mcp(call) => {
                self.effects.push(format!("mcp:{}", call.server));
                Ok(call
                    .arguments
                    .as_ref()
                    .and_then(|args| args.get("marker"))
                    .and_then(Value::as_str)
                    .unwrap_or("synthetic tool")
                    .into())
            }
            Request::Agent(call) => match &call.action {
                AgentAction::Send {
                    name,
                    profile,
                    prompt,
                    ..
                } => {
                    let profile = profile.clone().ok_or(Error::new("MissingProfile"))?;
                    log(
                        self,
                        Record::Child {
                            dispatch: None,
                            name: name.clone(),
                            profile,
                        },
                    )?;
                    self.effects.push(format!("child:{name}"));
                    let settings = self
                        .child_settings
                        .clone()
                        .ok_or(Error::new("MissingChildFixture"))?;
                    let frame = self
                        .child_frame
                        .clone()
                        .ok_or(Error::new("MissingChildFixture"))?;
                    let mut child = Self::new(frame, std::mem::take(&mut self.replies).into());
                    child.settings = Some(settings.clone());
                    child.session = format!("{}/{}", self.session, name);
                    child.serve(
                        settings,
                        Task::Prompt(prompt.clone()),
                        Some(Accepted {
                            id: Id {
                                client: "0000000000000002".into(),
                                id: 1,
                            },
                            text: prompt.clone(),
                        }),
                    )?;
                    self.replies = child.replies;
                    self.sent.extend(child.sent);
                    self.children.push(child.records);
                    Ok(String::new())
                }
                AgentAction::Wait { .. } => Ok("finished".into()),
                AgentAction::Stop { .. } => Ok("stopped".into()),
            },
        }
    }
}
impl SyntheticHost {
    fn ready_effect(&mut self, request: &Request) -> std::result::Result<(), String> {
        if let Some(why) = self.unavailable.get(request.tool_call_id()) {
            return Err(why.clone());
        }
        if let Request::Shell(call) = request
            && let Some(load) = &call.load
            && self.history.load(load).is_none()
        {
            return Err(format!("nothing to load is named {load:?}"));
        }
        Ok(())
    }
    /// What an effect gave, after the wait's one admission service.
    fn settle<T>(&mut self, fact: T) -> T {
        crate::admission::service(self);
        fact
    }
}

impl Host for SyntheticHost {
    fn diagnose(&mut self, error: Error) -> Error {
        if !error.diagnosed() {
            let record = Record::Diagnostic(lh_core::diagnostic::Diagnostic::of(
                &error,
                self.now.millis(),
            ));
            let _ = crate::model::log(self, record);
        }
        error.mark_diagnosed()
    }
    fn provider_error(&self, error: Error, provider: lh_core::diagnostic::Provider) -> Error {
        error.with(lh_core::error::Fact::Provider(provider.sanitized(&[])))
    }

    fn service_reads(&mut self) {}
    fn acknowledgements(&mut self) -> Vec<crate::admission::Acknowledgement> {
        Vec::new()
    }
    fn acknowledged(&mut self, _: u64, _: Result<()>) {
        unreachable!("no synthetic ack route")
    }
    fn sync_acknowledgements(&mut self) -> Result<()> {
        Ok(())
    }
    fn admissions(&mut self) -> Vec<crate::admission::Command> {
        let mut commands = Vec::new();
        while commands.len() < 16
            && self
                .arrivals
                .front()
                .is_some_and(|(after, _, _)| *after <= self.sent.len())
        {
            let (_, accepted, intent) = self.arrivals.pop_front().expect("due arrival");
            self.route += 1;
            commands.push(crate::admission::Command {
                route: self.route,
                key: accepted.id.clone(),
                text: accepted.text.clone(),
                origin: lh_core::record::InputOrigin::View,
                at_ms: self.now.millis(),
            });
            self.routes.insert(self.route, (accepted, intent));
        }
        commands
    }
    fn admission_guard(&self, _: u64) -> Result<()> {
        Ok(())
    }
    fn append_accept(&mut self, record: Record, _: bool) -> Result<()> {
        self.append(record)
    }
    fn receipt(&mut self, route: u64, result: Result<u64>, fresh: bool) {
        let (_, intent) = self.routes.remove(&route).expect("submitted route");
        let input = result.expect("valid synthetic admission");
        self.receipts += 1;
        if fresh {
            self.pending.push(input);
        }
        if intent != Intent::Run {
            self.intent = intent;
        }
    }

    fn history(&self) -> &History {
        &self.history
    }
    fn append(&mut self, record: Record) -> Result<()> {
        if self.faulted || self.fail_done && matches!(record, Record::Done { .. }) {
            self.faulted = true;
            return Err(Error::new("SyntheticSyncFailed"));
        }
        self.history.check(&record)?;
        let start = self.end;
        self.end += serde_json::to_vec(&record)
            .expect("serializable fixture")
            .len() as u64
            + 1;
        self.history.commit_source(
            record.clone(),
            lh_core::projection::Source {
                start,
                end: self.end,
                slot: 0,
            },
        );
        self.records.push(record);
        Ok(())
    }
    fn failed(&self) -> bool {
        self.faulted
    }
    fn phase(&mut self, _: lh_core::status::Phase, _: Option<&str>) -> Result<()> {
        Ok(())
    }
    fn observe(&mut self, event: Event) -> Result<()> {
        self.events.push(event);
        Ok(())
    }
    fn now(&self) -> Moment {
        self.now
    }
    fn next(&mut self, at: Boundary) -> Inbox {
        if matches!(at, Boundary::Idle { .. })
            && let Some(inbox) = self.idle.pop_front()
        {
            // A faulted journal refuses admission, as the native one does.
            let inputs = match self.faulted {
                true => Vec::new(),
                false => (inbox.inputs.iter())
                    .map(|input| self.accept_fixture(input).expect("valid idle input"))
                    .collect(),
            };
            return Inbox {
                inputs,
                intent: inbox.intent,
                settings: inbox.settings,
                close: inbox.close,
            };
        }
        if let Boundary::Until(until) = at {
            if self.cancel_retry {
                self.stop();
            } else {
                self.now = self.now.max(until);
            }
        }
        if let Boundary::Child {
            watch,
            until,
            stopped,
        } = at
        {
            assert_eq!(self.child_watch, Some(watch));
            self.child_boundaries.push(until);
            self.child_stopped.push(stopped);
            if let Some(inbox) = self.child_inboxes.pop_front() {
                let inputs = inbox
                    .inputs
                    .iter()
                    .map(|input| {
                        self.accept_fixture(input)
                            .expect("valid child-boundary input")
                    })
                    .collect();
                return Inbox {
                    inputs,
                    intent: inbox.intent,
                    settings: inbox.settings,
                    close: inbox.close,
                };
            }
            if let Some(activity) = self.child_activity.pop_front() {
                self.activity = activity;
            } else if let Some(until) = until {
                self.now = self.now.max(until);
            } else {
                panic!("unscripted untimed child event");
            }
        }
        Inbox {
            inputs: std::mem::take(&mut self.pending),
            intent: self.intent,
            settings: None,
            close: false,
        }
    }
    fn begin_run(&mut self, _: &Task, initial: Option<&Accepted>) -> Result<()> {
        if self.history.settings.is_none()
            && let Some(settings) = self.settings.clone()
        {
            log(
                self,
                Record::Settings(Settings {
                    name: None,
                    profile: settings.name.clone(),
                    effort: None,
                    shell: None,
                }),
            )?;
        }
        let inputs = match initial {
            Some(initial) => {
                let input = self.accept_fixture(initial)?;
                if self
                    .history
                    .inputs
                    .get(input)
                    .expect("pending initial")
                    .fenced
                {
                    Vec::new()
                } else {
                    vec![input]
                }
            }
            None => Vec::new(),
        };
        let at_ms = self.now.millis();
        log(self, Record::Started { inputs, at_ms })
    }
    fn delivering(&mut self, _: &Id) -> Result<()> {
        if self.intent == Intent::Run {
            Ok(())
        } else {
            Err(Error::new(Error::CANCELLED))
        }
    }
    fn consumed(&mut self, id: &Id) {
        self.delivered.push(id.clone());
    }
    fn watch_children(&mut self, names: &[String]) -> Result<ChildWatch> {
        self.watch_calls += 1;
        if self.fail_watch_at == Some(self.watch_calls) {
            return Err(Error::new("WatchFailed"));
        }
        if !self.activity_loaded {
            if let Some(activity) = self.child_activity.pop_front() {
                self.activity = activity;
            }
            self.activity_loaded = true;
        }
        self.operation += 1;
        let watch = ChildWatch::new(self.operation);
        self.child_watch = Some(watch);
        self.child_registrations.push(names.to_vec());
        Ok(watch)
    }
    fn unwatch_children(&mut self, watch: ChildWatch) {
        if self.child_watch == Some(watch) {
            self.child_watch = None;
            self.child_unwatches.push(watch);
        }
    }
    fn saved_output(&self, number: usize) -> Option<String> {
        let name = lh_core::conversation::artifact(number);
        self.files.contains_key(&name).then_some(name)
    }
    fn stop_child(&mut self, name: &str) {
        self.child_stops.push(name.into());
    }
    fn children_waiting(&mut self, waiting: bool) {
        self.child_waiting.push(waiting);
    }
    fn release_children(&mut self) {}
    fn failure(&self, error: Error) -> Error {
        error
    }

    fn stamp_done(&self, _: &mut Record) {}
    fn end_run(&mut self, end: &Completion) {
        let _ = self.observe(Event::Record(end.done.clone()));
    }
    fn transition(&mut self, _: &Completion, next: Option<&Accepted>, _: bool) -> Result<bool> {
        if next.is_some() {
            self.resume();
        }
        Ok(next.is_some())
    }
    fn shell(&self) -> &lh_core::argv::Argv {
        &self.history.header().expect("started session").shell
    }

    fn sync_inputs(&mut self) -> Result<()> {
        Ok(())
    }
    fn sync_decisions(&mut self) -> Result<()> {
        self.decision_fences
            .push((self.records.len(), self.effects.len()));
        if self.faulted {
            Err(Error::new("SyntheticSyncFailed"))
        } else {
            Ok(())
        }
    }
    fn media(&mut self, _: &[Kind]) -> Result<Urls> {
        self.media_calls += 1;
        if self.fail_media_at == Some(self.media_calls)
            || self.history.messages.iter().any(|m| !m.files.is_empty())
        {
            Err(Error::new("MissingMedia"))
        } else {
            Ok(Urls::default())
        }
    }
    fn metering(&mut self, _: Option<Usage>) {}
    fn post(&mut self, request: ModelRequest<'_>) -> Result<Head> {
        self.sent.push(Sent {
            session: self.session.clone(),
            key: self.key,
            affinity: request.affinity.map(str::to_owned),
            body: request.body.bytes.clone(),
        });
        let reply = self.replies.pop_front().unwrap_or_default();
        self.now = self.now.after(1 + reply.elapsed_ms);
        if reply.stop {
            self.stop();
        }
        if reply.status == 0 {
            return Err(Error::new("NoReply"));
        }
        let body = reply
            .raw
            .unwrap_or_else(|| scripted(request.wire, &reply.text, reply.usage));
        let mut held = reply.hold;
        loop {
            crate::admission::service(self);
            if !held {
                break;
            }
            if self.release_after.is_some_and(|n| self.receipts >= n) {
                // The scripted release follows receipt, as the native
                // queued scenario. No response head was available before it.
                held = false;
            } else if self.release_after.is_none() || self.intent != Intent::Run {
                self.stop();
                return Err(Error::new(Error::CANCELLED));
            }
        }
        self.body = Some(body.into_bytes());
        Ok(Head {
            status: reply.status,
            event_stream: true,
            retry_after: reply.retry_after,
            affinity: reply.affinity,
            request_id: None,
        })
    }
    fn read(&mut self) -> Result<Option<Vec<u8>>> {
        let body = self.body.take();
        Ok(self.settle(body))
    }
    fn close(&mut self) {
        self.body = None;
    }
    fn credential(&mut self, renew: bool) -> Result<Renewal> {
        let renewal = match renew {
            false => Renewal::Same,
            true => self.renewals.pop_front().unwrap_or(Renewal::Renewed),
        };
        if renew && renewal == Renewal::Renewed {
            self.key += 1;
        }
        Ok(self.settle(renewal))
    }
    fn consult(&mut self, _: &lh_core::argv::Argv, _: &Value) -> Result<Ruling> {
        Ok(self.settle(Ruling {
            action: Action::Ask,
            why: None,
        }))
    }
    fn ask(&mut self, request: &Request, _: &str) -> Result<Option<Approval>> {
        self.questions.push(request.tool_call_id().into());
        let approval = self.approvals.pop_front();
        Ok(approval.map(|approval| self.settle(approval)))
    }
    fn tool(&mut self, request: &Request, _: Option<&str>) -> Result<Ran> {
        if let Err(why) = self.ready_effect(request) {
            return Ok(Err(why));
        }
        let ran = self.execute_tool(request);
        Ok(Ok(self.settle(ran)))
    }
    fn probe(
        &mut self,
        _: &[String],
        _: &[(String, lh_core::record::Dispatch)],
    ) -> Result<crate::ChildActivity> {
        self.child_probes += 1;
        self.child_snapshots.push(self.child_watch);
        if self.child_watch.is_none()
            && let Some(activity) = self.child_activity.pop_front()
        {
            self.activity = activity;
            self.activity_loaded = true;
        }
        let activity = self.activity.clone();
        Ok(self.settle(activity))
    }
    fn drain(&mut self) -> Result<()> {
        self.settle(Ok(()))
    }
    fn credential_failure(&self, error: Error) -> Error {
        error
    }
}
fn scripted(wire: Wire, text: &str, usage: Option<Usage>) -> String {
    // Non-scenario unit tests script text/accounting. Scenario rows below use
    // the shared native wire fixtures, including real tool-call framing.
    match wire {
        Wire::ChatCompletions => {
            let mut values = vec![
                json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}]}),
            ];
            if let Some(u) = usage {
                values.push(json!({"choices":[],"usage":{"prompt_tokens":u.prompt_tokens,"completion_tokens":u.completion_tokens,"total_tokens":u.prompt_tokens.checked_add(u.completion_tokens)}}));
            }
            lh_testkit::events(&values) + "data: [DONE]\n\n"
        }
        // The shared fixtures say "finished"; script the reply's own text.
        Wire::OpenaiResponses => {
            lh_testkit::responses(None).replace("\"finished\"", &json!(text).to_string())
        }
        Wire::AnthropicMessages => {
            lh_testkit::anthropic(None).replace("\"finished\"", &json!(text).to_string())
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
pub struct Played {
    pub records: Vec<String>,
    pub keys: Vec<usize>,
    pub results: Vec<String>,
    pub files: BTreeMap<String, String>,
    pub effects: Vec<String>,
    pub discoveries: usize,
    pub usage: u64,
    pub exit: i32,
}
/// All supported scenario steps are explicit; an unknown step is an error,
/// never a silent omission from the acceptance suite.
pub fn play(table: &Value, settings: EngineSettings, digest: Digest) -> Result<Played> {
    use lh_config::{document::Document, settings::Config};
    let wire = table["wire"].as_str().unwrap_or("chat_completions");
    let mut source = json!({"endpoint":settings.profile.endpoint,"model":"fixture","wire":wire,"allow_http":true,"api_key_command":"synthetic-key"});
    if wire == "anthropic_messages" {
        source["max_tokens"] = 1024.into();
    }
    for (field, value) in table["config"].as_object().into_iter().flatten() {
        source[field] = value.clone();
    }
    let mut source = lh_testkit::config(source);
    for (field, value) in table["profile"].as_object().into_iter().flatten() {
        source["profiles"]["fixture"][field] = value.clone();
    }
    for (name, overrides) in table["profiles"].as_object().into_iter().flatten() {
        let mut profile = source["profiles"]["fixture"].clone();
        for (field, value) in overrides.as_object().ok_or(Error::new("InvalidScenario"))? {
            profile[field] = value.clone();
        }
        source["profiles"][name] = profile;
    }
    if table["mcp"] == true {
        source["mcp_servers"] = json!({"fake":{"command":["synthetic-mcp"]}});
        source["profiles"]["fixture"]["mcp"] = json!(["fake echo"]);
    }
    let path = std::path::PathBuf::from("/synthetic/config.json");
    let doc = Document::new(path.clone(), source.to_string(), false)?;
    let prompts = settings.prompts.clone();
    let mut cfg = Config::parse(&path, std::slice::from_ref(&doc), None, |_| {
        Ok(prompts.clone())
    })?;
    let steps = table["steps"]
        .as_array()
        .ok_or(Error::new("InvalidScenario"))?;
    let first = steps.first().ok_or(Error::new("InvalidScenario"))?;
    cfg.auto = first["args"]
        .as_array()
        .is_some_and(|args| args.iter().any(|a| a == "--auto"));
    let interrupted = steps.iter().any(|s| s["interrupt"] == true);
    let mut replies = Vec::new();
    for spec in table["replies"]
        .as_array()
        .ok_or(Error::new("InvalidScenario"))?
    {
        let calls = spec["calls"].as_array().map(|calls| {
            Value::Array(
                calls
                    .iter()
                    .enumerate()
                    .map(|(n, call)| {
                        lh_testkit::call(
                            n,
                            call[0].as_str().expect("call id"),
                            call[1].as_str().expect("command"),
                        )
                    })
                    .collect(),
            )
        });
        let reply = Reply {
            status: spec["status"].as_u64().unwrap_or(200) as u16,
            raw: Some(
                spec["raw"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| lh_testkit::stream(wire, calls)),
            ),
            hold: spec["hold"] == true,
            retry_after: spec["retry_after"].as_u64(),
            ..Reply::default()
        };
        replies.extend(std::iter::repeat_n(
            reply,
            spec["times"].as_u64().unwrap_or(1) as usize,
        ));
    }
    let frame = lh_config::settings::frame(&cfg, &[]);
    let settings = EngineSettings::of(&cfg);
    let mut host = SyntheticHost::new(frame, replies);
    host.settings = Some(settings.clone());
    host.digest = digest;
    if source["profiles"].get("worker").is_some() {
        let cfg = Config::parse(&path, &[doc], Some("worker"), |_| Ok(prompts.clone()))?;
        host.child_frame = Some(lh_config::settings::frame(&cfg, &[]));
        host.child_settings = Some(EngineSettings::of(&cfg));
    }
    if !interrupted && steps.iter().any(|step| step["release"] == true) {
        host.release_after = Some(steps.iter().filter(|step| step["send"].is_string()).count());
    }
    let mut after = 1;
    for (index, step) in steps.iter().enumerate().skip(1) {
        if let Some(n) = step["arrived"].as_u64() {
            after = n as usize;
        } else if let Some(text) = step["send"].as_str() {
            host.arrivals.push_back((
                after,
                Accepted {
                    id: Id {
                        client: "0000000000000001".into(),
                        id: index as u64 + 1,
                    },
                    text: text.into(),
                },
                Intent::Run,
            ));
        } else if step["release"] == true || step["interrupt"] == true || step.get("exit").is_some()
        {
        } else {
            return Err(Error::new("UnsupportedScenarioStep"));
        }
    }
    let prompt = first["run"]
        .as_str()
        .or(first["start"].as_str())
        .ok_or(Error::new("InvalidScenario"))?;
    let result = host.serve(
        settings,
        Task::Prompt(prompt.into()),
        Some(Accepted {
            id: Id {
                client: "0000000000000001".into(),
                id: 1,
            },
            text: prompt.into(),
        }),
    );
    assert_prefix_stable(wire, &host.sent)?;
    let records = [
        vec!["session".into(), "frame".into()],
        host.records.iter().map(describe).collect(),
    ]
    .concat();
    let results = host
        .records
        .iter()
        .filter_map(|r| match r {
            Record::Message {
                input: None,
                message,
            } if message.role == Role::Tool => message.content.clone(),
            _ => None,
        })
        .collect();
    let exit = match &result {
        Ok(Outcome::Completed) => 0,
        Ok(Outcome::ApprovalRequired) => 4,
        Err(error) if error.name() == Error::CANCELLED => 130,
        Err(_) => 1,
    };
    Ok(Played {
        records,
        keys: host.sent.iter().map(|s| s.key).collect(),
        results,
        files: host.files,
        effects: host.effects,
        discoveries: host.discoveries,
        usage: host.history.usage.prompt,
        exit,
    })
}
fn describe(record: &Record) -> String {
    let value = serde_json::to_value(record).expect("record JSON");
    let field = |name: &str| value[name].as_str().map(str::to_owned);
    match field("type").as_deref() {
        Some("message") => format!(
            "message:{}",
            value["message"]["role"].as_str().expect("role")
        ),
        Some("attempt") => field("error")
            .map(|error| format!("attempt:{error}"))
            .unwrap_or_else(|| format!("attempt:{}", value["http_status"])),
        Some("done") => format!(
            "done:{}",
            field("outcome").or(field("error")).expect("outcome")
        ),
        Some("policy") => format!("policy:{}", field("decision").unwrap_or("none".into())),
        Some("child") => format!("child:{}", field("name").expect("child name")),
        kind => kind.unwrap_or("?").into(),
    }
}
fn assert_prefix_stable(wire: &str, sent: &[Sent]) -> Result<()> {
    let field = if wire == "openai_responses" {
        "input"
    } else {
        "messages"
    };
    let mut groups: BTreeMap<&str, (Value, Vec<Value>)> = BTreeMap::new();
    for sent in sent {
        let mut head: Value = serde_json::from_slice(&sent.body).map_err(Error::from)?;
        let messages = head
            .as_object_mut()
            .and_then(|head| head.remove(field))
            .and_then(|messages| messages.as_array().cloned())
            .ok_or(Error::new("InvalidScenarioRequest"))?;
        if let Some((before_head, before)) = groups.get(sent.session.as_str())
            && (head != *before_head || !messages.starts_with(before))
        {
            return Err(Error::new("ScenarioPrefixChanged"));
        }
        groups.insert(&sent.session, (head, messages));
    }
    Ok(())
}

/// Inspect the engine's real policy phase with a native effect host, without
/// issuing a call. Native tests use this only for program input/approval seams.
pub fn decision(
    engine: &Engine,
    host: &mut dyn Host,
    request: &Request,
) -> (Option<Action>, Option<Approval>, Option<Error>) {
    let decision = engine.decide(host, &mut crate::Run::default(), request);
    (decision.decision, decision.approval, decision.stop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripted_usage_retains_extreme_counts_without_inventing_a_combined_total() {
        for (completion, total) in [(0, Some(u64::MAX)), (1, None)] {
            let usage = Usage {
                prompt_tokens: u64::MAX,
                completion_tokens: completion,
                cached_tokens: None,
                cache_write_tokens: None,
                cache_write_1h_tokens: None,
                reasoning_tokens: None,
                cost_usd: None,
            };
            let body = scripted(Wire::ChatCompletions, "answer", Some(usage));
            let mut events = lh_core::sse::Events::new(body.as_bytes(), 64 * 1024);
            events.event().unwrap().unwrap();
            let event = events.event().unwrap().unwrap();
            let packet: Value = serde_json::from_slice(&event.data).unwrap();
            assert_eq!(packet["usage"]["total_tokens"].as_u64(), total);
            assert_eq!(Usage::parse(&packet["usage"]).unwrap(), usage);
        }
    }
}
