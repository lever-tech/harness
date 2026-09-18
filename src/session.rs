//! One locked append log. Loading history never executes or repairs anything.
use crate::{
    cancel::{self, Flag},
    config::{self, Wire},
    conversation::{self, Call, Message, Role, Transcript, Usage},
    error::{Error, Result},
    json, output,
    policy::{self, Approval, Decision},
    private::{self, Directory},
    responses,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

const LOG: &str = "conversation.jsonl";
const RECORD_LIMIT: usize = 16 * 1024 * 1024;
const HISTORY_LIMIT: usize = 64 * 1024 * 1024;
const RECORD_COUNT_LIMIT: usize = 16_384;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Header {
    pub endpoint: String,
    pub model: String,
    pub wire: Wire,
    pub auth_mode: String,
    pub cwd: PathBuf,
    pub shell: PathBuf,
    pub instructions: String,
    pub policy_file: PathBuf,
}
impl Header {
    fn validate(&self) -> Result<()> {
        let endpoint = url::Url::parse(&self.endpoint).map_err(|_| Error::new("InvalidSession"))?;
        if self.endpoint.len() > 4096
            || !matches!(endpoint.scheme(), "http" | "https")
            || endpoint.host_str().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || !config::valid_text(&self.model, 256)
            || !matches!(self.auth_mode.as_str(), "external" | "chatgpt")
            || (self.auth_mode == "chatgpt"
                && (self.wire != Wire::OpenaiResponses || self.endpoint != config::CODEX_ENDPOINT))
            || self.instructions.len() > 256 * 1024
            || !self.cwd.is_absolute()
            || !self.shell.is_absolute()
            || !self.policy_file.is_absolute()
        {
            return Err(Error::new("InvalidSession"));
        }
        for path in [&self.cwd, &self.shell, &self.policy_file] {
            if config::resolve(Path::new("/"), path)? != *path {
                return Err(Error::new("InvalidSession"));
            }
        }
        Ok(())
    }
    fn matches(&self, other: &Self) -> bool {
        self.endpoint == other.endpoint
            && self.model == other.model
            && self.wire == other.wire
            && self.auth_mode == other.auth_mode
            && self.cwd == other.cwd
            && self.shell == other.shell
            && self.instructions == other.instructions
        // The old policy path is provenance, never current authority.
    }
}

pub struct Session {
    pub dir: Directory,
    log: File,
    pub failed: bool,
    bytes: usize,
    records: usize,
}
impl Session {
    pub fn open(path: &Path) -> Result<(Self, bool)> {
        let (dir, created) = match Directory::create(path) {
            Ok(dir) => (dir, true),
            Err(error) if error.name() == "PathAlreadyExists" => (Directory::open(path)?, false),
            Err(error) => return Err(error),
        };
        // An existing directory without a log is not an empty/new session.
        let log = dir.file(LOG, created, true)?;
        if !private::lock(&log, true)? {
            return Err(Error::new("SessionBusy"));
        }
        Ok((
            Self {
                dir,
                log,
                failed: false,
                bytes: 0,
                records: 0,
            },
            created,
        ))
    }
    pub fn load(
        &mut self,
        expected: &Header,
        context_bytes: usize,
        flag: &Flag,
    ) -> Result<History> {
        let history = scan(&self.dir, &mut self.log, None, Some(context_bytes), flag)?;
        history.report.check()?;
        if !history
            .header
            .as_ref()
            .ok_or(Error::new("InvalidSession"))?
            .matches(expected)
        {
            return Err(Error::new("SessionConfigMismatch"));
        }
        self.bytes = history.bytes;
        self.records = history.records;
        // The exclusive lock covers both scanning and appending. Never truncate.
        self.log.seek(SeekFrom::End(0))?;
        Ok(history)
    }
    pub fn start(&mut self, header: &Header) -> Result<()> {
        header.validate()?;
        let mut record = serde_json::to_value(header)?;
        record["version"] = 1.into();
        record["type"] = "session".into();
        self.append(&record)
    }
    pub fn append(&mut self, value: &impl Serialize) -> Result<()> {
        if self.failed {
            return Err(Error::new("LogFailed"));
        }
        // Include the newline in the same bound used by the reader.
        let bytes = json::encode(value, RECORD_LIMIT - 1)?;
        if self.records == RECORD_COUNT_LIMIT || bytes.len() + 1 > HISTORY_LIMIT - self.bytes {
            return Err(Error::new("HistoryLimit"));
        }
        self.failed = true;
        self.log.write_all(&bytes)?;
        self.log.write_all(b"\n")?;
        self.log.flush()?;
        self.bytes += bytes.len() + 1;
        self.records += 1;
        self.failed = false;
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Record {
    Session(Header),
    Message {
        message: Message,
        usage: Option<Usage>,
        policy_file: Option<PathBuf>,
    },
    Policy {
        tool_call_id: String,
        command: String,
        cwd: PathBuf,
        decision: Option<Decision>,
        approval: Option<Approval>,
        not_executed: Option<String>,
    },
    Partial {
        content: String,
        http_status: u16,
        error_name: String,
        executable: bool,
    },
    Final {
        outcome: Outcome,
        error_name: Option<String>,
    },
}
#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Completed,
    ApprovalRequired,
    StepLimit,
    Failed,
}

#[derive(Default)]
struct Report {
    missing_header: bool,
    incomplete_tail: bool,
    missing_final: bool,
    missing_tool_results: usize,
    missing_artifacts: usize,
    turns: usize,
}
impl Report {
    fn check(&self) -> Result<()> {
        let error = if self.incomplete_tail {
            Some("IncompleteRecord")
        } else if self.missing_header {
            Some("InvalidSession")
        } else if self.missing_final {
            Some("MissingFinal")
        } else if self.missing_tool_results != 0 {
            Some("MissingToolResult")
        } else if self.missing_artifacts != 0 {
            Some("MissingArtifact")
        } else {
            None
        };
        error.map_or(Ok(()), |name| Err(Error::new(name)))
    }
}
pub struct History {
    header: Option<Header>,
    pub messages: Vec<Message>,
    pub tool_index: usize,
    pub usage: conversation::UsageTotal,
    report: Report,
    bytes: usize,
    records: usize,
}
enum ExpectedResult {
    Execution,
    Skipped(&'static str),
}

fn scan(
    dir: &Directory,
    log: &mut File,
    mut out: Option<&mut dyn Write>,
    context_limit: Option<usize>,
    flag: &Flag,
) -> Result<History> {
    if log.metadata()?.len() > HISTORY_LIMIT as u64 {
        return Err(Error::new("HistoryLimit"));
    }
    let mut reader = BufReader::new(log);
    let mut header: Option<Header> = None;
    let mut messages = Vec::new();
    let mut transcript = Transcript::default();
    let mut pending = VecDeque::<Call>::new();
    let mut expected_result = None;
    let mut report = Report {
        missing_header: true,
        missing_final: true,
        ..Report::default()
    };
    let mut turn_open = false;
    let mut answered = false;
    let mut partial = false;
    let mut approval = false;
    let mut last_role = Role::System;
    let mut tool_index = 0;
    let mut usage_total = conversation::UsageTotal::default();
    let mut context_bytes = 0;
    let mut bytes = 0;
    let mut records = 0;
    loop {
        cancel::check(flag)?;
        let mut line = Vec::new();
        let count = reader
            .by_ref()
            .take((RECORD_LIMIT + 1) as u64)
            .read_until(b'\n', &mut line)?;
        if count == 0 {
            break;
        }
        bytes += count;
        records += 1;
        if bytes > HISTORY_LIMIT || records > RECORD_COUNT_LIMIT {
            return Err(Error::new("HistoryLimit"));
        }
        if count > RECORD_LIMIT {
            return Err(Error::new("RecordLimit"));
        }
        if line.last() != Some(&b'\n') {
            report.incomplete_tail = true;
            break;
        }
        let mut value = json::value(&line)?;
        let object = value.as_object_mut().ok_or(Error::new("InvalidRecord"))?;
        if object.remove("version").and_then(|v| v.as_u64()) != Some(1) {
            return Err(Error::new("UnsupportedVersion"));
        }
        let record: Record = serde_json::from_value(value)?;
        if header.is_none() && !matches!(record, Record::Session(_)) {
            return Err(Error::new("InvalidSession"));
        }
        match record {
            Record::Session(value) => {
                if header.is_some() {
                    return Err(Error::new("InvalidSession"));
                }
                value.validate()?;
                let system = Message::text(Role::System, value.instructions.clone());
                retain(&mut messages, system, &mut context_bytes, context_limit)?;
                header = Some(value);
                report.missing_header = false;
            }
            Record::Message {
                message,
                usage,
                policy_file,
            } => {
                let header = header.as_ref().unwrap();
                if (usage.is_some() && message.role != Role::Assistant)
                    || (policy_file.is_some() && message.role != Role::User)
                    || policy_file.is_some_and(|p| !p.is_absolute())
                    || message
                        .content
                        .as_ref()
                        .is_some_and(|s| s.len() > conversation::TEXT_LIMIT)
                {
                    return Err(Error::new("InvalidRecord"));
                }
                match header.wire {
                    Wire::OpenaiResponses => responses::validate_replay(&message)?,
                    Wire::ChatCompletions if message.provider_state.is_some() => {
                        return Err(Error::new("IncompatibleContinuation"));
                    }
                    _ => {}
                }
                match message.role {
                    Role::System => return Err(Error::new("InvalidRecord")),
                    Role::User => {
                        if turn_open
                            || !pending.is_empty()
                            || message
                                .content
                                .as_ref()
                                .is_none_or(|s| s.is_empty() || s.len() > 256 * 1024)
                        {
                            return Err(Error::new("InvalidRecord"));
                        }
                        turn_open = true;
                        report.missing_final = true;
                        answered = false;
                        partial = false;
                        approval = false;
                    }
                    Role::Assistant => {
                        usage_total.add(usage);
                        if !turn_open || answered || partial || approval || !pending.is_empty() {
                            return Err(Error::new("InvalidRecord"));
                        }
                        pending.extend(message.tool_calls.iter().cloned());
                        answered = pending.is_empty();
                    }
                    Role::Tool => {
                        if !turn_open {
                            return Err(Error::new("InvalidRecord"));
                        }
                        let expected = expected_result.take().ok_or(Error::new("InvalidRecord"))?;
                        let result: Value = json::parse(
                            message
                                .content
                                .as_ref()
                                .ok_or(Error::new("InvalidRecord"))?
                                .as_bytes(),
                        )?;
                        validate_result(&result, expected)?;
                        approval |= result["status"] == "approval_required";
                        if let Some(artifact) = result.get("artifact") {
                            let artifact =
                                artifact.as_str().ok_or(Error::new("InvalidArtifact"))?;
                            if artifact_index(artifact) != Some(tool_index) {
                                return Err(Error::new("InvalidArtifact"));
                            }
                            tool_index += 1;
                            match dir.file(artifact, false, false) {
                                Ok(_) => {}
                                Err(error) if error.name() == "FileNotFound" => {
                                    report.missing_artifacts += 1
                                }
                                Err(error) => return Err(error),
                            }
                        }
                        pending.pop_front().ok_or(Error::new("InvalidRecord"))?;
                    }
                }
                transcript.push(&message)?;
                last_role = message.role;
                retain(&mut messages, message, &mut context_bytes, context_limit)?;
            }
            Record::Policy {
                tool_call_id,
                command,
                cwd,
                decision,
                approval,
                not_executed,
            } => {
                let call = pending.front().ok_or(Error::new("InvalidRecord"))?;
                let args = conversation::arguments(&call.function.arguments)?;
                if !turn_open
                    || expected_result.is_some()
                    || tool_call_id != call.id
                    || command != args.command
                    || cwd != config::resolve(&header.as_ref().unwrap().cwd, Path::new(&args.cwd))?
                {
                    return Err(Error::new("InvalidRecord"));
                }
                let skip = policy::skip_reason(decision.map(|d| d.action), approval)?;
                if not_executed.as_deref() != skip {
                    return Err(Error::new("InvalidRecord"));
                }
                expected_result =
                    Some(skip.map_or(ExpectedResult::Execution, ExpectedResult::Skipped));
            }
            Record::Partial {
                content,
                http_status,
                error_name,
                executable,
            } => {
                usage_total.complete = false;
                if !turn_open
                    || answered
                    || partial
                    || !pending.is_empty()
                    || executable
                    || content.len() > conversation::TEXT_LIMIT
                    || (http_status != 0 && !(100..=599).contains(&http_status))
                    || !config::valid_text(&error_name, 256)
                {
                    return Err(Error::new("InvalidRecord"));
                }
                partial = true;
            }
            Record::Final {
                outcome,
                error_name,
            } => {
                if outcome == Outcome::Failed {
                    usage_total.complete = false;
                }
                if !turn_open
                    || (outcome == Outcome::Failed) != error_name.is_some()
                    || error_name
                        .as_ref()
                        .is_some_and(|e| !config::valid_text(e, 256))
                    || (outcome != Outcome::Failed && (partial || !pending.is_empty()))
                    || (outcome == Outcome::Completed && !answered)
                    || (outcome == Outcome::ApprovalRequired && !approval)
                    || (outcome == Outcome::StepLimit && (last_role != Role::Tool || approval))
                {
                    return Err(Error::new("InvalidRecord"));
                }
                turn_open = false;
                report.missing_final = false;
                report.turns += 1;
            }
        }
        if let Some(out) = out.as_mut() {
            out.write_all(&line)?;
        }
    }
    report.missing_tool_results = transcript.pending();
    Ok(History {
        header,
        messages,
        tool_index,
        usage: usage_total,
        report,
        bytes,
        records,
    })
}

fn retain(
    messages: &mut Vec<Message>,
    message: Message,
    bytes: &mut usize,
    limit: Option<usize>,
) -> Result<()> {
    if let Some(limit) = limit {
        *bytes += conversation::size(std::slice::from_ref(&message))?;
        if *bytes > limit {
            return Err(Error::new("ContextLimit"));
        }
        messages.push(message);
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordedExecution {
    status: String,
    exit_code: Option<i32>,
    signal: Option<i32>,
    output: String,
    encoding: String,
    output_bytes: usize,
    omitted_bytes: usize,
    artifact: String,
    complete: bool,
}
fn validate_result(value: &Value, expected: ExpectedResult) -> Result<()> {
    let invalid = || Error::new("InvalidToolResult");
    let fields = value.as_object().ok_or_else(invalid)?;
    let status = value["status"].as_str().ok_or_else(invalid)?;
    match expected {
        ExpectedResult::Skipped(expected) => {
            if status != expected || fields.len() != 1 {
                return Err(invalid());
            }
        }
        ExpectedResult::Execution if status == "execution_failed" => {
            if fields.len() != 4
                || value["complete"] != false
                || value["error_name"]
                    .as_str()
                    .is_none_or(|e| !config::valid_text(e, 256))
                || value["artifact"].as_str().is_none_or(|s| !artifact_name(s))
            {
                return Err(invalid());
            }
        }
        ExpectedResult::Execution => {
            use base64::{Engine, engine::general_purpose::STANDARD};
            let result: RecordedExecution = serde_json::from_value(value.clone())?;
            if !matches!(
                result.status.as_str(),
                "exited"
                    | "signaled"
                    | "cancelled"
                    | "timeout"
                    | "output_limit"
                    | "spawn_failed"
                    | "capture_failed"
                    | "cleanup_failed"
            ) || !artifact_name(&result.artifact)
                || result.output_bytes > 16 * 1024 * 1024
                || result.omitted_bytes > result.output_bytes
                || result.output.len() > 128 * 1024
                || (result.complete && !matches!(status, "exited" | "signaled"))
                || (result.exit_code.is_some() && result.signal.is_some())
            {
                return Err(invalid());
            }
            let tail = match result.encoding.as_str() {
                "utf8" => result.output.len(),
                "base64" => STANDARD
                    .decode(&result.output)
                    .map_err(|_| invalid())?
                    .len(),
                _ => return Err(invalid()),
            };
            if tail > 64 * 1024 || tail != result.output_bytes - result.omitted_bytes {
                return Err(invalid());
            }
        }
    }
    Ok(())
}

/// Validated, read-only snapshot. Never creates or repairs a session.
pub fn history(
    path: &Path,
    expected: &Header,
    context_limit: usize,
    flag: &Flag,
) -> Result<History> {
    let dir = Directory::open(path)?;
    let mut log = dir.file(LOG, false, false)?;
    if !private::lock(&log, false)? {
        return Err(Error::new("SessionBusy"));
    }
    let history = scan(&dir, &mut log, None, Some(context_limit), flag)?;
    history.report.check()?;
    if !history
        .header
        .as_ref()
        .ok_or(Error::new("InvalidSession"))?
        .matches(expected)
    {
        return Err(Error::new("SessionConfigMismatch"));
    }
    Ok(history)
}

pub fn inspect(path: &Path, out: &mut dyn Write, flag: &Flag) -> Result<()> {
    let dir = Directory::open(path)?;
    let mut log = dir.file(LOG, false, false)?;
    if !private::lock(&log, false)? {
        return Err(Error::new("SessionBusy"));
    }
    let history = scan(&dir, &mut log, Some(out), None, flag)?;
    let report = history.report;
    output::json(
        out,
        &json!({"version":1,"type":"inspection","turns":report.turns,
        "missing_header":report.missing_header,"incomplete_tail":report.incomplete_tail,"missing_final":report.missing_final,
        "missing_tool_results":report.missing_tool_results,"missing_artifacts":report.missing_artifacts,
        "history_complete":report.check().is_ok()}),
    )?;
    if report.incomplete_tail {
        Err(Error::new("IncompleteRecord"))
    } else {
        Ok(())
    }
}
fn artifact_index(name: &str) -> Option<usize> {
    let digits = name.strip_prefix("tool-")?.strip_suffix(".bin")?;
    let index: usize = digits.parse().ok()?;
    (index < usize::MAX && digits == index.to_string()).then_some(index)
}
pub fn artifact_name(name: &str) -> bool {
    artifact_index(name).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, sync::atomic::AtomicBool};

    fn header() -> Header {
        Header {
            endpoint: "http://127.0.0.1:1/model".into(),
            model: "fixture".into(),
            wire: Wire::ChatCompletions,
            auth_mode: "external".into(),
            cwd: "/fixture".into(),
            shell: "/bin/sh".into(),
            instructions: "fixture instructions".into(),
            policy_file: "/fixture/policy".into(),
        }
    }
    fn flag() -> Flag {
        AtomicBool::new(false)
    }
    fn start(path: &Path) -> Session {
        let (mut session, created) = Session::open(path).unwrap();
        assert!(created);
        session.start(&header()).unwrap();
        session
    }
    fn message(session: &mut Session, role: Role, text: &str) {
        session
            .append(
                &json!({"version":1,"type":"message","message":Message::text(role, text.into())}),
            )
            .unwrap();
    }
    fn finish(session: &mut Session) {
        message(session, Role::Assistant, "answer");
        session
            .append(&json!({"version":1,"type":"final","outcome":"completed"}))
            .unwrap();
    }
    fn inspect_report(path: &Path) -> Value {
        let mut out = Vec::new();
        inspect(path, &mut out, &flag()).unwrap();
        json::value(out.split(|&b| b == b'\n').rev().nth(1).unwrap()).unwrap()
    }
    fn load_error(path: &Path) -> Error {
        let (mut session, created) = Session::open(path).unwrap();
        assert!(!created);
        session
            .load(&header(), 4 * 1024 * 1024, &flag())
            .err()
            .unwrap()
    }

    #[test]
    fn exclusive_writer_and_readers_and_empty_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        assert_eq!(Session::open(&path).err().unwrap().name(), "SessionBusy");
        assert_eq!(
            inspect(&path, &mut Vec::new(), &flag()).unwrap_err().name(),
            "SessionBusy"
        );
        message(&mut session, Role::User, "one");
        finish(&mut session);
        drop(session);
        let dir = Directory::open(&path).unwrap();
        let reader = dir.file(LOG, false, false).unwrap();
        assert!(private::lock(&reader, false).unwrap());
        assert!(inspect_report(&path)["history_complete"].as_bool().unwrap());
        assert_eq!(Session::open(&path).err().unwrap().name(), "SessionBusy");
        drop(reader);
        let empty = tmp.path().join("empty");
        Directory::create(&empty).unwrap();
        assert_eq!(Session::open(&empty).err().unwrap().name(), "FileNotFound");
        assert!(!empty.join(LOG).exists());
    }

    #[test]
    fn repeated_turns_preserve_prefix_and_policy_is_not_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        message(&mut session, Role::User, "one");
        finish(&mut session);
        drop(session);
        let original = fs::read(path.join(LOG)).unwrap();
        let (mut session, created) = Session::open(&path).unwrap();
        assert!(!created);
        let mut expected = header();
        expected.policy_file = "/different-policy".into();
        let history = session.load(&expected, 4096, &flag()).unwrap();
        assert_eq!(history.messages.len(), 3);
        assert_eq!(
            history.messages[0].content.as_deref(),
            Some("fixture instructions")
        );
        assert_eq!(history.tool_index, 0);
        message(&mut session, Role::User, "two");
        finish(&mut session);
        drop(session);
        assert!(fs::read(path.join(LOG)).unwrap().starts_with(&original));
        assert_eq!(inspect_report(&path)["turns"], 2);
        assert_eq!(inspect_report(&path)["history_complete"], true);
    }

    #[test]
    fn failed_append_poisons_the_session() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        session.log = session.dir.file(LOG, false, false).unwrap();
        assert!(session.append(&json!({"version":1})).is_err());
        assert_eq!(
            session.append(&json!({"version":1})).unwrap_err().name(),
            "LogFailed"
        );
    }

    #[test]
    fn missing_outcomes_and_tails_are_visible_and_never_repaired() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("session");
        let counter = tmp.path().join("counter");
        fs::write(&counter, "unchanged").unwrap();
        let mut session = start(&path);
        message(&mut session, Role::User, "one");
        let call = Call::shell(
            "pending".into(),
            r#"{"command":"printf unsafe >> counter","cwd":"."}"#.into(),
        );
        let mut assistant = Message::text(Role::Assistant, String::new());
        assistant.tool_calls.push(call);
        session
            .append(&json!({"version":1,"type":"message","message":assistant}))
            .unwrap();
        drop(session);
        let report = inspect_report(&path);
        assert_eq!(report["missing_tool_results"], 1);
        assert_eq!(report["missing_final"], true);
        assert_eq!(report["history_complete"], false);
        let original = fs::read(path.join(LOG)).unwrap();
        assert_eq!(load_error(&path).name(), "MissingFinal");
        assert_eq!(fs::read(path.join(LOG)).unwrap(), original);
        let mut log = fs::OpenOptions::new()
            .append(true)
            .open(path.join(LOG))
            .unwrap();
        log.write_all(b"{\"version\":1,\"type\":\"final\",\"outcome\":\"failed\",\"error_name\":\"Canceled\"}\n").unwrap();
        assert_eq!(load_error(&path).name(), "MissingToolResult");
        log.write_all(b"{unfinished").unwrap();
        let damaged = fs::read(path.join(LOG)).unwrap();
        let mut out = Vec::new();
        assert_eq!(
            inspect(&path, &mut out, &flag()).unwrap_err().name(),
            "IncompleteRecord"
        );
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("\"incomplete_tail\":true")
        );
        assert_eq!(load_error(&path).name(), "IncompleteRecord");
        assert_eq!(fs::read(path.join(LOG)).unwrap(), damaged);
        assert_eq!(fs::read_to_string(counter).unwrap(), "unchanged");
    }

    #[test]
    fn corrupt_records_are_not_skipped_even_when_followed_by_a_valid_turn() {
        for corrupt in [
            json!({"version":1,"type":"message","message":{"role":"system","content":"replace authority"}}),
            json!({"version":1,"type":"message","message":{"role":"assistant","content":"outside a turn"}}),
            json!({"version":1,"type":"final","outcome":"completed"}),
            json!({"version":1,"type":"message","message":{"role":"user","content":"x"},"unknown":true}),
            json!({"version":2,"type":"message","message":{"role":"user","content":"x"}}),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("session");
            let mut session = start(&path);
            message(&mut session, Role::User, "one");
            finish(&mut session);
            session.append(&corrupt).unwrap();
            message(&mut session, Role::User, "two");
            finish(&mut session);
            drop(session);
            let original = fs::read(path.join(LOG)).unwrap();
            assert!(
                inspect(&path, &mut Vec::new(), &flag()).is_err(),
                "{corrupt}"
            );
            load_error(&path);
            assert_eq!(fs::read(path.join(LOG)).unwrap(), original);
        }
    }

    #[test]
    fn scanning_appending_and_context_are_bounded_and_cancellable() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        message(&mut session, Role::User, &"x".repeat(2048));
        finish(&mut session);
        drop(session);
        let original = fs::read(path.join(LOG)).unwrap();
        let (mut session, _) = Session::open(&path).unwrap();
        assert_eq!(
            session.load(&header(), 1024, &flag()).err().unwrap().name(),
            "ContextLimit"
        );
        session.log.rewind().unwrap();
        assert_eq!(
            session
                .load(&header(), 4096, &AtomicBool::new(true))
                .err()
                .unwrap()
                .name(),
            "Canceled"
        );
        assert_eq!(fs::read(path.join(LOG)).unwrap(), original);
        session.bytes = HISTORY_LIMIT;
        assert_eq!(
            session.append(&json!({})).unwrap_err().name(),
            "HistoryLimit"
        );
        assert!(!session.failed);
        session.bytes = 0;
        session.records = RECORD_COUNT_LIMIT;
        assert_eq!(
            session.append(&json!({})).unwrap_err().name(),
            "HistoryLimit"
        );
        assert_eq!(fs::read(path.join(LOG)).unwrap(), original);
        session.log.set_len(HISTORY_LIMIT as u64 + 1).unwrap();
        drop(session);
        assert_eq!(
            inspect(&path, &mut Vec::new(), &flag()).unwrap_err().name(),
            "HistoryLimit"
        );
    }

    #[test]
    fn artifacts_are_canonical_bounded_single_components() {
        for name in [
            "../tool-0.bin",
            "tool-.bin",
            "tool-a.bin",
            "tool-01.bin",
            "tool-+1.bin",
            "tool-999999999999999999999999.bin",
        ] {
            assert!(!artifact_name(name));
        }
        assert!(artifact_name("tool-0.bin"));
        assert!(artifact_name("tool-12.bin"));
    }

    #[test]
    fn empty_logs_and_interrupted_headers_are_visible_but_not_continuable() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("session");
        let (session, _) = Session::open(&path).unwrap();
        drop(session);
        assert_eq!(inspect_report(&path)["missing_header"], true);
        assert_eq!(inspect_report(&path)["history_complete"], false);
        assert_eq!(load_error(&path).name(), "InvalidSession");
        fs::write(path.join(LOG), b"{\"version\":1").unwrap();
        let mut out = Vec::new();
        assert_eq!(
            inspect(&path, &mut out, &flag()).unwrap_err().name(),
            "IncompleteRecord"
        );
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("\"missing_header\":true")
        );
        assert_eq!(load_error(&path).name(), "IncompleteRecord");
        assert_eq!(fs::read(path.join(LOG)).unwrap(), b"{\"version\":1");
    }

    #[test]
    fn reopening_never_follows_links_or_relaxes_permissions() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        message(&mut session, Role::User, "one");
        finish(&mut session);
        drop(session);
        let original = fs::read(path.join(LOG)).unwrap();
        symlink(&path, tmp.path().join("alias")).unwrap();
        assert!(Session::open(&tmp.path().join("alias")).is_err());
        fs::hard_link(path.join(LOG), tmp.path().join("linked-log")).unwrap();
        assert_eq!(
            Session::open(&path).err().unwrap().name(),
            "UnsafePermissions"
        );
        fs::remove_file(tmp.path().join("linked-log")).unwrap();
        fs::set_permissions(path.join(LOG), fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            Session::open(&path).err().unwrap().name(),
            "UnsafePermissions"
        );
        assert_eq!(fs::read(path.join(LOG)).unwrap(), original);
    }
}
