//! One locked append log. Loading history never executes or repairs anything.
use crate::{
    cancel::{self, Flag},
    config::{self, Wire},
    conversation::{self, Message, Role, Transcript, Usage},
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
const VERSION: u64 = 2;
const RECORD_LIMIT: usize = 16 * 1024 * 1024;
const HISTORY_LIMIT: usize = 64 * 1024 * 1024;
const RECORD_COUNT_LIMIT: usize = 16_384;
/// The session record itself is far smaller than a general record; bound the
/// header-only read independently so listing many sessions stays cheap.
const HEADER_LIMIT: usize = 512 * 1024;
const DEBUG: &str = "debug.jsonl";
const DEBUG_OLD: &str = "debug.1.jsonl";
/// Two files of this size: the current debug log and the one before it.
const DEBUG_LIMIT: u64 = 2 * 1024 * 1024;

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
}
impl Header {
    fn validate(&self) -> Result<()> {
        let endpoint =
            config::endpoint_url(&self.endpoint).map_err(|_| Error::new("InvalidSession"))?;
        if !matches!(endpoint.scheme(), "http" | "https")
            || !config::valid_text(&self.model, 256)
            || !matches!(self.auth_mode.as_str(), "external" | "chatgpt")
            || (self.auth_mode == "chatgpt"
                && (self.wire != Wire::OpenaiResponses || self.endpoint != config::CODEX_ENDPOINT))
            || self.instructions.len() > 256 * 1024
            || !self.cwd.is_absolute()
            || !self.shell.is_absolute()
        {
            return Err(Error::new("InvalidSession"));
        }
        for path in [&self.cwd, &self.shell] {
            if config::resolve(Path::new("/"), path)? != *path {
                return Err(Error::new("InvalidSession"));
            }
        }
        Ok(())
    }
    pub fn matches(&self, other: &Self) -> bool {
        self.endpoint == other.endpoint
            && self.model == other.model
            && self.wire == other.wire
            && self.auth_mode == other.auth_mode
            && self.cwd == other.cwd
            && self.shell == other.shell
            && self.instructions == other.instructions
    }
}

pub struct Session {
    pub dir: Directory,
    log: File,
    debug: Option<File>,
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
        Ok((Self::lock(dir, created)?, created))
    }
    fn lock(dir: Directory, created: bool) -> Result<Self> {
        let log = dir.file(LOG, created, true)?;
        if !private::lock(&log, true)? {
            return Err(Error::new("SessionBusy"));
        }
        Ok(Self {
            dir,
            log,
            debug: None,
            failed: false,
            bytes: 0,
            records: 0,
        })
    }
    pub fn load(&mut self, expected: &Header, flag: &Flag) -> Result<History> {
        let history = scan(&self.dir, &mut self.log, None, flag)?;
        history.check(expected)?;
        self.bytes = history.bytes;
        self.records = history.records;
        // The exclusive lock covers both scanning and appending. Never truncate.
        self.log.seek(SeekFrom::End(0))?;
        Ok(history)
    }
    pub fn start(&mut self, header: &Header) -> Result<()> {
        header.validate()?;
        let mut record = serde_json::to_value(header)?;
        record["version"] = VERSION.into();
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
    /// Best effort: the debug log never stops a turn. Oversized lines are dropped.
    pub fn debug(&mut self, value: &impl Serialize) {
        let _ = self.try_debug(value);
    }
    fn try_debug(&mut self, value: &impl Serialize) -> Result<()> {
        let mut line = json::encode(value, 64 * 1024)?;
        line.push(b'\n');
        let size = match &self.debug {
            Some(file) => file.metadata()?.len(),
            None => 0,
        };
        if self.debug.is_none() || size + line.len() as u64 > DEBUG_LIMIT {
            if self.debug.take().is_some() {
                self.dir.rename(DEBUG, DEBUG_OLD)?;
            }
            let mut file = match self.dir.file(DEBUG, false, true) {
                Err(error) if error.name() == "FileNotFound" => self.dir.file(DEBUG, true, true)?,
                file => file?,
            };
            let end = file.seek(SeekFrom::End(0))?;
            if end + line.len() as u64 > DEBUG_LIMIT {
                drop(file);
                self.dir.rename(DEBUG, DEBUG_OLD)?;
                file = self.dir.file(DEBUG, true, true)?;
            }
            self.debug = Some(file);
        }
        self.debug.as_mut().unwrap().write_all(&line)?;
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Record {
    Message {
        message: Message,
        usage: Option<Usage>,
    },
    Policy {
        tool_call_id: String,
        command: String,
        cwd: PathBuf,
        decision: Option<Decision>,
        approval: Option<Approval>,
        not_executed: Option<String>,
    },
    /// Keep the first `turns` prompts and what followed them; drop the rest.
    Rewind { turns: usize },
}

pub struct History {
    header: Option<Header>,
    pub messages: Vec<Message>,
    /// Calls of the last assistant message that have no result yet: the
    /// process stopped mid-batch. The next turn records them as interrupted.
    pub pending: Vec<String>,
    pub tool_index: usize,
    pub usage: conversation::UsageTotal,
    turns: usize,
    responses: usize,
    incomplete_tail: bool,
    missing_artifacts: usize,
    bytes: usize,
    records: usize,
}
impl History {
    fn check(&self, expected: &Header) -> Result<()> {
        if self.incomplete_tail {
            return Err(Error::new("IncompleteRecord"));
        }
        if self.missing_artifacts != 0 {
            return Err(Error::new("MissingArtifact"));
        }
        let header = self.header.as_ref().ok_or(Error::new("InvalidSession"))?;
        if !header.matches(expected) {
            return Err(Error::new("SessionConfigMismatch"));
        }
        Ok(())
    }
    /// Keep the first `turns` prompts and what followed them. Returns the
    /// first dropped prompt. Artifact numbers and spent usage stay.
    fn cut(&mut self, turns: usize) -> Result<String> {
        let index = (self.messages.iter().enumerate())
            .filter(|(_, m)| m.role == Role::User)
            .nth(turns)
            .ok_or(Error::new("InvalidRecord"))?
            .0;
        let dropped = self.messages.split_off(index);
        self.turns = turns;
        self.pending.clear();
        self.usage.last = None;
        Ok(dropped[0].content.clone().unwrap_or_default())
    }
}
/// What the policy record allowed for the next tool result.
enum Expected {
    Execution,
    Skipped(&'static str),
}

fn scan(
    dir: &Directory,
    log: &mut File,
    mut out: Option<&mut dyn Write>,
    flag: &Flag,
) -> Result<History> {
    if log.metadata()?.len() > HISTORY_LIMIT as u64 {
        return Err(Error::new("HistoryLimit"));
    }
    let mut reader = BufReader::new(log);
    let mut history = History {
        header: None,
        messages: Vec::new(),
        pending: Vec::new(),
        tool_index: 0,
        usage: conversation::UsageTotal::default(),
        turns: 0,
        responses: 0,
        incomplete_tail: false,
        missing_artifacts: 0,
        bytes: 0,
        records: 0,
    };
    let mut transcript = Transcript::default();
    let mut pending = VecDeque::new();
    let mut expected = None;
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
        history.bytes += count;
        history.records += 1;
        if history.bytes > HISTORY_LIMIT || history.records > RECORD_COUNT_LIMIT {
            return Err(Error::new("HistoryLimit"));
        }
        if count > RECORD_LIMIT {
            return Err(Error::new("RecordLimit"));
        }
        if line.last() != Some(&b'\n') {
            history.incomplete_tail = true;
            break;
        }
        if let Some(out) = out.as_mut() {
            out.write_all(&line)?;
        }
        let Some(header) = &history.header else {
            let header = parse_header(&line)?;
            history
                .messages
                .push(Message::text(Role::System, header.instructions.clone()));
            history.header = Some(header);
            continue;
        };
        match json::parse(&line)? {
            Record::Message { message, usage } => {
                if (usage.is_some() && message.role != Role::Assistant)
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
                        if message
                            .content
                            .as_ref()
                            .is_none_or(|s| s.is_empty() || s.len() > 256 * 1024)
                        {
                            return Err(Error::new("InvalidRecord"));
                        }
                        history.turns += 1;
                    }
                    Role::Assistant => {
                        if history.turns == 0 {
                            return Err(Error::new("InvalidRecord"));
                        }
                        history.usage.add(usage);
                        history.responses += 1;
                        pending.extend(message.tool_calls.iter().map(|c| c.id.clone()));
                    }
                    Role::Tool => {
                        let result: Value = json::parse(
                            message
                                .content
                                .as_ref()
                                .ok_or(Error::new("InvalidRecord"))?
                                .as_bytes(),
                        )?;
                        validate_result(&result, expected.take())?;
                        if let Some(artifact) = result.get("artifact") {
                            let artifact =
                                artifact.as_str().ok_or(Error::new("InvalidArtifact"))?;
                            if artifact_index(artifact) != Some(history.tool_index) {
                                return Err(Error::new("InvalidArtifact"));
                            }
                            history.tool_index += 1;
                            match dir.file(artifact, false, false) {
                                Ok(_) => {}
                                Err(error) if error.name() == "FileNotFound" => {
                                    history.missing_artifacts += 1
                                }
                                Err(error) => return Err(error),
                            }
                        }
                        pending.pop_front();
                    }
                }
                // Checks result order, call IDs, and that results follow calls.
                transcript.push(&message)?;
                history.messages.push(message);
            }
            Record::Policy {
                tool_call_id,
                command,
                cwd,
                decision,
                approval,
                not_executed,
            } => {
                if pending.front() != Some(&tool_call_id) {
                    return Err(Error::new("InvalidRecord"));
                }
                // Pending calls always belong to the latest assistant message.
                let call = history
                    .messages
                    .iter()
                    .rev()
                    .find(|m| m.role == Role::Assistant)
                    .and_then(|m| m.tool_calls.iter().find(|c| c.id == tool_call_id))
                    .ok_or(Error::new("InvalidRecord"))?;
                let args = conversation::arguments(&call.function.arguments)?;
                if expected.is_some()
                    || command != args.command
                    || cwd != config::resolve(&header.cwd, Path::new(&args.cwd))?
                {
                    return Err(Error::new("InvalidRecord"));
                }
                let skip = policy::skip_reason(decision.map(|d| d.action), approval)?;
                if not_executed.as_deref() != skip {
                    return Err(Error::new("InvalidRecord"));
                }
                expected = Some(skip.map_or(Expected::Execution, Expected::Skipped));
            }
            Record::Rewind { turns } => {
                history.cut(turns)?;
                pending.clear();
                expected = None;
                transcript = Transcript::default();
                for message in &history.messages[1..] {
                    transcript.push(message)?;
                }
            }
        }
    }
    history.pending = pending.into();
    Ok(history)
}
fn parse_header(line: &[u8]) -> Result<Header> {
    let mut value = json::value(line)?;
    let object = value.as_object_mut().ok_or(Error::new("InvalidSession"))?;
    if object.remove("type").as_ref().and_then(Value::as_str) != Some("session") {
        return Err(Error::new("InvalidSession"));
    }
    if object.remove("version").and_then(|v| v.as_u64()) != Some(VERSION) {
        return Err(Error::new("UnsupportedVersion"));
    }
    let header: Header = serde_json::from_value(value)?;
    header.validate()?;
    Ok(header)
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
/// A result without a policy record can only be `interrupted`: the process
/// stopped before or while the call ran. It names the artifact if one exists.
fn validate_result(value: &Value, expected: Option<Expected>) -> Result<()> {
    let invalid = || Error::new("InvalidToolResult");
    let fields = value.as_object().ok_or_else(invalid)?;
    let status = value["status"].as_str().ok_or_else(invalid)?;
    if status == "interrupted" {
        let artifact = value.get("artifact");
        if fields.len() != 1 + artifact.is_some() as usize
            || artifact.is_some_and(|a| a.as_str().is_none_or(|s| !artifact_name(s)))
        {
            return Err(invalid());
        }
        return Ok(());
    }
    match expected.ok_or_else(invalid)? {
        Expected::Skipped(expected) => {
            if status != expected || fields.len() != 1 {
                return Err(invalid());
            }
        }
        Expected::Execution if status == "execution_failed" => {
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
        Expected::Execution => {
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

fn read(path: &Path, out: Option<&mut dyn Write>, flag: &Flag) -> Result<History> {
    let dir = Directory::open(path)?;
    let mut log = dir.file(LOG, false, false)?;
    if !private::lock(&log, false)? {
        return Err(Error::new("SessionBusy"));
    }
    scan(&dir, &mut log, out, flag)
}
/// Validated, read-only snapshot. Never creates or repairs a session.
pub fn history(path: &Path, expected: &Header, flag: &Flag) -> Result<History> {
    let history = read(path, None, flag)?;
    history.check(expected)?;
    Ok(history)
}

/// Drop the last `count` prompts and everything after them. Returns the
/// earliest dropped prompt and the history that remains.
pub fn rewind(
    path: &Path,
    expected: &Header,
    count: usize,
    flag: &Flag,
) -> Result<(String, History)> {
    let dir = match Directory::open(path) {
        Err(error) if error.name() == "FileNotFound" => return Err(Error::new("NothingToRewind")),
        dir => dir?,
    };
    let mut session = Session::lock(dir, false)?;
    let mut history = session.load(expected, flag)?;
    let turns = (history.turns.checked_sub(count))
        .filter(|_| count > 0)
        .ok_or(Error::new("NothingToRewind"))?;
    session.append(&json!({"type": "rewind", "turns": turns}))?;
    let prompt = history.cut(turns)?;
    Ok((prompt, history))
}

pub fn inspect(path: &Path, out: &mut dyn Write, flag: &Flag) -> Result<()> {
    let history = read(path, Some(out), flag)?;
    let usage = &history.usage;
    output::json(
        out,
        &json!({"type":"inspection","turns":history.turns,"responses":history.responses,
        "incomplete_tail":history.incomplete_tail,"interrupted_calls":history.pending.len(),
        "missing_artifacts":history.missing_artifacts,
        "usage":{"prompt":usage.prompt,"completion":usage.completion,"cached":usage.cached,"cache_write":usage.cache_write,
        "complete":usage.complete,"reported_cost_usd":usage.cost_seen.then_some(usage.cost_usd),
        "provider_cost_usd":usage.provider_cost()}}),
    )?;
    if history.incomplete_tail {
        Err(Error::new("IncompleteRecord"))
    } else if history.header.is_none() {
        Err(Error::new("InvalidSession"))
    } else {
        Ok(())
    }
}
/// Read only the first record. Never validates or repairs the rest of the log,
/// so a damaged tail cannot hide a resumable header from the picker.
pub fn header(path: &Path) -> Result<Header> {
    let dir = Directory::open(path)?;
    let mut log = dir.file(LOG, false, false)?;
    if !private::lock(&log, false)? {
        return Err(Error::new("SessionBusy"));
    }
    let mut reader = BufReader::new(&mut log);
    let mut line = Vec::new();
    let count = reader
        .by_ref()
        .take((HEADER_LIMIT + 1) as u64)
        .read_until(b'\n', &mut line)?;
    if count == 0 || count > HEADER_LIMIT || line.last() != Some(&b'\n') {
        return Err(Error::new("InvalidSession"));
    }
    parse_header(&line)
}

/// One picker row. Deliberately not a full `Header`: instructions are bounded
/// but large, and a bounded list must not retain one copy per session.
pub struct Listing {
    pub id: String,
    pub path: PathBuf,
    pub cwd: PathBuf,
    pub model: String,
}
pub struct Inventory {
    pub entries: Vec<Listing>,
    /// Directories under the sessions root that could not be read (busy,
    /// damaged, or not a session).
    pub unavailable: usize,
    /// Valid candidates beyond `limit`, newest first.
    pub hidden: usize,
}

/// Bounded, read-only session inventory for the picker, newest first.
pub fn inventory(sessions: &Path, limit: usize) -> Result<Inventory> {
    let mut candidates = Vec::new();
    for entry in std::fs::read_dir(sessions)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let Ok(id) = entry.file_name().into_string() else {
            continue;
        };
        let path = entry.path();
        let modified = std::fs::metadata(path.join(LOG))
            .and_then(|metadata| metadata.modified())
            .ok();
        candidates.push((modified, id, path));
    }
    candidates.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    let hidden = candidates.len().saturating_sub(limit);
    candidates.truncate(limit);
    let mut entries = Vec::new();
    let mut unavailable = 0;
    for (_, id, path) in candidates {
        match header(&path) {
            Ok(header) => entries.push(Listing {
                id,
                path,
                cwd: header.cwd,
                model: header.model,
            }),
            Err(_) => unavailable += 1,
        }
    }
    Ok(Inventory {
        entries,
        unavailable,
        hidden,
    })
}

/// A session ID names one directory under the sessions root, never a path.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !matches!(id, "." | "..")
        && !id.contains(['/', '\\'])
        && !id.chars().any(char::is_control)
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
    use crate::conversation::Call;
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
    fn message(session: &mut Session, message: Message) {
        session
            .append(&json!({"type":"message","message":message}))
            .unwrap();
    }
    fn text(session: &mut Session, role: Role, text: &str) {
        message(session, Message::text(role, text.into()));
    }
    fn turn(session: &mut Session, prompt: &str) {
        text(session, Role::User, prompt);
        text(session, Role::Assistant, "answer");
    }
    fn called(session: &mut Session, id: &str) {
        let mut assistant = Message::text(Role::Assistant, String::new());
        assistant.tool_calls.push(Call::shell(
            id.into(),
            r#"{"command":"printf unsafe >> counter","cwd":"."}"#.into(),
        ));
        message(session, assistant);
    }
    fn result(session: &mut Session, id: &str, content: Value) {
        let mut tool = Message::text(Role::Tool, content.to_string());
        tool.tool_call_id = Some(id.into());
        message(session, tool);
    }
    fn inspect_report(path: &Path) -> Value {
        let mut out = Vec::new();
        inspect(path, &mut out, &flag()).unwrap();
        json::value(out.split(|&b| b == b'\n').rev().nth(1).unwrap()).unwrap()
    }
    fn load_error(path: &Path) -> Error {
        let (mut session, created) = Session::open(path).unwrap();
        assert!(!created);
        session.load(&header(), &flag()).err().unwrap()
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
        turn(&mut session, "one");
        drop(session);
        let dir = Directory::open(&path).unwrap();
        let reader = dir.file(LOG, false, false).unwrap();
        assert!(private::lock(&reader, false).unwrap());
        assert_eq!(inspect_report(&path)["interrupted_calls"], 0);
        assert_eq!(Session::open(&path).err().unwrap().name(), "SessionBusy");
        drop(reader);
        let empty = tmp.path().join("empty");
        Directory::create(&empty).unwrap();
        assert_eq!(Session::open(&empty).err().unwrap().name(), "FileNotFound");
        assert!(!empty.join(LOG).exists());
    }

    #[test]
    fn repeated_turns_preserve_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        turn(&mut session, "one");
        drop(session);
        let original = fs::read(path.join(LOG)).unwrap();
        let (mut session, created) = Session::open(&path).unwrap();
        assert!(!created);
        let history = session.load(&header(), &flag()).unwrap();
        assert_eq!(history.messages.len(), 3);
        assert_eq!(
            history.messages[0].content.as_deref(),
            Some("fixture instructions")
        );
        assert!(history.pending.is_empty());
        assert_eq!(history.tool_index, 0);
        // Text kept from a broken stream is an ordinary assistant message.
        text(&mut session, Role::User, "two");
        text(&mut session, Role::Assistant, "kept part");
        text(&mut session, Role::Assistant, "rest");
        drop(session);
        assert!(fs::read(path.join(LOG)).unwrap().starts_with(&original));
        let report = inspect_report(&path);
        assert_eq!(report["turns"], 2);
        assert_eq!(report["responses"], 3);
        assert_eq!(report["interrupted_calls"], 0);
        // The fixture records no usage, so cost must stay unknown, not zero.
        assert_eq!(report["usage"]["complete"], false);
        assert!(report["usage"]["reported_cost_usd"].is_null());
        assert!(report["usage"]["provider_cost_usd"].is_null());
    }

    #[test]
    fn failed_append_poisons_the_session() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        session.log = session.dir.file(LOG, false, false).unwrap();
        assert!(session.append(&json!({})).is_err());
        assert_eq!(session.append(&json!({})).unwrap_err().name(), "LogFailed");
    }

    #[test]
    fn unfinished_calls_are_reported_and_tails_never_repaired() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        text(&mut session, Role::User, "one");
        called(&mut session, "pending");
        drop(session);
        assert_eq!(inspect_report(&path)["interrupted_calls"], 1);
        let original = fs::read(path.join(LOG)).unwrap();
        let (mut session, _) = Session::open(&path).unwrap();
        let history = session.load(&header(), &flag()).unwrap();
        assert_eq!(history.pending, ["pending"]);
        drop(session);
        assert_eq!(fs::read(path.join(LOG)).unwrap(), original);
        let mut log = fs::OpenOptions::new()
            .append(true)
            .open(path.join(LOG))
            .unwrap();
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
    }

    #[test]
    fn only_interrupted_results_may_skip_the_policy_record() {
        for (content, valid) in [
            (json!({"status":"interrupted"}), true),
            (
                json!({"status":"interrupted","artifact":"tool-0.bin"}),
                true,
            ),
            (json!({"status":"interrupted","artifact":"../x"}), false),
            (json!({"status":"interrupted","extra":1}), false),
            (json!({"status":"denied"}), false),
            (json!({"status":"exited"}), false),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("session");
            let mut session = start(&path);
            text(&mut session, Role::User, "one");
            called(&mut session, "call");
            session.dir.file("tool-0.bin", true, true).unwrap();
            result(&mut session, "call", content.clone());
            drop(session);
            let (mut session, _) = Session::open(&path).unwrap();
            let loaded = session.load(&header(), &flag());
            assert_eq!(loaded.is_ok(), valid, "{content}");
            if valid {
                let expected = content.get("artifact").is_some() as usize;
                assert_eq!(loaded.unwrap().tool_index, expected);
            }
        }
    }

    #[test]
    fn rewind_drops_later_prompts_and_keeps_artifact_numbers() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("session");
        assert_eq!(
            rewind(&path, &header(), 1, &flag()).err().unwrap().name(),
            "NothingToRewind"
        );
        let interrupted = |session: &mut Session, artifact: &str| {
            called(session, "call");
            session.dir.file(artifact, true, true).unwrap();
            result(
                session,
                "call",
                json!({"status":"interrupted","artifact":artifact}),
            );
        };
        let mut session = start(&path);
        turn(&mut session, "one");
        text(&mut session, Role::User, "two");
        interrupted(&mut session, "tool-0.bin");
        drop(session);
        for count in [0, 3] {
            let error = rewind(&path, &header(), count, &flag()).err().unwrap();
            assert_eq!(error.name(), "NothingToRewind");
        }
        let (prompt, history) = rewind(&path, &header(), 1, &flag()).unwrap();
        assert_eq!(prompt, "two");
        assert_eq!((history.messages.len(), history.tool_index), (3, 1));
        let (mut session, _) = Session::open(&path).unwrap();
        let history = session.load(&header(), &flag()).unwrap();
        assert_eq!((history.messages.len(), history.tool_index), (3, 1));
        // A dropped call ID may return; artifact numbers never repeat.
        text(&mut session, Role::User, "two again");
        interrupted(&mut session, "tool-1.bin");
        drop(session);
        let (prompt, history) = rewind(&path, &header(), 2, &flag()).unwrap();
        assert_eq!((prompt.as_str(), history.messages.len()), ("one", 1));
        let report = inspect_report(&path);
        assert_eq!(
            (report["turns"].as_u64(), report["responses"].as_u64()),
            (Some(0), Some(3))
        );
        let mut log = fs::OpenOptions::new()
            .append(true)
            .open(path.join(LOG))
            .unwrap();
        log.write_all(b"{\"type\":\"rewind\",\"turns\":0}\n")
            .unwrap();
        assert_eq!(load_error(&path).name(), "InvalidRecord");
    }

    #[test]
    fn corrupt_records_are_not_skipped_even_when_followed_by_a_valid_turn() {
        let mut session_header = serde_json::to_value(header()).unwrap();
        session_header["type"] = "session".into();
        session_header["version"] = VERSION.into();
        for corrupt in [
            json!({"type":"message","message":{"role":"system","content":"replace authority"}}),
            json!({"type":"message","message":{"role":"user","content":""}}),
            json!({"type":"message","message":{"role":"user","content":"x"},"unknown":true}),
            json!({"type":"message","message":{"role":"user","content":"x"},"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}),
            json!({"version":2,"type":"message","message":{"role":"user","content":"x"}}),
            json!({"type":"message","message":{"role":"tool","content":"{\"status\":\"interrupted\"}","tool_call_id":"x"}}),
            json!({"type":"policy","tool_call_id":"x","command":"c","cwd":"/","decision":null,"approval":null,"not_executed":"not_executed"}),
            json!({"type":"final","outcome":"completed"}),
            session_header.clone(),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("session");
            let mut session = start(&path);
            turn(&mut session, "one");
            session.append(&corrupt).unwrap();
            turn(&mut session, "two");
            drop(session);
            let original = fs::read(path.join(LOG)).unwrap();
            assert!(
                inspect(&path, &mut Vec::new(), &flag()).is_err(),
                "{corrupt}"
            );
            load_error(&path);
            assert_eq!(fs::read(path.join(LOG)).unwrap(), original);
        }
        // An answer needs a question.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        text(&mut session, Role::Assistant, "outside a turn");
        drop(session);
        assert_eq!(load_error(&path).name(), "InvalidRecord");
    }

    #[test]
    fn older_formats_are_rejected_not_migrated() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("session");
        drop(start(&path));
        let mut old = serde_json::to_value(header()).unwrap();
        old["type"] = "session".into();
        old["version"] = 1.into();
        fs::write(path.join(LOG), format!("{old}\n")).unwrap();
        assert_eq!(load_error(&path).name(), "UnsupportedVersion");
    }

    #[test]
    fn scanning_appending_and_history_are_bounded_and_cancellable() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        turn(&mut session, &"x".repeat(2048));
        drop(session);
        let original = fs::read(path.join(LOG)).unwrap();
        let (mut session, _) = Session::open(&path).unwrap();
        assert_eq!(
            session
                .load(&header(), &AtomicBool::new(true))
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
    fn debug_log_keeps_two_bounded_files() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        // Too large for one line: dropped, never truncated.
        session.debug(&"x".repeat(64 * 1024));
        assert!(!path.join(DEBUG).exists() || fs::read(path.join(DEBUG)).unwrap().is_empty());
        let line = "y".repeat(60 * 1024);
        for _ in 0..80 {
            session.debug(&line);
        }
        let current = fs::metadata(path.join(DEBUG)).unwrap().len();
        let old = fs::metadata(path.join(DEBUG_OLD)).unwrap().len();
        assert!(current <= DEBUG_LIMIT && old <= DEBUG_LIMIT);
        assert!(current + old > DEBUG_LIMIT);
        // A new process appends to the current file.
        drop(session);
        let (mut session, _) = Session::open(&path).unwrap();
        session.debug(&"z");
        assert_eq!(fs::metadata(path.join(DEBUG)).unwrap().len(), current + 4);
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
    fn empty_logs_and_interrupted_headers_are_not_continuable() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("session");
        let (session, _) = Session::open(&path).unwrap();
        drop(session);
        assert_eq!(
            inspect(&path, &mut Vec::new(), &flag()).unwrap_err().name(),
            "InvalidSession"
        );
        assert_eq!(load_error(&path).name(), "InvalidSession");
        fs::write(path.join(LOG), b"{\"type\":\"session\"").unwrap();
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
        assert_eq!(fs::read(path.join(LOG)).unwrap(), b"{\"type\":\"session\"");
    }

    #[test]
    fn reopening_never_follows_links_or_relaxes_permissions() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        turn(&mut session, "one");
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

    #[test]
    fn header_only_read_and_bounded_inventory_are_newest_first() {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        let tmp = tempfile::tempdir().unwrap();
        for (name, prompt, modified) in [("older", "one", 100), ("newer", "two", 200)] {
            let path = tmp.path().join(name);
            let mut session = start(&path);
            turn(&mut session, prompt);
            drop(session);
            let log = fs::OpenOptions::new()
                .write(true)
                .open(path.join(LOG))
                .unwrap();
            log.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(modified))
                .unwrap();
        }
        let found = super::header(&tmp.path().join("newer")).unwrap();
        assert_eq!(found.cwd, PathBuf::from("/fixture"));
        assert_eq!(found.model, "fixture");
        let listed = inventory(tmp.path(), 1).unwrap();
        assert_eq!(listed.entries.len(), 1);
        assert_eq!(listed.entries[0].id, "newer");
        assert_eq!(listed.entries[0].cwd, PathBuf::from("/fixture"));
        assert_eq!(listed.hidden, 1);
        assert_eq!(listed.unavailable, 0);
        // Directories without a session record are counted, never listed.
        fs::DirBuilder::new()
            .mode(0o700)
            .create(tmp.path().join("broken"))
            .unwrap();
        let listed = inventory(tmp.path(), 8).unwrap();
        assert_eq!(listed.entries.len(), 2);
        assert_eq!(listed.hidden, 0);
        assert_eq!(listed.unavailable, 1);
        // A first record that is not a session header is not a resumable header.
        let not_a_session = tmp.path().join("not-a-session");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&not_a_session)
            .unwrap();
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(not_a_session.join(LOG))
            .unwrap();
        file.write_all(
            b"{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"x\"}}\n",
        )
        .unwrap();
        assert_eq!(
            super::header(&not_a_session).err().unwrap().name(),
            "InvalidSession"
        );
        let listed = inventory(tmp.path(), 8).unwrap();
        assert_eq!(listed.unavailable, 2);
    }

    #[test]
    fn session_ids_are_single_directory_names() {
        assert!(valid_id("a0cov4qv772CJn9K6RvxzA_ZATnaVtF-trHaYsTU_dY"));
        assert!(valid_id("session-1"));
        for id in ["", ".", "..", "a/b", "a\\b", "a\nb", "a\0b"] {
            assert!(!valid_id(id), "{id:?}");
        }
        assert!(!valid_id(&"x".repeat(129)));
    }
}
