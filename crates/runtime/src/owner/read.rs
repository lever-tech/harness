//! Bounded read requests share the resident engine's mailbox. Neither a socket
//! thread nor a foreground effect ever receives a History/journal guard.
use super::{Mailbox, NativeHost, Operation, Session, Signal, lock};
use lh_core::{
    error::{Error, Result},
    history::History,
    projection::{self, Display, Read, Reply, Source},
};
use std::sync::{
    Arc,
    mpsc::{self, Receiver, SyncSender},
};

pub(super) struct Request {
    request: Read,
    reply: SyncSender<Result<Reply>>,
    wake: Option<Arc<Signal>>,
}
fn respond(reply: SyncSender<Result<Reply>>, wake: Option<Arc<Signal>>, result: Result<Reply>) {
    let _ = reply.try_send(result);
    if let Some(wake) = wake {
        wake.nudge();
    }
}
impl Session {
    pub(crate) fn read(&self, request: Read) -> Result<Reply> {
        // Following needs no fold: the lines and the log through the end
        // this runtime last published, which a failed log keeps.
        if let Read::Follow {
            cursor,
            offset,
            through,
        } = request
        {
            let end = lock(&self.state).log_end.unwrap_or(0).min(through);
            let followed = self.live.follow(&self.path, end, cursor, offset)?;
            return Ok(Reply::Followed(Box::new(followed)));
        }
        self.enqueue_read(request, None)?
            .recv_timeout(lh_host::client::WAIT)
            .map_err(|error| {
                Error::new(match error {
                    mpsc::RecvTimeoutError::Timeout => "RuntimeReadTimeout",
                    mpsc::RecvTimeoutError::Disconnected => "RuntimeEngineFailed",
                })
            })?
    }
    pub(super) fn enqueue_read(
        &self,
        request: Read,
        wake: Option<Arc<Signal>>,
    ) -> Result<Receiver<Result<Reply>>> {
        let (send, receive) = mpsc::sync_channel(1);
        {
            let mut state = lock(&self.state);
            if state.shutting_down {
                return Err(Error::new("RuntimeStopping"));
            }
            if state.reads.len() == 64 {
                return Err(Error::new("RuntimeCommandLimit"));
            }
            state.reads.push_back(Request {
                request,
                reply: send,
                wake,
            });
        }
        self.signal.nudge();
        self.dispatch(Operation::Service)?;
        Ok(receive)
    }
    /// Take a bounded snapshot of one read class, retaining FIFO order in both.
    fn take_reads(&self, delegated: bool) -> Vec<Request> {
        let mut state = lock(&self.state);
        let mut selected = Vec::new();
        for _ in 0..state.reads.len() {
            let request = state.reads.pop_front().expect("captured read count");
            if matches!(&request.request, Read::Delegated { .. }) == delegated {
                selected.push(request);
            } else {
                state.reads.push_back(request);
            }
        }
        selected
    }
    pub(super) fn has_ordinary_reads(&self) -> bool {
        lock(&self.state)
            .reads
            .iter()
            .any(|request| !matches!(&request.request, Read::Delegated { .. }))
    }
    /// Evidence never reconciles descendants, even behind an ordinary read.
    /// At most the existing 64 queued local lookups run before normal service.
    pub(super) fn service_delegated(&self, host: &mut NativeHost) {
        let requests = self.take_reads(true);
        if requests.is_empty() {
            return;
        }
        match host.writer(&self.path, &lh_host::cancel::Flag::new(false)) {
            Ok(writer) => {
                for request in requests {
                    let result = writer.journal.projection_end().and_then(|_| {
                        let Read::Delegated { dispatch } = &request.request else {
                            unreachable!("selected delegated read")
                        };
                        delegated(writer.history, dispatch)
                    });
                    respond(request.reply, request.wake, result);
                }
            }
            Err(error) => {
                // Keep the existing never-created reservation semantics; a
                // previously loaded/deleted log is not an empty validated fold.
                let reserved = (error.name() == Error::FILE_NOT_FOUND)
                    .then(|| host.reserved_history())
                    .flatten();
                for request in requests {
                    let result = match (reserved, &request.request) {
                        (Some(history), Read::Delegated { dispatch }) => {
                            delegated(history, dispatch)
                        }
                        _ => Err(error.clone()),
                    };
                    respond(request.reply, request.wake, result);
                }
            }
        }
        host.release();
    }
    pub(super) fn refuse_ordinary_reads(&self, error: Error) {
        for request in self.take_reads(false) {
            respond(request.reply, request.wake, Err(error.clone()));
        }
    }
    /// Only a validated/applied fold may advance an ordinary follower's fence.
    /// Repeated read-only queries must not create watch/read feedback.
    fn publish_read_end(&self, end: u64) {
        let mut state = lock(&self.state);
        let changed = state.log_end != Some(end);
        state.log_end = Some(end);
        drop(state);
        if changed {
            self.signal.bump();
        }
    }
    pub(super) fn refuse_reads(&self, error: Error) {
        let reads = std::mem::take(&mut lock(&self.state).reads);
        for request in reads {
            respond(request.reply, request.wake, Err(error.clone()));
        }
    }
    pub(super) fn service_reads(&self, history: &History, end: Result<u64>, durable: u64) {
        let end = match end {
            Ok(end) => end,
            Err(error) => {
                self.refuse_reads(error);
                return;
            }
        };
        self.publish_read_end(end);
        // One quantum per engine service, after acks/admissions. An idle
        // Operation::Service schedules another wake for any remaining requests.
        let next = lock(&self.state).reads.pop_front();
        if let Some(request) = next {
            let run = lock(&self.state).busy;
            // Only the resident engine services this mailbox. Move its bounded
            // encoder slot out so no runtime mutex spans file/media I/O.
            let mut cache = std::mem::take(&mut *lock(&self.read_cache));
            let result = match request.request {
                Read::Live {
                    source,
                    index,
                    offset,
                } => live_part(&self.live, history, end, source, index, offset, &mut cache),
                request => answer(&self.path, history, end, durable, run, request, &mut cache),
            };
            *lock(&self.read_cache) = cache;
            respond(request.reply, request.wake, result);
        }
    }
}
impl Mailbox {
    pub(crate) fn service_reads(&self, history: &History, end: Result<u64>, durable: u64) {
        self.owner.service_reads(history, end, durable);
    }
}
fn delegated(history: &History, dispatch: &lh_core::record::Dispatch) -> Result<Reply> {
    if !dispatch.valid() {
        return Err(Error::new("InvalidDispatch"));
    }
    Ok(Reply::Delegated(history.delegated.contains(dispatch)))
}
fn answer(
    path: &std::path::Path,
    h: &History,
    end: u64,
    durable: u64,
    run: Option<u64>,
    request: Read,
    cache: &mut Cache,
) -> Result<Reply> {
    let revision = [h.epoch, h.revision];
    let changed = || Error::new("ProjectionChanged");
    match request {
        Read::Prompts {
            revision: expected,
            end: captured,
            before,
        } => {
            let before = usize::try_from(before).map_err(|_| changed())?;
            if expected != revision || captured != end || before > h.prompts.len() {
                return Err(changed());
            }
            let start = before.saturating_sub(128);
            let labels = h.prompts[start..before]
                .iter()
                .rev()
                .map(|n| {
                    let text = h.messages[*n].content.as_deref().unwrap_or("");
                    let line = text.lines().next().unwrap_or("");
                    let first = lh_core::text::prefix(line, 256);
                    format!(
                        "{first}{}",
                        if first.len() < line.len() || text.contains('\n') {
                            " …"
                        } else {
                            ""
                        }
                    )
                })
                .collect();
            Ok(Reply::Prompts(projection::Prompts {
                first: (h.prompts.len() - before) as u64,
                next: (start > 0).then_some(start as u64),
                total: h.prompts.len() as u64,
                labels,
            }))
        }
        Read::Preview {
            revision: expected,
            end: captured,
            frame,
            cost,
            media,
        } => {
            if expected != revision || captured != end {
                return Err(changed());
            }
            if !frame.valid() {
                return Err(Error::new("InvalidRecord"));
            }
            Ok(Reply::Preview(crate::projection::project_frame(
                h, &frame, cost, path, &media,
            )?))
        }
        Read::Head => Ok(Reply::Start(Box::new(projection::Start {
            head: head(h, end, h.display_end, false),
            facts: facts(h, end, durable, run),
        }))),
        Read::Before {
            revision: expected,
            index,
        } => {
            if expected != revision {
                return Err(changed());
            }
            let index = usize::try_from(index).map_err(|_| changed())?;
            if index > h.display.len() {
                return Err(changed());
            }
            Ok(Reply::Head(Box::new(head(h, end, index, true))))
        }
        Read::After {
            revision: expected,
            index,
        } => {
            if expected != revision {
                return Err(changed());
            }
            let index = usize::try_from(index).map_err(|_| changed())?;
            if index >= h.display_end {
                return Err(changed());
            }
            let mut through = index + quantum(h.display[index..h.display_end].iter());
            // A byte cut inside a closed call block would import its raw
            // calls, then discard their later summary on the next forward
            // step. Finish through the next safe semantic checkpoint instead.
            // Context ranks are monotone; use the owner's existing index,
            // not a journal scan or another display/parser cache.
            let checkpoint =
                h.display_contexts[..h.display_end].partition_point(|context| *context < through);
            through = checkpoint.saturating_add(1).min(h.display_end);
            let mut next = head(h, end, through, false);
            next.first = h.display_contexts.get(index).copied().unwrap_or(index) as u64;
            Ok(Reply::Head(Box::new(next)))
        }
        Read::Live { .. } | Read::Follow { .. } => Err(Error::new("ProjectionChanged")),
        Read::Facts => Ok(Reply::Facts(Box::new(facts(h, end, durable, run)))),
        Read::Busy => Ok(Reply::Busy(run.is_some())),
        Read::Delegated { dispatch } => delegated(h, &dispatch),
        Read::Record {
            revision: expected,
            index,
            offset,
        } => {
            if expected != revision {
                return Err(changed());
            }
            let item = h
                .display
                .get(usize::try_from(index).map_err(|_| changed())?)
                .ok_or_else(changed)?;
            let part = match item {
                Display::Message {
                    index: message,
                    source,
                } => {
                    let message = h.messages.get(*message).ok_or_else(changed)?;
                    let record = lh_core::wire::message_record(message);
                    cache.part(0, &record, revision, index, *source, offset)?
                }
                Display::Metadata { record, source } => {
                    cache.part(0, record, revision, index, *source, offset)?
                }
            };
            Ok(Reply::Fragment(part))
        }
        Read::Frame {
            revision: expected,
            offset,
        } => {
            if expected != revision {
                return Err(changed());
            }
            Ok(Reply::Fragment(cache.part(
                1,
                &h.frame,
                revision,
                0,
                Source::default(),
                offset,
            )?))
        }
        Read::Message {
            revision: expected,
            index,
            offset,
        } => {
            if expected != revision {
                return Err(changed());
            }
            let n = usize::try_from(index).map_err(|_| changed())?;
            let message = h.messages.get(n).ok_or_else(changed)?;
            Ok(Reply::Fragment(cache.part(
                2,
                message,
                revision,
                index,
                h.sources.get(n).copied().unwrap_or_default(),
                offset,
            )?))
        }
        Read::Child {
            revision: expected,
            end: captured,
            index,
        } => {
            if expected != revision || captured != end {
                return Err(changed());
            }
            let (name, child) = h
                .children
                .iter()
                .nth(usize::try_from(index).map_err(|_| changed())?)
                .ok_or_else(changed)?;
            Ok(Reply::Child(projection::Child {
                name: name.clone(),
                profile: child.profile.clone(),
                sent: child.sent,
                dispatch: h.dispatches.get(name).cloned(),
            }))
        }
    }
}

// Live data stays in the run's lines, not another History/cache. As for
// Record, a continuation reuses only the existing bounded encoder slot.
fn live_part(
    live: &crate::live::Live,
    h: &History,
    end: u64,
    source: projection::LiveSource,
    index: u64,
    offset: u64,
    cache: &mut Cache,
) -> Result<Reply> {
    let changed = || Error::new("ProjectionChanged");
    if source.revision != [h.epoch, h.revision]
        || source.at > end
        || h.sources
            .last()
            .is_some_and(|message| message.end > source.at)
        || source.start > index
        || index >= source.through
        || source.records > h.display.len() as u64
    {
        return Err(changed());
    }
    if let Some(held) = &cache.held
        && held.kind == 3
        && held.revision == source.revision
        && held.index == index
        && held.source.slot == source.run
        && held.source.end <= source.through
    {
        let span = held.source;
        return Ok(Reply::Fragment(cache.part(
            3,
            &(),
            source.revision,
            index,
            span,
            offset,
        )?));
    }
    let (next, line) = live
        .line(source.run, index, source.through)
        .ok_or_else(changed)?;
    if line.at > end {
        return Err(changed());
    }
    let value = projection::LiveLine {
        at: line.at,
        live: lh_core::wire::redact(&line.kind),
    };
    let span = Source {
        start: index,
        end: next,
        slot: source.run,
    };
    Ok(Reply::Fragment(cache.part(
        3,
        &value,
        source.revision,
        index,
        span,
        offset,
    )?))
}

fn facts(h: &History, end: u64, durable: u64, run: Option<u64>) -> projection::Facts {
    let revision = [h.epoch, h.revision];
    projection::Facts {
        end,
        durable,
        revision,
        records: h.display.len() as u64,
        messages: h.messages.len() as u64,
        used_mcp: h.used_mcp,
        used_agent: h.used_agent,
        prompts: h.prompts.len() as u64,
        header: h.header().cloned(),
        settings: h.settings.clone(),
        usage: h.usage.clone(),
        warming: h.warming.clone(),
        warm_requests: h.warm_requests,
        turns: h.turns,
        open: h.open,
        started_ms: h.started_ms,
        ended: h.ended.clone(),
        children: h.children.len() as u64,
        child_names: h.children.keys().take(256).cloned().collect(),
        completed: h.completed,
        run,
        endpoint: h.frame.as_ref().map(|f| f.endpoint.clone()),
        current: current(h),
        activity: run.map(|_| {
            match pending_call(h).map(|call| call.function.name.as_str()) {
                Some("agent") => "agenting",
                Some(_) => "tooling",
                None => "working",
            }
            .to_owned()
        }),
        last_assistant: h
            .messages
            .last()
            .filter(|m| m.role == lh_core::conversation::Role::Assistant)
            .map(|_| (h.messages.len() - 1) as u64),
    }
}

/// One bounded encoded source while its continuations are being served. Without
/// this, N fragments serialize the same giant JSON prefix N times. It is never
/// a history/tail cache and is released as soon as the final part is produced.
#[derive(Default)]
pub(super) struct Cache {
    held: Option<Encoded>,
}
struct Encoded {
    kind: u8,
    revision: [u64; 2],
    index: u64,
    source: Source,
    bytes: Vec<u8>,
}
impl Cache {
    fn part(
        &mut self,
        kind: u8,
        value: &impl serde::Serialize,
        revision: [u64; 2],
        index: u64,
        source: Source,
        offset: u64,
    ) -> Result<projection::Fragment> {
        let matched = self.held.as_ref().is_some_and(|held| {
            (held.kind, held.revision, held.index, held.source) == (kind, revision, index, source)
        });
        if !matched {
            let first = projection::fragment(value, revision, index, source, offset)?;
            if first.next.is_none() {
                return Ok(first);
            }
            // Short reads keep the outstanding source; competing multipart reads replace it.
            self.held = None;
            let bytes = lh_core::json::encode(value, projection::ASSEMBLY_BYTES)
                .map_err(|_| Error::new("ProjectionLimit"))?;
            self.held = Some(Encoded {
                kind,
                revision,
                index,
                source,
                bytes,
            });
        }
        let bytes = &self.held.as_ref().expect("encoded source").bytes;
        let from = usize::try_from(offset).map_err(|_| Error::new("ProjectionOffset"))?;
        if from >= bytes.len() {
            return Err(Error::new("ProjectionOffset"));
        }
        let end = bytes
            .len()
            .min(from.saturating_add(projection::FRAGMENT_BYTES));
        let next = (end < bytes.len()).then_some(end as u64);
        let fragment = projection::Fragment {
            revision,
            index,
            source,
            offset,
            bytes: bytes[from..end].to_vec(),
            next,
        };
        if next.is_none() {
            self.held = None;
        }
        Ok(fragment)
    }
}

/// How many of `items`, in order, one 2MiB service quantum takes. A single
/// legal giant source is explicit; subsequent sources wait for the next
/// interval. Never walk an unbounded metadata suffix.
fn quantum<'a>(items: impl Iterator<Item = &'a Display>) -> usize {
    let (mut bytes, mut taken) = (0u64, 0);
    for item in items {
        let source = item.source();
        let weight = source.end.saturating_sub(source.start).max(1);
        if taken > 0 && bytes.saturating_add(weight) > 2 * 1024 * 1024 {
            break;
        }
        bytes = bytes.saturating_add(weight);
        taken += 1;
        if bytes >= 2 * 1024 * 1024 {
            break;
        }
    }
    taken
}
fn head(h: &History, end: u64, through: usize, older: bool) -> lh_core::Head {
    let mut first = through - quantum(h.display[..through].iter().rev());
    // Tool results and fold headers depend on earlier calls/Policy and spacing.
    // Selecting by byte weight alone can silently turn them into `?` rows.
    // Replay context is an existing owner's in-memory source interval; each
    // transport/service step remains bounded and Core evicts as it folds.
    // Older replay includes the boundary record and its preceding semantic
    // context: that record may close a block whose header lies before it.
    let context = if older {
        first.saturating_sub(1)
    } else {
        first
    };
    first = h.display_contexts.get(context).copied().unwrap_or(first);
    lh_core::Head {
        end,
        first: first as u64,
        records: through as u64,
        total_records: h.display.len() as u64,
        revision: [h.epoch, h.revision],
        open: h.open || through < h.display_end,
        usage: h.usage.clone(),
        warming: h.warming.clone(),
        warm_requests: h.warm_requests,
    }
}

fn pending_call(h: &History) -> Option<&lh_core::conversation::Call> {
    let id = h.transcript.pending().front()?;
    let message = h
        .messages
        .iter()
        .rev()
        .find(|m| m.role == lh_core::conversation::Role::Assistant)?;
    message.tool_calls.iter().find(|c| &c.id == id)
}
fn current(h: &History) -> Option<String> {
    let call = pending_call(h)?;
    use lh_core::conversation::Tool;
    let text = match call.tool(true, true, true) {
        Ok(Tool::Shell(a)) => a.command,
        Ok(Tool::Mcp(a)) => lh_core::conversation::mcp_text(&a),
        Ok(Tool::Agent(a)) => lh_core::conversation::agent_text(&a.action),
        Err(_) => call.function.name.clone(),
    };
    Some(lh_core::text::prefix(&text, 200).to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::conversation::{Call, Function, Message, Role};
    use lh_core::record::{Dispatch, Entry, InputOrigin, Outcome, Record, Settings};
    use lh_host::clock::Clock;
    use lh_host::session::{LOG, Session as Log};
    use serde_json::{Value, json};
    use std::io::Write;
    use std::path::Path;

    fn facts(owner: &Session) -> Box<projection::Facts> {
        let Reply::Facts(facts) = owner.read(Read::Facts).unwrap() else {
            panic!("facts")
        };
        facts
    }
    fn opened(path: &Path, root: &Path) -> Arc<Session> {
        Session::new(path.to_owned(), root.to_owned(), Clock::test(None))
    }
    fn registry(root: &Path) -> Arc<crate::registry::Registry> {
        crate::registry::Registry::new(Some(root.to_owned()), Clock::test(None), false).unwrap()
    }
    fn log_len(path: &Path) -> u64 {
        std::fs::metadata(path.join(LOG)).unwrap().len()
    }
    fn message(role: Role, text: &str) -> Record {
        let message = Message::text(role, text.into());
        Record::Message {
            input: None,
            message,
        }
    }
    fn started() -> Record {
        Record::Started {
            inputs: Vec::new(),
            at_ms: 1,
        }
    }
    fn settings(name: Option<&str>) -> Settings {
        let (name, profile) = (name.map(str::to_owned), "fixture".into());
        Settings {
            name,
            profile,
            effort: None,
            environment: None,
        }
    }
    /// The first input, from the parent `dispatch`.
    fn delegated(text: &str, dispatch: &Dispatch) -> Record {
        let origin = InputOrigin::Parent {
            dispatch: dispatch.clone(),
        };
        let (client, text) = ("0000000000000001".into(), text.into());
        Record::Accepted {
            input: 1,
            client,
            id: 1,
            text,
            at_ms: 0,
            origin,
        }
    }
    fn child(name: &str) -> Record {
        Record::Child {
            name: name.into(),
            profile: "fixture".into(),
            dispatch: None,
        }
    }
    /// The answer to `request` over `log` at its end.
    fn answered(path: &Path, log: &Log, request: Read, cache: &mut Cache) -> Result<Reply> {
        let end = log.bytes();
        answer(path, &log.history, end, end, None, request, cache)
    }
    /// A launch of the profile "chosen" configured under `root`.
    fn chosen(root: &Path) -> lh_host::client::Launch {
        let config = root.join("config.json");
        let chosen = json!({"model":"fixture", "endpoint":"http://127.0.0.1:1/model"});
        lh_testkit::write(
            &config,
            json!({"default":"chosen", "profiles":{"chosen":chosen}}),
        );
        let cfg = lh_host::config::Config::load(&config, None).unwrap();
        lh_host::client::Launch::capture(&cfg).unwrap()
    }

    #[test]
    fn resident_head_and_edit_sources_are_exact_without_a_second_scan_or_watch_change() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        std::fs::create_dir(&path).unwrap();
        let mut log = std::fs::File::create(path.join(LOG)).unwrap();
        let mut bytes = 0u64;
        let mut append = |value: Value| {
            let line = serde_json::to_vec(&value).unwrap();
            let start = bytes;
            log.write_all(&line).unwrap();
            log.write_all(b"\n").unwrap();
            bytes += line.len() as u64 + 1;
            (start, bytes)
        };
        append(
            json!({"type":"session","version":14,"environment":["/bin/sh","-c"],"created_ms":7}),
        );
        append(
            json!({"type":"frame","endpoint":"http://127.0.0.1:1/model", "wire":"chat_completions",
            "model":"fixture","instructions":"private instructions", "tools":[],
            "effort":null,"max_tokens":null,"extra_body":null,"cache_ttl":null}),
        );
        append(
            json!({"type":"settings","profile":"fixture","name":"owner name","effort":null,"environment":null}),
        );
        append(json!({"type":"started","at_ms":9}));
        let user =
            append(json!({"type":"message","message":{"role":"user","content":"kept user"}}));
        append(
            json!({"type":"message","message":{"role":"assistant","content":"removed sentinel", "reasoning":"private thought"}}),
        );
        let done = append(json!({"type":"done","outcome":"completed","error":null,"ms":1}));
        let edit = append(
            json!({"type":"edit","messages":[0,1,{"role":"assistant","content":"inserted answer"}]}),
        );
        log.flush().unwrap();
        drop(log);
        let owner = opened(&path, tmp.path());
        let first = facts(&owner);
        let counts = (first.end, first.durable, first.messages, first.records);
        assert_eq!(counts, (edit.1, edit.1, 3, 2));
        assert_eq!(
            first.settings.as_ref().unwrap().name.as_deref(),
            Some("owner name")
        );
        assert_eq!(first.completed, Some(done.1));
        let initial = owner.resident_facts();
        assert_eq!(
            initial.loaded_bytes, edit.1,
            "one captured streaming owner validation"
        );
        let version = owner.signal.version();
        assert_eq!(facts(&owner).revision, first.revision);
        assert_eq!(
            owner.signal.version(),
            version,
            "read-only queries do not wake watches"
        );
        let record = |revision, index| {
            owner.read(Read::Record {
                revision,
                index,
                offset: 0,
            })
        };
        for (index, span, slot, expected) in
            [(0, user, 0, "kept user"), (1, edit, 2, "inserted answer")]
        {
            let Reply::Fragment(part) = record(first.revision, index).unwrap() else {
                panic!("fragment")
            };
            assert_eq!(
                part.source,
                Source {
                    start: span.0,
                    end: span.1,
                    slot
                }
            );
            assert!(part.next.is_none());
            let value: Value = serde_json::from_slice(&part.bytes).unwrap();
            assert_eq!(value["message"]["content"], expected);
            assert!(value["message"].get("reasoning").is_none());
        }
        assert_eq!(record([0, 0], 0).unwrap_err().name(), "ProjectionChanged");
        let after = owner.resident_facts();
        let loaded = after.loaded_bytes;
        assert_eq!(
            loaded, edit.1,
            "fragment materialization does not revalidate the journal"
        );
        assert_eq!(after.thread, initial.thread);
    }
    fn journal(path: &Path) -> Log {
        use lh_core::record::{Frame, Header};
        let (mut log, _) = Log::open(path).unwrap();
        log.start(
            Header {
                environment: vec!["/bin/sh".into(), "-c".into()].try_into().unwrap(),
                created_ms: 0,
            },
            Frame {
                endpoint: "http://127.0.0.1:1/model".into(),
                wire: lh_core::wire::Wire::ChatCompletions,
                model: "fixture".into(),
                instructions: "private fixture".into(),
                tools: Vec::new(),
                effort: None,
                max_tokens: None,
                extra_body: None,
                cache_ttl: None,
            },
        )
        .unwrap();
        log
    }
    /// Appends to `log` an allowed "agent" call `id` the parent never
    /// finished: delegation of `arguments`, fenced.
    fn delegating(log: &mut Log, id: &str, arguments: String) {
        use lh_core::{policy::Action, record::PolicyRecord};
        let name = "agent".into();
        let mut message = Message::text(Role::Assistant, String::new());
        let function = Function { name, arguments };
        message.tool_calls.push(Call {
            function,
            ..Call::shell(id.into(), "{}".into())
        });
        log.append(Record::Message {
            input: None,
            message,
        })
        .unwrap();
        log.append(Record::Policy(PolicyRecord {
            tool_call_id: id.into(),
            command: None,
            mcp: None,
            agent: Some("fixture".into()),
            decision: Some(Action::Allow),
            rule: None,
            why: None,
            approval: None,
        }))
        .unwrap();
        log.journal
            .fence(lh_host::session::journal::Fence::Policy)
            .unwrap();
    }
    fn interrupted_send(log: &mut Log, name: &str) {
        log.append(started()).unwrap();
        log.append(message(Role::User, "delegate again")).unwrap();
        let arguments = json!({"name":name,"profile":"fixture","prompt":"nested work"});
        delegating(log, "nested", arguments.to_string());
    }
    #[test]
    fn idle_saves_wait_for_one_fence_and_noop_retries_fence_again() {
        use lh_core::wire::Effort;
        use lh_host::{
            client::{Edit, FrameDraft, Reframe},
            session::fault,
        };
        for action in ["edit", "rewind", "reframe", "settings"] {
            for fail in [false, true] {
                let tmp = lh_testkit::tempdir();
                let path = tmp.path().join("session");
                let base = settings(None);
                let mut log = journal(&path);
                log.append(Record::Settings(base.clone())).unwrap();
                log.append(started()).unwrap();
                log.append(message(Role::User, "literal prompt")).unwrap();
                log.append(message(Role::Assistant, "literal reply"))
                    .unwrap();
                log.append(Record::done(&Ok(Outcome::Completed), 1))
                    .unwrap();
                drop(log);
                let launch = chosen(tmp.path());
                let owner = opened(&path, tmp.path());
                let before = facts(&owner);
                let (revision, end) = (before.revision, before.end);
                let save = || match action {
                    "edit" => owner
                        .edit(Edit {
                            revision,
                            end,
                            messages: before.messages,
                            entries: None,
                            instructions: Some("saved editor instructions".into()),
                        })
                        .map(drop),
                    "rewind" => owner.rewind(end, 1).map(drop),
                    "reframe" => owner
                        .reframe(Box::new(Reframe {
                            revision,
                            end,
                            base: Some(base.clone()),
                            now: Settings {
                                profile: "chosen".into(),
                                ..base.clone()
                            },
                            launch: launch.clone(),
                            draft: FrameDraft {
                                instructions: Some("saved frame instructions".into()),
                                ..FrameDraft::default()
                            },
                        }))
                        .map(drop),
                    "settings" => {
                        let now = settings(Some("saved name"));
                        owner
                            .settle(None, Some(&base), &now, Some(Effort::Low))
                            .map(drop)
                    }
                    _ => unreachable!(),
                };
                let (began, release) = if fail {
                    fault::stall_failure(&path, "saved")
                } else {
                    fault::stall(&path, "saved")
                };
                std::thread::scope(|scope| {
                    let release = release;
                    let saving = scope.spawn(save);
                    began.recv_timeout(lh_testkit::HANG).unwrap();
                    assert!(
                        !saving.is_finished(),
                        "{action} acknowledged before its fence"
                    );
                    assert_eq!(lock(&owner.state).log_end, Some(end));
                    if !fail {
                        // A second fence in this transaction would consume this failure.
                        fault::plant(&path, "saved");
                    }
                    release.send(()).unwrap();
                    let result = saving.join().unwrap();
                    assert_eq!(result.is_err(), fail, "{action}: {result:?}");
                });
                if fail {
                    let state = lock(&owner.state);
                    assert!(state.log_failed);
                    assert_eq!(state.log_end, Some(end));
                    drop(state);
                    assert!(!owner.resident_facts().writer);
                } else {
                    let after = facts(&owner);
                    assert!(after.end > end);
                    assert_eq!(
                        after.durable, after.end,
                        "{action} published an unfenced save"
                    );
                    // All fields explicitly supplied, but no record differs. The
                    // retry must still fence rather than trust a readable suffix.
                    let same = after.settings.as_ref().unwrap();
                    assert!(owner.settle(None, None, same, None).is_err());
                }
            }
        }
    }
    #[test]
    fn delegated_evidence_progresses_behind_an_ordinary_read_waiting_on_a_child() {
        use lh_host::session::fault;
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("parent");
        let dispatch = Dispatch {
            turn: 9,
            tool_call_id: "upstream".into(),
            parent_bytes: 12345,
        };
        let mut log = journal(&path);
        log.append(delegated("accepted upstream", &dispatch))
            .unwrap();
        log.append(Record::Acked { inputs: vec![1] }).unwrap();
        interrupted_send(&mut log, "blocked");
        drop(log);
        lh_host::file::create_dir(&path.join("agents")).unwrap();
        let child_path = path.join("agents/blocked");
        let base = settings(None);
        journal(&child_path)
            .append(Record::Settings(base.clone()))
            .unwrap();
        let registry = registry(tmp.path());
        let owner = registry.session(&path).unwrap();
        let child = registry.session(&child_path).unwrap();
        let (began, release) = fault::stall(&child_path, "saved");
        let held = settings(Some("hold the child writer"));
        std::thread::scope(|scope| {
            let release = release;
            let saving = scope.spawn(|| child.settle(None, Some(&base), &held, None));
            began.recv_timeout(lh_testkit::HANG).unwrap();
            let version = child.signal.engine_version();
            let ordinary = scope.spawn(|| owner.read(Read::Facts));
            // The ordinary request has reached its descendant wait before
            // the upstream evidence query is even queued on this owner.
            child.signal.wait_engine(version, lh_testkit::HANG);
            assert_eq!(lock(&child.state).reads.len(), 1);
            let evidence = owner.read(Read::Delegated { dispatch }).unwrap();
            assert!(matches!(evidence, Reply::Delegated(true)));
            assert!(!ordinary.is_finished(), "the child fence is still held");
            release.send(()).unwrap();
            saving.join().unwrap().unwrap();
            assert!(matches!(ordinary.join().unwrap().unwrap(), Reply::Facts(_)));
        });
    }
    /// Appends a completed parent-delegated turn of `text`, first edited
    /// away when `edited`.
    fn delegated_turn(log: &mut Log, text: &str, dispatch: &Dispatch, edited: bool) {
        log.append(delegated(text, dispatch)).unwrap();
        log.append(Record::Started {
            inputs: vec![1],
            at_ms: 0,
        })
        .unwrap();
        let message = Message::text(Role::User, text.into());
        log.append(Record::Message {
            input: Some(1),
            message,
        })
        .unwrap();
        if edited {
            let messages = vec![Entry::Keep(0)];
            log.append(Record::Edit {
                messages,
                frame: None,
            })
            .unwrap();
        }
        log.append(Record::done(&Ok(Outcome::Completed), 1))
            .unwrap();
    }
    #[test]
    fn idle_reopen_repairs_missing_parent_association_from_child_admission_without_a_run() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("parent");
        let mut parent = journal(&path);
        parent
            .append(Record::Started {
                inputs: Vec::new(),
                at_ms: 0,
            })
            .unwrap();
        parent.append(message(Role::User, "delegate")).unwrap();
        let arguments =
            r#"{"name":"worker","profile":"fixture","prompt":"the text is not the identity"}"#;
        delegating(&mut parent, "original", arguments.into());
        let dispatch = Dispatch {
            turn: 1,
            tool_call_id: "original".into(),
            parent_bytes: parent.bytes(),
        };
        let messages = vec![Entry::Keep(0), Entry::Keep(1)];
        parent
            .append(Record::Edit {
                messages,
                frame: None,
            })
            .unwrap();
        drop(parent); // Original call was authored away; no Child/result survived.
        lh_host::file::create_dir(&path.join("agents")).unwrap();
        let child_path = path.join("agents").join("worker");
        let mut child = journal(&child_path);
        delegated_turn(&mut child, "the text is not the identity", &dispatch, false);
        interrupted_send(&mut child, "unavailable");
        drop(child);
        lh_host::file::create_dir(&child_path.join("agents")).unwrap();
        let grandchild_path = child_path.join("agents/unavailable");
        let _foreign_writer = journal(&grandchild_path);
        let registry = registry(tmp.path());
        let owner = registry.session(&path).unwrap();
        let facts = facts(&owner);
        assert_eq!(facts.children, 1);
        assert!(
            registry.resident(&grandchild_path).is_err(),
            "evidence must not create a grandchild owner"
        );
        assert_eq!(facts.turns, 1, "read-only reopen starts no turn");
        assert!(facts.run.is_none());
        assert_eq!(facts.end, facts.durable, "repaired association is synced");
        let (revision, end) = (facts.revision, facts.end);
        let Reply::Child(child) = owner
            .read(Read::Child {
                revision,
                end,
                index: 0,
            })
            .unwrap()
        else {
            panic!("child")
        };
        assert_eq!(child.dispatch, Some(dispatch));
        assert_eq!(child.sent, 1);
        owner.read(Read::Facts).unwrap();
        let records = lh_testkit::records(&path.join(LOG));
        let count = |kind: &str| records.iter().filter(|r| r["type"] == kind).count();
        assert_eq!((count("child"), count("trace")), (1, 0));
        let tool = |r: &&Value| r["type"] == "message" && r["message"]["role"] == "tool";
        assert_eq!(records.iter().filter(tool).count(), 0);
    }
    #[test]
    fn delegated_read_is_exact_durable_evidence_even_after_input_retirement_and_edit() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("child");
        let dispatch = Dispatch {
            turn: 9,
            tool_call_id: "same-id".into(),
            parent_bytes: 12345,
        };
        let mut log = journal(&path);
        delegated_turn(&mut log, "same body", &dispatch, true);
        drop(log);
        let owner = opened(&path, tmp.path());
        let tool_call_id = "different".into();
        for (candidate, expected) in [
            (dispatch.clone(), true),
            (
                Dispatch {
                    turn: 10,
                    ..dispatch.clone()
                },
                false,
            ),
            (
                Dispatch {
                    parent_bytes: 12346,
                    ..dispatch.clone()
                },
                false,
            ),
            (
                Dispatch {
                    tool_call_id,
                    ..dispatch
                },
                false,
            ),
        ] {
            let reply = owner
                .read(Read::Delegated {
                    dispatch: candidate,
                })
                .unwrap();
            assert!(matches!(reply, Reply::Delegated(actual) if actual == expected));
        }
        let loaded = owner.resident_facts().loaded_bytes;
        owner.read(Read::Facts).unwrap();
        let reloaded = owner.resident_facts().loaded_bytes;
        assert_eq!(reloaded, loaded, "queries reuse the validated owner fold");
    }
    #[test]
    fn replacement_creation_refuses_old_frame_continuation_and_never_reuses_old_literal_bytes() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let framed = |sentinel: &str| {
            let mut log = journal(&path);
            let mut frame = log.history.frame.clone().unwrap();
            frame.instructions = sentinel.repeat(8192);
            log.frame(frame).unwrap();
            let revision = [log.history.epoch, log.history.revision];
            (log, revision)
        };
        let (old, revision) = framed("OLD-INSTRUCTIONS-SENTINEL ");
        assert_ne!(revision[0], 0, "creation allocates a lifetime identity");
        let mut cache = Cache::default();
        let frame = |revision, offset| Read::Frame { revision, offset };
        let Reply::Fragment(part) = answered(&path, &old, frame(revision, 0), &mut cache).unwrap()
        else {
            panic!("fragment");
        };
        let continuation = part.next.expect("fixture must span multiple fragments");
        drop(old);
        // A directory without a log is not a new session: replace it whole.
        std::fs::remove_dir_all(&path).unwrap();
        let (new, current) = framed("NEW-INSTRUCTIONS-SENTINEL ");
        let same = "only lifetime identity distinguishes this replacement";
        assert_eq!(revision[1], current[1], "{same}");
        assert_ne!(revision[0], current[0]);
        let stale = answered(&path, &new, frame(revision, continuation), &mut cache);
        assert_eq!(stale.unwrap_err().name(), "ProjectionChanged");
        let read = |offset| match answered(&path, &new, frame(current, offset), &mut cache)? {
            Reply::Fragment(part) => Ok(part),
            _ => panic!("fragment"),
        };
        let (decoded, _, _) =
            projection::assemble::<Option<lh_core::record::Frame>>(current, 0, read).unwrap();
        let expected = "NEW-INSTRUCTIONS-SENTINEL ".repeat(8192);
        assert_eq!(decoded.unwrap().instructions, expected);
    }
    #[test]
    fn private_prompt_pages_are_bounded_and_restart_on_append_or_edit() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let mut log = journal(&path);
        log.append(started()).unwrap();
        for n in 0..257 {
            let text = if n == 256 {
                "😀".repeat(100)
            } else {
                format!("prompt-{n:03}")
            };
            log.append(message(Role::User, &text)).unwrap();
        }
        let revision = [log.history.epoch, log.history.revision];
        let end = log.bytes();
        let mut cache = Cache::default();
        let mut page = |log: &Log, revision, end, before| {
            let request = Read::Prompts {
                revision,
                end,
                before,
            };
            answered(&path, log, request, &mut cache).map(|reply| match reply {
                Reply::Prompts(page) => page,
                _ => panic!("page"),
            })
        };
        let first = page(&log, revision, end, 257).unwrap();
        let shape = (first.first, first.total, first.next, first.labels.len());
        assert_eq!(shape, (0, 257, Some(129), 128));
        assert_eq!(first.labels[0], format!("{} …", "😀".repeat(64)));
        assert_eq!(first.labels[127], "prompt-129");
        let second = page(&log, revision, end, 129).unwrap();
        assert_eq!(
            (second.first, second.next, second.labels.len()),
            (128, Some(1), 128)
        );
        assert_eq!(second.labels[0], "prompt-128");
        assert_eq!(second.labels[127], "prompt-001");
        log.append(message(Role::User, "after capture")).unwrap();
        let stale = page(&log, revision, end, 1).unwrap_err();
        assert_eq!(stale.name(), "ProjectionChanged");
        let messages = vec![Entry::Keep(0), Entry::Keep(1)];
        log.append(Record::Edit {
            frame: None,
            messages,
        })
        .unwrap();
        assert_eq!(log.history.prompts, [1]);
        let current = [log.history.epoch, log.history.revision];
        let last = page(&log, current, log.bytes(), 1).unwrap();
        assert_eq!((last.first, last.next, last.total), (0, None, 1));
        assert_eq!(last.labels, ["prompt-000"]);
    }
    #[test]
    fn owner_frame_preview_settlement_and_edit_share_one_validated_fold() {
        use lh_core::wire::Effort;
        use lh_host::client::{Edit, FrameDraft, Reframe};
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let mut log = journal(&path);
        let base = Settings {
            environment: Some(vec!["/bin/sh".into(), "-c".into()].try_into().unwrap()),
            ..settings(Some("original name"))
        };
        log.append(Record::Settings(base.clone())).unwrap();
        log.append(started()).unwrap();
        log.append(message(Role::User, "literal user")).unwrap();
        let mut reply = Message::text(Role::Assistant, "literal reply".into());
        reply.reasoning = Some("private reasoning".into());
        log.append(Record::Message {
            input: None,
            message: reply,
        })
        .unwrap();
        log.append(Record::done(&Ok(Outcome::Completed), 3))
            .unwrap();
        let initial_end = log.bytes();
        let mut frame = log.history.frame.clone().unwrap();
        drop(log);
        let owner = opened(&path, tmp.path());
        let first = facts(&owner);
        assert_eq!(first.prompts, 1);
        assert_eq!(owner.resident_facts().loaded_bytes, initial_end);
        let replaced = "explicitly replaced instructions";
        frame.effort = Some(Effort::Low);
        frame.instructions = replaced.into();
        let Reply::Preview(preview) = owner
            .read(Read::Preview {
                revision: first.revision,
                end: first.end,
                frame: Box::new(frame.clone()),
                cost: None,
                media: Vec::new(),
            })
            .unwrap()
        else {
            panic!("preview");
        };
        assert_eq!(preview.fields, ["effort", "instructions"]);
        assert_eq!(preview.unsent, 0);
        assert_eq!(
            preview.note().as_deref(),
            Some("changes effort, instructions; re-reads the conversation, size unknown")
        );
        let launch = chosen(tmp.path());
        let instructions = Some(replaced.into());
        let draft = FrameDraft {
            whole: false,
            effort: Some(Effort::Low),
            instructions,
        };
        let now = Settings {
            profile: "chosen".into(),
            ..base.clone()
        };
        let reframe = |base| Reframe {
            revision: first.revision,
            end: first.end,
            base,
            now: now.clone(),
            launch: launch.clone(),
            draft: draft.clone(),
        };
        let written = owner
            .reframe(Box::new(reframe(Some(base))))
            .unwrap()
            .unwrap();
        assert_eq!(written.0, initial_end);
        let after = facts(&owner);
        assert_eq!(after.settings.as_ref(), Some(&now));
        assert_ne!(after.revision, first.revision);
        let stale = owner.reframe(Box::new(reframe(None))).unwrap_err();
        assert_eq!(stale.name(), "SessionChanged");
        let added = Entry::New(Box::new(Message::text(Role::User, "editor added".into())));
        let entries = vec![Entry::Keep(0), Entry::Keep(1), Entry::Keep(2), added];
        let atomic = "one atomic editor replacement";
        let edited = owner
            .edit(Edit {
                revision: after.revision,
                end: after.end,
                messages: after.messages,
                entries: Some(entries),
                instructions: Some(atomic.into()),
            })
            .unwrap();
        assert_eq!(edited.0, after.end);
        let last = facts(&owner);
        assert_eq!((last.messages, last.prompts), (4, 2));
        let revision = last.revision;
        let Reply::Fragment(part) = owner
            .read(Read::Frame {
                revision,
                offset: 0,
            })
            .unwrap()
        else {
            panic!("frame");
        };
        let frame: Option<lh_core::record::Frame> = lh_core::json::parse(&part.bytes).unwrap();
        assert_eq!(frame.unwrap().instructions, atomic);
        let records = lh_host::session::range(&owner.path, edited.0, edited.1).unwrap();
        assert_eq!(
            records.len(),
            1,
            "one atomic record, not adjacent Edit and Frame"
        );
        assert!(
            matches!(&records[0].1, Record::Edit { frame: Some(frame), messages } if frame.instructions == atomic && messages.len() == 4)
        );
        let read = Read::Message {
            revision,
            index: 3,
            offset: 0,
        };
        let Reply::Fragment(part) = owner.read(read).unwrap() else {
            panic!("message");
        };
        let value: Value = serde_json::from_slice(&part.bytes).unwrap();
        assert_eq!(value["content"], "editor added");
        let loaded = owner.resident_facts().loaded_bytes;
        assert_eq!(loaded, initial_end, "no settlement/editor rescan");
    }
    #[test]
    fn stalled_failed_done_warm_and_saved_neither_seed_nor_follow_unapplied_bytes() {
        use lh_core::projection::{Follow, Item};
        use lh_core::record::{Attempt, Warm};
        use lh_host::session::{
            fault,
            journal::{Fence, Sync},
        };
        use std::sync::atomic::AtomicU64;
        for kind in ["done", "warm", "saved"] {
            let tmp = lh_testkit::tempdir();
            let path = tmp.path().join("session");
            let mut log = journal(&path);
            log.append(started()).unwrap();
            log.append(Record::Settings(settings(Some("applied later"))))
                .unwrap();
            // This healthy Later record is applied beyond durable. Using durable
            // as the general snapshot fence would be independently wrong.
            let a = log_len(&path);
            assert_eq!(log.bytes(), a);
            assert!(log.journal.durable_end() < a);
            let clock = Clock::test(None);
            let owner = Session::new(path.clone(), tmp.path().to_owned(), clock.clone());
            let mailbox = Mailbox {
                effect_version: 0,
                reported: Arc::new(AtomicU64::new(a)),
                run: owner.target(1, Some(a)),
                owner: owner.clone(),
                clock,
                interactive: false,
                final_end: None,
            };
            let mut cache = Cache::default();
            let durable = log.journal.durable_end();
            let seeded = answer(
                &path,
                &log.history,
                a,
                durable,
                Some(1),
                Read::Head,
                &mut cache,
            );
            let Reply::Start(seed) = seeded.unwrap() else {
                panic!("seed")
            };
            assert_eq!(seed.head.end, a);
            assert!(seed.head.open);
            let saved = "saved only after a successful fence";
            let record = match kind {
                "done" => Record::done(&Ok(Outcome::Completed), 37),
                "saved" => {
                    let mut frame = log.history.frame.clone().unwrap();
                    frame.instructions = saved.into();
                    Record::Frame(frame)
                }
                _ => Record::Warm(Warm {
                    at_ms: 11,
                    phase: lh_core::warming::Phase::Idle,
                    source: a,
                    exchange: Attempt {
                        attempt: 1,
                        http_status: 200,
                        body_sha256: "0123456789abcdef".into(),
                        usage: Some(
                            lh_core::usage::Usage::parse(
                                &json!({"prompt_tokens":29,"completion_tokens":3,"cost":0.125}),
                            )
                            .unwrap(),
                        ),
                        ..Attempt::default()
                    },
                }),
            };
            let mut literal = serde_json::to_vec(&record).unwrap();
            literal.push(b'\n');
            let b = a + literal.len() as u64;
            let (began, release) = fault::stall_failure(&path, kind);
            let mut status = lh_host::client::Status {
                incarnation: "fixture".into(),
                warming: Default::default(),
                busy: None,
                seen: Some(a),
                queued: Vec::new(),
                questions: Vec::new(),
                returned: Vec::new(),
                failure: None,
                ended: None,
                warnings: Vec::new(),
                log_failed: false,
            };
            let live = crate::live::Live::default();
            let mut cursor = Follow {
                log: seed.head.end,
                ..Follow::default()
            };
            // What following through the applied length `status` names
            // reads, and where it stays.
            let mut read = |status: &lh_host::client::Status| {
                let end = status.seen.unwrap();
                let read = live.follow(&path, end, cursor, 0).unwrap();
                cursor = read.cursor;
                (read.items, cursor.log)
            };
            let mut follow = |status: &lh_host::client::Status| {
                let (items, at) = read(status);
                (items.is_empty(), at)
            };
            std::thread::scope(|scope| {
                // Release on assertion unwind before the scope joins the writer.
                let release = release;
                let failed = scope.spawn(move || {
                    let result = if kind == "saved" {
                        log.append_with(record, Sync::Fence(Fence::Saved))
                    } else {
                        log.append(record)
                    };
                    assert!(result.is_err());
                    log
                });
                began.recv_timeout(lh_testkit::HANG).unwrap();
                let physical = std::fs::read(path.join(LOG)).unwrap();
                assert_eq!(physical.len() as u64, b);
                assert_eq!(&physical[a as usize..], literal);
                let (reply, receive) = mpsc::sync_channel(1);
                let request = Request {
                    request: Read::Head,
                    reply,
                    wake: None,
                };
                lock(&owner.state).reads.push_back(request);
                let fenced = follow(&status);
                assert_eq!(
                    fenced,
                    (true, a),
                    "ordinary no-live follower is fenced during sync"
                );
                release.send(()).unwrap();
                let log = failed.join().unwrap();
                assert_eq!((log.journal.end(), log.bytes()), (b, a));
                assert!(log.journal.durable_end() < b);
                assert!(log.history.open);
                assert_eq!(log.history.warm_requests, 0);
                // Same mailbox boundary as Host::service_reads, before releasing
                // the active failed journal. A queued read must not succeed at B.
                let (end, durable) = (log.journal.projection_end(), log.journal.durable_end());
                mailbox.service_reads(&log.history, end, durable);
                let refused = receive.recv_timeout(lh_testkit::HANG).unwrap();
                assert_eq!(refused.unwrap_err().name(), "LogFailed");
                status.log_failed = true;
                assert_eq!(follow(&status), (true, a));
            });
            let mut recovered = Log::existing(&path).unwrap();
            recovered.load(&lh_host::cancel::Flag::new(false)).unwrap();
            assert_eq!(recovered.bytes(), b);
            let history = &recovered.history;
            match kind {
                "done" => {
                    assert!(!history.open);
                    assert_eq!(history.completed, Some(b));
                }
                "saved" => assert_eq!(history.frame.as_ref().unwrap().instructions, saved),
                _ => {
                    assert_eq!(history.warm_requests, 1);
                    let warming = &history.warming;
                    assert_eq!((warming.prompt, warming.completion), (29, 3));
                }
            }
            status.seen = Some(b);
            let (applied, _) = read(&status);
            assert_eq!(applied.len(), 1);
            let Item::Record { end, record } = &applied[0] else {
                panic!("literal recovery record")
            };
            assert_eq!(*end, b);
            match record {
                Record::Done { ms: 37, .. } if kind == "done" => {}
                Record::Warm(warm) if kind == "warm" => {
                    assert_eq!(warm.exchange.usage.as_ref().unwrap().prompt_tokens, 29);
                }
                Record::Frame(frame) if kind == "saved" => assert_eq!(frame.instructions, saved),
                _ => panic!("literal recovery record"),
            }
            let (again, _) = read(&status);
            assert!(again.is_empty(), "recovery is followed exactly once");
        }
    }
    #[test]
    fn cold_nonclaiming_status_publishes_only_the_validated_fold_boundary() {
        use lh_core::projection::{Follow, Item};
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        journal(&path)
            .append(message(Role::User, "literal cold prompt"))
            .unwrap();
        let a = log_len(&path);
        // A torn physical suffix cannot become the published follow fence.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(path.join(LOG))
            .unwrap();
        file.write_all(b"{\"type\":\"done\"").unwrap();
        let owner = opened(&path, tmp.path());
        owner.attach("reader", None).unwrap();
        assert!(lock(&owner.state).log_end.is_none());
        let status = owner.status("reader", 0, 0, false).unwrap();
        assert_eq!(status.seen, Some(a));
        assert!(status.returned.is_empty());
        let recovered = lock(&owner.state).recovery_loaded;
        assert!(
            !recovered,
            "reading a boundary does not recover/claim input"
        );
        let read = (owner.live)
            .follow(&path, status.seen.unwrap(), Follow::default(), 0)
            .unwrap();
        assert_eq!(read.cursor.log, a);
        let prompts = read.items.iter().filter(|item| matches!(item, Item::Record { record: Record::Message { message, .. }, .. } if message.content.as_deref() == Some("literal cold prompt")));
        assert_eq!(prompts.count(), 1);
        let loaded = owner.resident_facts().loaded_bytes;
        owner.status("reader", 0, 0, false).unwrap();
        let reloaded = owner.resident_facts().loaded_bytes;
        assert_eq!(reloaded, loaded, "one cold validation, no second History");
    }
    #[test]
    fn sorted_child_continuations_restart_after_insertion_or_fact_update() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let mut log = journal(&path);
        for index in 0..257 {
            log.append(child(&format!("c{index:03}"))).unwrap();
        }
        let mut cache = Cache::default();
        let mut read = |log: &Log, request| {
            let (end, durable) = (log.bytes(), log.journal.durable_end());
            answer(&path, &log.history, end, durable, None, request, &mut cache)
        };
        let facts = |reply: Result<Reply>| match reply.unwrap() {
            Reply::Facts(facts) => facts,
            _ => panic!("facts"),
        };
        let captured = facts(read(&log, Read::Facts));
        assert_eq!(captured.children, 257);
        let names: Vec<_> = (0..256).map(|n| format!("c{n:03}")).collect();
        assert_eq!(captured.child_names, names);
        let at = |facts: &projection::Facts, index| Read::Child {
            revision: facts.revision,
            end: facts.end,
            index,
        };
        let Reply::Child(last) = read(&log, at(&captured, 256)).unwrap() else {
            panic!("child")
        };
        assert_eq!((last.name.as_str(), last.sent), ("c256", 1));
        log.append(child("a")).unwrap();
        assert_eq!(
            [log.history.epoch, log.history.revision],
            captured.revision,
            "the edit revision intentionally does not change"
        );
        let stale = read(&log, at(&captured, 256)).unwrap_err();
        assert_eq!(stale.name(), "ProjectionChanged");
        let next = facts(read(&log, Read::Facts));
        let Reply::Child(first) = read(&log, at(&next, 255)).unwrap() else {
            panic!("child")
        };
        assert_eq!(first.name, "c254");
        log.append(child("b")).unwrap();
        let inserted = read(&log, at(&next, 256)).unwrap_err();
        let silent = "an insertion between individual indices cannot silently duplicate";
        assert_eq!(inserted.name(), "ProjectionChanged", "{silent}");
        let next = facts(read(&log, Read::Facts));
        log.append(child("c256")).unwrap();
        let updated = read(&log, at(&next, 258)).unwrap_err();
        let fenced = "existing child sent/dispatch facts are fenced too";
        assert_eq!(updated.name(), "ProjectionChanged", "{fenced}");
    }
    #[test]
    fn fragment_cache_survives_interleaved_short_reads_without_reserializing() {
        use std::cell::Cell;
        struct CountingSerialize<'a> {
            literal: &'a str,
            calls: &'a Cell<usize>,
        }
        impl serde::Serialize for CountingSerialize<'_> {
            fn serialize<S: serde::Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                self.calls.set(self.calls.get() + 1);
                serializer.serialize_str(self.literal)
            }
        }
        let literal = "literal body ".repeat(20_000) + "FULL-TAIL-SENTINEL";
        // Independent literal JSON bytes: no cache/fragment/serde encoder is the oracle.
        let mut expected = b"\"".to_vec();
        for _ in 0..20_000 {
            expected.extend_from_slice(b"literal body ");
        }
        expected.extend_from_slice(b"FULL-TAIL-SENTINEL\"");
        let calls = Cell::new(0);
        let value = CountingSerialize {
            literal: &literal,
            calls: &calls,
        };
        let source = Source {
            start: 1,
            end: 900_000,
            slot: 4,
        };
        let mut cache = Cache::default();
        let first = cache.part(0, &value, [3, 7], 9, source, 0).unwrap();
        let initial_calls = calls.get();
        assert!(initial_calls > 0);
        let (mut actual, mut next) = (first.bytes, first.next);
        assert!(next.is_some());
        let mut short_index = 10;
        while let Some(offset) = next {
            let short_source = Source {
                start: short_index,
                end: short_index + 1,
                slot: 0,
            };
            let short = cache.part(0, &"short literal", [3, 7], short_index, short_source, 0);
            let short = short.unwrap();
            assert_eq!(
                (short.bytes.as_slice(), short.next),
                (&b"\"short literal\""[..], None)
            );
            let part = cache.part(0, &value, [3, 7], 9, source, offset).unwrap();
            actual.extend_from_slice(&part.bytes);
            next = part.next;
            assert_eq!(calls.get(), initial_calls);
            short_index += 1;
        }
        assert!(actual.ends_with(b"FULL-TAIL-SENTINEL\""));
        assert_eq!(actual, expected);
        assert!(cache.held.is_none());
    }
    #[test]
    fn fragment_cache_rejects_bad_offsets_and_oversized_competing_encodings() {
        use projection::ASSEMBLY_BYTES;
        let mut cache = Cache::default();
        let source = Source::default();
        // Two JSON quotes make this exactly the assembly cap.
        let mut literal = "x".repeat(ASSEMBLY_BYTES - 2);
        let first = cache.part(0, &literal, [3, 7], 9, source, 0).unwrap();
        assert!(first.next.is_some());
        assert_eq!(cache.held.as_ref().unwrap().bytes.len(), ASSEMBLY_BYTES);
        let beyond = cache.part(0, &literal, [3, 7], 9, source, ASSEMBLY_BYTES as u64);
        assert_eq!(beyond.unwrap_err().name(), "ProjectionOffset");
        assert!(cache.held.is_some());
        literal.push('x');
        let oversized = cache.part(0, &literal, [3, 7], 10, source, 0);
        assert_eq!(oversized.unwrap_err().name(), "ProjectionLimit");
        assert!(cache.held.is_none());
    }
    #[test]
    fn fragment_cache_is_bounded_kind_fenced_and_released_at_completion() {
        let mut cache = Cache::default();
        let source = Source {
            start: 1,
            end: 900_000,
            slot: 4,
        };
        let private = "private".repeat(20_000);
        let public = "visible".repeat(20_000);
        let first = cache.part(2, &private, [3, 7], 9, source, 0).unwrap();
        assert!(cache.held.as_ref().unwrap().bytes.len() <= projection::ASSEMBLY_BYTES);
        let mut offset = first.next;
        assert!(offset.is_some());
        while let Some(at) = offset {
            let part = cache.part(0, &public, [3, 7], 9, source, at).unwrap();
            assert_eq!(
                part,
                projection::fragment(&public, [3, 7], 9, source, at).unwrap()
            );
            offset = part.next;
        }
        assert!(cache.held.is_none());
    }
    #[test]
    fn engine_only_nudges_do_not_fabricate_public_changes() {
        let signal = super::super::Signal::new(None);
        let (public, engine) = (signal.version(), signal.engine_version());
        signal.nudge();
        assert_eq!(
            (signal.version(), signal.engine_version()),
            (public, engine + 1)
        );
        signal.bump();
        assert_eq!(
            (signal.version(), signal.engine_version()),
            (public + 1, engine + 2)
        );
    }
    #[test]
    fn live_source_reads_lines_in_fragments_redacts_reasoning_and_fences_canonical_commit() {
        use lh_core::live::{Chunk, Kind};
        use lh_host::session::physical::measured::Observer;
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let mut log = journal(&path);
        log.append(started()).unwrap();
        log.append(message(Role::User, "literal input")).unwrap();
        let revision = [log.history.epoch, log.history.revision];
        let at = log.bytes();
        let live = crate::live::Live::default();
        live.begin(7, at);
        let delta = |kind, content: String| Kind::Delta {
            kind,
            content,
            elapsed_ms: None,
        };
        live.append(delta(
            Chunk::Reasoning,
            "PRIVATE REASONING MUST NOT CROSS".into(),
        ));
        live.append(delta(Chunk::Text, "é中".repeat(30_000)));
        let through = live.lines().len() as u64;
        let records = log.history.display.len() as u64;
        let source = projection::LiveSource {
            revision,
            at,
            run: 7,
            start: 0,
            through,
            records,
        };
        let observed = Observer::new(tmp.path());
        let mut seed = projection::LiveSeed::new(source).unwrap();
        let mut cache = Cache::default();
        let part = |log: &Log, source, index, offset, cache: &mut Cache| {
            let end = log.bytes();
            live_part(&live, &log.history, end, source, index, offset, cache)
        };
        let (mut text, mut fragments) = (String::new(), 0);
        while let Some((index, offset)) = seed.pending() {
            let Reply::Fragment(part) = part(&log, source, index, offset, &mut cache).unwrap()
            else {
                panic!("live fragment");
            };
            assert!(part.bytes.len() <= projection::FRAGMENT_BYTES);
            fragments += 1;
            match seed.push(part).unwrap().map(|(_, line)| line.live) {
                Some(Kind::Delta {
                    kind: Chunk::Text,
                    content,
                    ..
                }) => text.push_str(&content),
                Some(Kind::Delta {
                    kind: Chunk::Reasoning,
                    content,
                    ..
                }) => {
                    assert!(content.is_empty())
                }
                Some(_) => panic!("only fixture deltas"),
                None => {}
            }
        }
        assert_eq!(text, "é中".repeat(30_000));
        assert!(fragments > 2);
        assert!(
            cache.held.is_none(),
            "no retained live reply after completion"
        );
        let read = observed.counts();
        assert_eq!((read.journal, read.validation), (0, 0), "no log read");
        // A metadata append cannot change this immutable pending prefix.
        log.append(Record::Attempt(lh_core::record::Attempt {
            attempt: 1,
            body_sha256: "0".repeat(16),
            ..Default::default()
        }))
        .unwrap();
        assert!(part(&log, source, 0, 0, &mut cache).is_ok());
        log.append(message(Role::Assistant, "canonical replacement"))
            .unwrap();
        assert_eq!(
            part(&log, source, 0, 0, &mut cache).unwrap_err().name(),
            "ProjectionChanged"
        );
    }
    #[test]
    fn forward_descriptor_finishes_the_source_context_before_importing_closed_calls() {
        use lh_core::conversation::{Status, ToolResult};
        let mut h = History::default();
        let mut call = Message::text(Role::Assistant, String::new());
        let command = r#"{"command":"printf literal"}"#;
        call.tool_calls
            .push(Call::shell("one".into(), command.into()));
        let result = ToolResult {
            exit_code: Some(0),
            ..ToolResult::new(Status::Exited)
        };
        let text = |role, text: &str| Message::text(role, text.into());
        let records = [
            text(Role::User, "first"),
            call,
            Message::tool("one".into(), result, String::new()),
            text(Role::Assistant, "answer"),
            text(Role::User, "checkpoint"),
            text(Role::Assistant, "later"),
        ];
        const MIB: u64 = 1024 * 1024;
        for (index, message) in (0u64..).zip(records) {
            let source = Source {
                start: index * MIB,
                end: (index + 1) * MIB,
                slot: 0,
            };
            h.commit_source(
                Record::Message {
                    input: None,
                    message,
                },
                source,
            );
        }
        assert_eq!(h.display_contexts, [0, 0, 0, 0, 4, 5]);
        let after = Read::After {
            revision: [h.epoch, h.revision],
            index: 1,
        };
        let reply = answer(
            Path::new("unused"),
            &h,
            6 * MIB,
            6 * MIB,
            None,
            after,
            &mut Cache::default(),
        );
        let Reply::Head(head) = reply.unwrap() else {
            panic!("head");
        };
        assert_eq!(
            (head.first, head.records),
            (0, 5),
            "include the group-closing checkpoint, not a half-folded call interval"
        );
        assert!(head.open, "newer coverage remains");
    }
}
