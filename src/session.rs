//! One locked append log, and the record that names it. Loading history never
//! executes or repairs anything; only `recover` drops a damaged last line.
mod history;
mod list;
mod meta;

pub use history::{Entry, History, PolicyRecord, Record};
pub use list::{Inventory, Listing, cwd, header, inventory, valid_id};
pub use meta::Meta;

use crate::{
    cancel::{self, Flag},
    config,
    conversation::{self, Message},
    error::{Error, Result},
    file::{self, Directory, Open},
    json, text,
    wire::Wire,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

const LOG: &str = "conversation.jsonl";
const VERSION: u64 = 5;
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

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Header {
    pub endpoint: String,
    pub model: String,
    pub wire: Wire,
    pub auth_mode: Auth,
    pub cwd: PathBuf,
    pub shell: PathBuf,
    pub instructions: String,
}
/// Where the turn's credential comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Auth {
    /// `api_key_command`, or none.
    External,
    /// A ChatGPT login in `auth_dir`.
    Chatgpt,
}
impl Header {
    fn validate(&self) -> Result<()> {
        if config::endpoint_url(&self.endpoint).is_err()
            || !text::valid(&self.model, 256)
            || (self.auth_mode == Auth::Chatgpt
                && (self.wire != Wire::OpenaiResponses || self.endpoint != config::CODEX_ENDPOINT))
            || self.instructions.len() > conversation::PROMPT_LIMIT
            || !self.cwd.is_absolute()
            || !self.shell.is_absolute()
        {
            return Err(Error::new("InvalidSession"));
        }
        for path in [&self.cwd, &self.shell] {
            if file::resolve(Path::new("/"), path)? != *path {
                return Err(Error::new("InvalidSession"));
            }
        }
        Ok(())
    }
}

/// The locked log and the history it holds. Every record is applied to the
/// history before it is written, so a written log always loads.
pub struct Session {
    pub dir: Directory,
    log: File,
    debug: Option<File>,
    pub failed: bool,
    pub history: History,
    bytes: usize,
    records: usize,
}
impl Session {
    /// Opens the session at `path`, and whether it is new: start it next,
    /// else load it.
    pub fn open(path: &Path) -> Result<(Self, bool)> {
        let (dir, created) = match Directory::create(path) {
            Ok(dir) => (dir, true),
            Err(error) if error.name() == "PathAlreadyExists" => (Directory::open(path)?, false),
            Err(error) => return Err(error),
        };
        Ok((Self::lock(dir, created)?, created))
    }
    /// A session that exists; load it next.
    pub fn existing(path: &Path) -> Result<Self> {
        Self::lock(Directory::open(path)?, false)
    }
    /// An existing directory without a log is not a new session: the log
    /// is only created along with the directory.
    fn lock(dir: Directory, created: bool) -> Result<Self> {
        let log = dir.file(LOG, if created { Open::New } else { Open::Write })?;
        if !file::lock(&log, true)? {
            return Err(Error::new("SessionBusy"));
        }
        Ok(Self {
            dir,
            log,
            debug: None,
            failed: false,
            history: History::default(),
            bytes: 0,
            records: 0,
        })
    }
    pub fn load(&mut self, expected: &Header, flag: &Flag) -> Result<()> {
        let scan = replay(&self.dir, &mut self.log, flag)?;
        scan.history.check(expected)?;
        (self.history, self.bytes, self.records) = (scan.history, scan.bytes, scan.records);
        // The exclusive lock covers both scanning and appending. Never truncate.
        self.log.seek(SeekFrom::End(0))?;
        Ok(())
    }
    pub fn start(&mut self, header: Header) -> Result<()> {
        header.validate()?;
        let mut record = serde_json::to_value(&header)?;
        record["version"] = VERSION.into();
        record["type"] = "session".into();
        let line = self.encode(&record)?;
        // The picker reads the header alone, within a smaller bound.
        if line.len() > HEADER_LIMIT {
            return Err(Error::new("JsonLimit"));
        }
        self.history = History::new(header);
        self.write(line)
    }
    /// Applies `record` to the history, then writes it.
    pub fn append(&mut self, record: Record) -> Result<()> {
        let line = self.encode(&record)?;
        self.history.apply(record)?;
        self.write(line)
    }
    fn encode(&self, value: &impl Serialize) -> Result<Vec<u8>> {
        if self.failed {
            return Err(Error::new("LogFailed"));
        }
        // Include the newline in the same bound used by the reader.
        let mut line = json::encode(value, RECORD_LIMIT - 1)?;
        line.push(b'\n');
        if self.records == RECORD_COUNT_LIMIT || line.len() > HISTORY_LIMIT - self.bytes {
            return Err(Error::new("HistoryLimit"));
        }
        Ok(line)
    }
    /// A write that fails takes back what it wrote, best effort, so the log
    /// still loads; the session takes no more.
    fn write(&mut self, line: Vec<u8>) -> Result<()> {
        self.failed = true;
        if let Err(error) = self.log.write_all(&line).and_then(|()| self.log.flush()) {
            let _ = self.log.set_len(self.bytes as u64);
            return Err(error.into());
        }
        self.bytes += line.len();
        self.records += 1;
        self.failed = false;
        Ok(())
    }
    /// The next turn's number: one past the last line's `turn` in the debug
    /// log, so a process that restarts goes on numbering. The newer file is
    /// read first, so a rotation never restarts the count; a log that cannot
    /// be read does.
    pub fn turns(&self) -> u64 {
        let last = |name| -> Option<u64> {
            let file = self.dir.file(name, Open::Read).ok()?;
            let bytes = file::read_all(file, DEBUG_LIMIT as usize).ok()?;
            // A damaged line never moves a turn number.
            (bytes.split(|&b| b == b'\n').rev())
                .find_map(|line| json::value(line).ok()?["turn"].as_u64())
        };
        [DEBUG, DEBUG_OLD].into_iter().find_map(last).unwrap_or(0) + 1
    }
    /// Best effort: the debug log never stops a turn. Oversized lines are dropped.
    pub fn debug(&mut self, value: &impl Serialize) {
        let _ = self.try_debug(value);
    }
    fn try_debug(&mut self, value: &impl Serialize) -> Result<()> {
        let mut line = json::encode(value, 64 * 1024)?;
        line.push(b'\n');
        if self.debug.is_none() {
            let mut file = self.dir.file(DEBUG, Open::Either)?;
            file.seek(SeekFrom::End(0))?;
            self.debug = Some(file);
        }
        let file = self.debug.as_mut().unwrap();
        if file.metadata()?.len() + line.len() as u64 > DEBUG_LIMIT {
            self.dir.rename(DEBUG, DEBUG_OLD)?;
            *file = self.dir.file(DEBUG, Open::New)?;
        }
        Ok(file.write_all(&line)?)
    }
}

/// What of a log loads: the history of its first records and their size,
/// and the first line that does not, if any, with whether more follows it.
struct Scan {
    history: History,
    bytes: usize,
    records: usize,
    damage: Option<(Error, bool)>,
}
impl Scan {
    /// Applies one line, or fails and changes nothing.
    fn line(&mut self, count: usize, line: &[u8]) -> Result<()> {
        if self.bytes + count > HISTORY_LIMIT || self.records == RECORD_COUNT_LIMIT {
            return Err(Error::new("HistoryLimit"));
        }
        if count > RECORD_LIMIT {
            return Err(Error::new("RecordLimit"));
        }
        if line.last() != Some(&b'\n') {
            return Err(Error::new("IncompleteRecord"));
        }
        match self.history.header {
            None => self.history = History::new(parse_header(line)?),
            Some(_) => self.history.apply(json::parse(line)?)?,
        }
        self.bytes += count;
        self.records += 1;
        Ok(())
    }
}
/// Replays the log up to its first line that does not load.
fn scan(log: &mut File, flag: &Flag) -> Result<Scan> {
    if log.metadata()?.len() > HISTORY_LIMIT as u64 {
        return Err(Error::new("HistoryLimit"));
    }
    let mut reader = BufReader::new(log);
    let mut scan = Scan {
        history: History::default(),
        bytes: 0,
        records: 0,
        damage: None,
    };
    loop {
        cancel::check(flag)?;
        let (count, line) = read_line(&mut reader, RECORD_LIMIT)?;
        if count == 0 {
            break;
        }
        if let Err(error) = scan.line(count, &line) {
            scan.damage = Some((error, !reader.fill_buf()?.is_empty()));
            break;
        }
    }
    Ok(scan)
}
/// The whole log, which must load, and every output file it names.
fn replay(dir: &Directory, log: &mut File, flag: &Flag) -> Result<Scan> {
    let scan = scan(log, flag)?;
    if let Some((error, _)) = scan.damage {
        return Err(error);
    }
    artifacts(dir, &scan.history)?;
    Ok(scan)
}
fn artifacts(dir: &Directory, history: &History) -> Result<()> {
    for index in 0..history.tool_index {
        if file::missing(dir.file(&artifact(index), Open::Read))?.is_none() {
            return Err(Error::new("MissingArtifact"));
        }
    }
    Ok(())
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

/// Open the log under a shared lock: readers never see a turn mid-write.
fn shared(path: &Path) -> Result<(Directory, File)> {
    let dir = Directory::open(path)?;
    let log = dir.file(LOG, Open::Read)?;
    if !file::lock(&log, false)? {
        return Err(Error::new("SessionBusy"));
    }
    Ok((dir, log))
}
/// One line of at most `limit` bytes; a longer one is returned cut, so the
/// caller's size check fails.
fn read_line(reader: &mut impl BufRead, limit: usize) -> Result<(usize, Vec<u8>)> {
    let mut line = Vec::new();
    let count = reader
        .take((limit + 1) as u64)
        .read_until(b'\n', &mut line)?;
    Ok((count, line))
}
/// Validated, read-only snapshot. Never creates or repairs a session.
pub fn history(path: &Path, expected: &Header, flag: &Flag) -> Result<History> {
    let (dir, mut log) = shared(path)?;
    let history = replay(&dir, &mut log, flag)?.history;
    history.check(expected)?;
    Ok(history)
}

/// Lock an existing session to change it, and load it.
fn change(path: &Path, expected: &Header, flag: &Flag) -> Result<Session> {
    let mut session = Session::existing(path)?;
    session.load(expected, flag)?;
    Ok(session)
}

/// Drop the last `count` prompts and everything after them, as an edit that
/// keeps the messages before. Returns the earliest dropped prompt and the
/// history that remains.
pub fn rewind(
    path: &Path,
    expected: &Header,
    count: usize,
    flag: &Flag,
) -> Result<(String, History)> {
    let nothing = || Error::new("NothingToRewind");
    let mut session = match change(path, expected, flag) {
        Err(error) if error.name() == "FileNotFound" => return Err(nothing()),
        locked => locked?,
    };
    let (index, prompt) = (session.history.messages.iter().enumerate())
        .filter(|(_, m)| m.typed())
        .nth_back(count.checked_sub(1).ok_or_else(nothing)?)
        .ok_or_else(nothing)?;
    let prompt = prompt.content.clone().unwrap_or_default();
    let messages = (0..index).map(Entry::Keep).collect();
    session.append(Record::Edit { messages })?;
    Ok((prompt, session.history))
}

/// Replace the conversation with `entries`, whose numbers index `seen`. Fails
/// if the session changed since `seen` was read.
pub fn edit(
    path: &Path,
    expected: &Header,
    seen: &[Message],
    entries: Vec<Entry>,
    flag: &Flag,
) -> Result<History> {
    let mut session = change(path, expected, flag)?;
    if session.history.messages != seen {
        return Err(Error::new("SessionChanged"));
    }
    session.append(Record::Edit { messages: entries })?;
    Ok(session.history)
}

/// The first line of a log that did not load, and what recovery did.
pub struct Recovery {
    pub line: usize,
    pub error: Error,
    /// The copy of the log as it was, if the line was dropped. Only the last
    /// line is: later records depend on earlier ones.
    pub saved: Option<String>,
    /// The history that remains.
    pub history: History,
}

/// Drop the last line of a log when it does not load, as a crash can leave
/// it, after saving the whole log as `damaged-N.jsonl`. Needs no config: the
/// next turn checks the session against it.
pub fn recover(path: &Path, flag: &Flag) -> Result<Recovery> {
    let mut session = Session::existing(path)?;
    let scan = scan(&mut session.log, flag)?;
    let Some((error, more)) = scan.damage else {
        artifacts(&session.dir, &scan.history)?;
        return Err(Error::new("NothingToRecover"));
    };
    // Without a header nothing is left to continue.
    if scan.records == 0 {
        return Err(error);
    }
    let mut recovery = Recovery {
        line: scan.records + 1,
        error,
        saved: None,
        history: scan.history,
    };
    if more {
        return Ok(recovery);
    }
    artifacts(&session.dir, &recovery.history)?;
    let saved = save(&session.dir, &mut session.log)?;
    session.log.set_len(scan.bytes as u64)?;
    session.log.sync_all()?;
    recovery.saved = Some(saved);
    Ok(recovery)
}
/// Copy the log to the first free `damaged-N.jsonl`, durably.
fn save(dir: &Directory, log: &mut File) -> Result<String> {
    for n in 1..=1000 {
        let name = format!("damaged-{n}.jsonl");
        let mut copy = match dir.file(&name, Open::New) {
            Err(error) if error.name() == "PathAlreadyExists" => continue,
            copy => copy?,
        };
        log.seek(SeekFrom::Start(0))?;
        std::io::copy(log, &mut copy)?;
        copy.sync_all()?;
        dir.sync()?;
        return Ok(name);
    }
    Err(Error::new("PathAlreadyExists"))
}

/// The file that keeps the full output of tool call `index`.
pub fn artifact(index: usize) -> String {
    format!("tool-{index}.bin")
}
pub fn artifact_index(name: &str) -> Option<usize> {
    let digits = name.strip_prefix("tool-")?.strip_suffix(".bin")?;
    let index: usize = digits.parse().ok()?;
    (index < usize::MAX && digits == index.to_string()).then_some(index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::{Call, Role};
    use crate::test_support::{Rng, fuzz};
    use serde_json::json;
    use std::{fs, sync::atomic::AtomicBool};

    fn header() -> Header {
        Header {
            endpoint: "http://127.0.0.1:1/model".into(),
            model: "fixture".into(),
            wire: Wire::ChatCompletions,
            auth_mode: Auth::External,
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
        session.start(header()).unwrap();
        session
    }
    fn message(session: &mut Session, message: Message) {
        let usage = None;
        session.append(Record::Message { message, usage }).unwrap();
    }
    /// Appends `record` if the session takes it, else writes it as it is.
    /// True if taken: what a writer may append must load, and nothing else.
    fn write(session: &mut Session, record: Value) -> bool {
        let taken = serde_json::from_value(record.clone()).is_ok_and(|r| session.append(r).is_ok());
        if !taken {
            session
                .log
                .write_all(format!("{record}\n").as_bytes())
                .unwrap();
        }
        taken
    }
    fn prompts(history: &History) -> usize {
        history
            .messages
            .iter()
            .filter(|m| m.role == Role::User)
            .count()
    }
    fn keep_system() -> Record {
        Record::Edit {
            messages: vec![Entry::Keep(0)],
        }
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
            r#"{"command":"printf unsafe >> counter"}"#.into(),
        ));
        message(session, assistant);
    }
    fn result(session: &mut Session, id: &str, result: Value) -> bool {
        let message = json!({"role":"tool","tool_call_id":id,"content":"x","result":result});
        write(session, json!({"type":"message","message":message}))
    }
    fn read(path: &Path) -> Result<History> {
        history(path, &header(), &flag())
    }
    fn load_error(path: &Path) -> Error {
        let (mut session, created) = Session::open(path).unwrap();
        assert!(!created);
        session.load(&header(), &flag()).err().unwrap()
    }

    #[test]
    fn exclusive_writer_and_readers_and_empty_directories() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        assert_eq!(Session::open(&path).err().unwrap().name(), "SessionBusy");
        assert_eq!(read(&path).err().unwrap().name(), "SessionBusy");
        turn(&mut session, "one");
        drop(session);
        let dir = Directory::open(&path).unwrap();
        let reader = dir.file(LOG, Open::Read).unwrap();
        assert!(file::lock(&reader, false).unwrap());
        assert!(read(&path).unwrap().transcript.pending().is_empty());
        assert_eq!(Session::open(&path).err().unwrap().name(), "SessionBusy");
        drop(reader);
        let empty = tmp.path().join("empty");
        Directory::create(&empty).unwrap();
        assert_eq!(Session::open(&empty).err().unwrap().name(), "FileNotFound");
        assert!(!empty.join(LOG).exists());
        // A header the picker could not read is never written.
        let escaped = Header {
            instructions: "\u{1}".repeat(100_000),
            ..header()
        };
        let (mut session, _) = Session::open(&tmp.path().join("escaped")).unwrap();
        assert_eq!(session.start(escaped).unwrap_err().name(), "JsonLimit");
    }

    #[test]
    fn repeated_turns_preserve_prefix() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        turn(&mut session, "one");
        drop(session);
        let original = fs::read(path.join(LOG)).unwrap();
        let (mut session, created) = Session::open(&path).unwrap();
        assert!(!created);
        session.load(&header(), &flag()).unwrap();
        let history = &session.history;
        assert_eq!(history.messages.len(), 3);
        assert_eq!(
            history.messages[0].content.as_deref(),
            Some("fixture instructions")
        );
        assert!(history.transcript.pending().is_empty());
        assert_eq!(history.tool_index, 0);
        // Text kept from a broken stream is an ordinary assistant message.
        text(&mut session, Role::User, "two");
        text(&mut session, Role::Assistant, "kept part");
        text(&mut session, Role::Assistant, "rest");
        drop(session);
        assert!(fs::read(path.join(LOG)).unwrap().starts_with(&original));
        let history = read(&path).unwrap();
        assert_eq!((prompts(&history), history.messages.len()), (2, 6));
        // The fixture records no usage, so cost must stay unknown, not zero.
        assert!(!history.usage.complete);
        assert!(history.usage.provider_cost().is_none());
    }

    #[test]
    fn failed_append_poisons_the_session() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        session.log = session.dir.file(LOG, Open::Read).unwrap();
        assert!(session.append(keep_system()).is_err());
        assert_eq!(
            session.append(keep_system()).unwrap_err().name(),
            "LogFailed"
        );
    }

    #[test]
    fn unfinished_calls_are_reported_and_tails_never_repaired() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        text(&mut session, Role::User, "one");
        called(&mut session, "pending");
        drop(session);
        let original = fs::read(path.join(LOG)).unwrap();
        let (mut session, _) = Session::open(&path).unwrap();
        session.load(&header(), &flag()).unwrap();
        assert_eq!(session.history.transcript.pending(), &["pending"]);
        drop(session);
        assert_eq!(fs::read(path.join(LOG)).unwrap(), original);
        let mut log = fs::OpenOptions::new()
            .append(true)
            .open(path.join(LOG))
            .unwrap();
        log.write_all(b"{unfinished").unwrap();
        let damaged = fs::read(path.join(LOG)).unwrap();
        assert_eq!(read(&path).err().unwrap().name(), "IncompleteRecord");
        assert_eq!(load_error(&path).name(), "IncompleteRecord");
        assert_eq!(fs::read(path.join(LOG)).unwrap(), damaged);
    }

    #[test]
    fn recovery_drops_only_a_damaged_last_line_and_keeps_the_log() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        text(&mut session, Role::User, "one");
        called(&mut session, "pending");
        let recover = |path: &Path| recover(path, &flag());
        assert_eq!(recover(&path).err().unwrap().name(), "SessionBusy");
        drop(session);
        assert_eq!(recover(&path).err().unwrap().name(), "NothingToRecover");
        let intact = fs::read(path.join(LOG)).unwrap();
        for (n, tail) in [&b"{\"type\":\"mess"[..], b"{\"type\":\"other\"}\n"]
            .into_iter()
            .enumerate()
        {
            let damaged = [&intact[..], tail].concat();
            fs::write(path.join(LOG), &damaged).unwrap();
            let recovery = recover(&path).unwrap();
            let saved = format!("damaged-{}.jsonl", n + 1);
            assert_eq!(recovery.line, 4);
            assert_eq!(recovery.saved.as_deref(), Some(saved.as_str()));
            assert_eq!(recovery.history.transcript.pending(), &["pending"]);
            assert_eq!(fs::read(path.join(&saved)).unwrap(), damaged);
            assert_eq!(fs::read(path.join(LOG)).unwrap(), intact);
            assert_eq!(read(&path).unwrap().transcript.pending(), &["pending"]);
        }
        assert_eq!(recover(&path).err().unwrap().name(), "NothingToRecover");
        // Damage before the last line, or in the header, changes nothing.
        let lines: Vec<&[u8]> = intact.split_inclusive(|&b| b == b'\n').collect();
        let interior = [lines[0], lines[1], b"{\n", lines[2]].concat();
        fs::write(path.join(LOG), &interior).unwrap();
        let recovery = recover(&path).unwrap();
        assert_eq!((recovery.line, recovery.saved), (3, None));
        assert_eq!(recovery.error.name(), "InvalidJson");
        assert_eq!(fs::read(path.join(LOG)).unwrap(), interior);
        fs::write(path.join(LOG), &lines[0][..9]).unwrap();
        assert_eq!(recover(&path).err().unwrap().name(), "IncompleteRecord");
        assert!(!path.join("damaged-3.jsonl").exists());
        // Output files the kept records name must still exist.
        let mut session = start(&tmp.path().join("artifact"));
        text(&mut session, Role::User, "one");
        called(&mut session, "call");
        session.dir.file("tool-0.bin", Open::New).unwrap();
        assert!(result(
            &mut session,
            "call",
            json!({"status":"interrupted","artifact":"tool-0.bin"})
        ));
        session.log.write_all(b"{").unwrap();
        session.dir.remove("tool-0.bin").unwrap();
        drop(session);
        let path = tmp.path().join("artifact");
        assert_eq!(recover(&path).err().unwrap().name(), "MissingArtifact");
        assert!(!path.join("damaged-1.jsonl").exists());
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
            let tmp = crate::test_support::tempdir();
            let path = tmp.path().join("session");
            let mut session = start(&path);
            text(&mut session, Role::User, "one");
            called(&mut session, "call");
            session.dir.file("tool-0.bin", Open::New).unwrap();
            assert_eq!(result(&mut session, "call", content.clone()), valid);
            drop(session);
            let (mut session, _) = Session::open(&path).unwrap();
            let loaded = session.load(&header(), &flag());
            assert_eq!(loaded.is_ok(), valid, "{content}");
            if valid {
                let expected = content.get("artifact").is_some() as usize;
                assert_eq!(session.history.tool_index, expected);
            }
        }
    }

    #[test]
    fn a_recorded_approval_cannot_override_a_deny() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        text(&mut session, Role::User, "one");
        called(&mut session, "call");
        let policy = json!({"type":"policy","tool_call_id":"call","command":"printf unsafe >> counter",
            "cwd":"/fixture","decision":{"action":"deny"},"approval":"allow_once"});
        assert!(!write(&mut session, policy));
        drop(session);
        assert_eq!(load_error(&path).name(), "InvalidApproval");
    }

    #[test]
    fn rewind_drops_later_prompts_and_keeps_artifact_numbers() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("session");
        assert_eq!(
            rewind(&path, &header(), 1, &flag()).err().unwrap().name(),
            "NothingToRewind"
        );
        let interrupted = |session: &mut Session, artifact: &str| {
            called(session, "call");
            session.dir.file(artifact, Open::New).unwrap();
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
        session.load(&header(), &flag()).unwrap();
        let history = &session.history;
        assert_eq!((history.messages.len(), history.tool_index), (3, 1));
        // A dropped call ID may return; artifact numbers never repeat.
        text(&mut session, Role::User, "two again");
        interrupted(&mut session, "tool-1.bin");
        drop(session);
        let (prompt, history) = rewind(&path, &header(), 2, &flag()).unwrap();
        assert_eq!((prompt.as_str(), history.messages.len()), ("one", 1));
        assert_eq!(prompts(&read(&path).unwrap()), 0);
    }

    #[test]
    fn edits_keep_numbered_messages_and_check_new_ones() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        turn(&mut session, "one");
        text(&mut session, Role::User, "two");
        called(&mut session, "call");
        session.dir.file("tool-0.bin", Open::New).unwrap();
        result(
            &mut session,
            "call",
            json!({"status":"interrupted","artifact":"tool-0.bin"}),
        );
        drop(session);
        let seen = history(&path, &header(), &flag()).unwrap().messages;
        let new = |message: Message| Entry::New(Box::new(message));
        let user = |text: &str| new(Message::text(Role::User, text.into()));
        let edited = |status: &str, artifact: &str| {
            let message = json!({"role":"tool","tool_call_id":"call","content":"y",
                "result":{"status":status,"artifact":artifact}});
            new(serde_json::from_value(message).unwrap())
        };
        let edit_error = |entries: Vec<Entry>| {
            edit(&path, &header(), &seen, entries, &flag())
                .err()
                .unwrap()
                .name()
        };
        let keep = Entry::Keep;
        // Kept messages in order, after the system message; every call answered.
        assert_eq!(edit_error(vec![keep(1)]), "InvalidRecord");
        assert_eq!(edit_error(vec![keep(0), keep(2)]), "InvalidRecord");
        assert_eq!(edit_error(vec![keep(0), keep(3), keep(1)]), "InvalidRecord");
        assert_eq!(edit_error(vec![keep(0), keep(1), keep(9)]), "InvalidRecord");
        assert_eq!(
            edit_error(vec![keep(0), keep(1), keep(2), keep(3), keep(4)]),
            "UnansweredCall"
        );
        // A result is an existing one or the user's, naming an existing file.
        let call = |last: Entry| vec![keep(0), keep(1), keep(2), keep(3), keep(4), last];
        assert_eq!(
            edit_error(call(edited("exited", "tool-0.bin"))),
            "InvalidToolResult"
        );
        assert_eq!(
            edit_error(call(edited("edited", "tool-1.bin"))),
            "InvalidToolResult"
        );
        assert_eq!(
            edit(&path, &header(), &seen[..2], call(keep(5)), &flag())
                .err()
                .unwrap()
                .name(),
            "SessionChanged"
        );
        let history = edit(
            &path,
            &header(),
            &seen,
            call(edited("edited", "tool-0.bin")),
            &flag(),
        )
        .unwrap();
        assert_eq!(history.messages[5].content.as_deref(), Some("y"));
        // The record replays; later turns and rewinds count the new prompts.
        let seen = history.messages;
        edit(
            &path,
            &header(),
            &seen,
            vec![keep(0), user("zero"), keep(1), keep(2), keep(3)],
            &flag(),
        )
        .unwrap();
        let history = super::history(&path, &header(), &flag()).unwrap();
        let users: Vec<_> = (history.messages.iter())
            .filter(|m| m.role == Role::User)
            .map(|m| m.content.as_deref().unwrap())
            .collect();
        assert_eq!((users, history.tool_index), (vec!["zero", "one", "two"], 1));
        let (prompt, _) = rewind(&path, &header(), 2, &flag()).unwrap();
        assert_eq!(prompt, "one");
        // A prompt holds text, files, or both.
        let seen = super::history(&path, &header(), &flag()).unwrap().messages;
        let mut only = Message::text(Role::User, String::new());
        let prompt = |message: &Message| vec![keep(0), new(message.clone())];
        let refused = edit(&path, &header(), &seen, prompt(&only), &flag());
        assert_eq!(refused.err().unwrap().name(), "InvalidRecord");
        only.files = vec![crate::media::Media {
            kind: crate::media::Kind::Png,
            bytes: 10,
            width: 1,
            height: 1,
            sha256: "a".repeat(64),
            name: None,
        }];
        edit(&path, &header(), &seen, prompt(&only), &flag()).unwrap();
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
            json!({"type":"message","message":{"role":"tool","content":"x","tool_call_id":"x","result":{"status":"interrupted"}}}),
            json!({"type":"message","message":{"role":"user","content":"x","result":{"status":"not_run"}}}),
            json!({"type":"policy","tool_call_id":"x","command":"c","cwd":"/","decision":null,"approval":null}),
            json!({"type":"policy","tool_call_id":"x","command":"c","cwd":"/","decision":null,"approval":null,"not_executed":"not_run"}),
            json!({"type":"edit","messages":[]}),
            json!({"type":"edit","messages":[1]}),
            json!({"type":"rewind","turns":0}),
            json!({"type":"final","outcome":"completed"}),
            session_header.clone(),
        ] {
            let tmp = crate::test_support::tempdir();
            let path = tmp.path().join("session");
            let mut session = start(&path);
            turn(&mut session, "one");
            assert!(!write(&mut session, corrupt.clone()), "{corrupt}");
            turn(&mut session, "two");
            drop(session);
            let original = fs::read(path.join(LOG)).unwrap();
            assert!(read(&path).is_err(), "{corrupt}");
            load_error(&path);
            assert_eq!(fs::read(path.join(LOG)).unwrap(), original);
        }
        // An answer needs a question.
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        let answer =
            json!({"type":"message","message":{"role":"assistant","content":"outside a turn"}});
        assert!(!write(&mut session, answer));
        drop(session);
        assert_eq!(load_error(&path).name(), "InvalidRecord");
    }

    #[test]
    fn older_formats_are_rejected_not_migrated() {
        let tmp = crate::test_support::tempdir();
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
        let tmp = crate::test_support::tempdir();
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
            "Cancelled"
        );
        assert_eq!(fs::read(path.join(LOG)).unwrap(), original);
        session.bytes = HISTORY_LIMIT;
        assert_eq!(
            session.append(keep_system()).unwrap_err().name(),
            "HistoryLimit"
        );
        assert!(!session.failed);
        session.bytes = 0;
        session.records = RECORD_COUNT_LIMIT;
        assert_eq!(
            session.append(keep_system()).unwrap_err().name(),
            "HistoryLimit"
        );
        assert_eq!(fs::read(path.join(LOG)).unwrap(), original);
        session.log.set_len(HISTORY_LIMIT as u64 + 1).unwrap();
        drop(session);
        assert_eq!(read(&path).err().unwrap().name(), "HistoryLimit");
    }

    #[test]
    fn turns_are_numbered_across_processes_and_rotations() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        assert_eq!(session.turns(), 1, "a fresh session runs turn 1");
        session.debug(&json!({"turn":1}));
        assert_eq!(session.turns(), 2);
        // Another process goes on numbering, not back to one.
        drop(session);
        let (mut session, _) = Session::open(&path).unwrap();
        session.debug(&json!({"turn":2}));
        assert_eq!(session.turns(), 3);
        // A rotation keeps the count, however often it happens.
        for turn in 3..5 {
            drop(session);
            (session, _) = Session::open(&path).unwrap();
            session.dir.rename(DEBUG, DEBUG_OLD).unwrap();
            session.dir.file(DEBUG, Open::New).unwrap();
            assert_eq!(session.turns(), turn);
            session.debug(&json!({ "turn": turn }));
        }
        assert_eq!(session.turns(), 5);
        // A line that does not load counts for nothing.
        session.debug(&"not json, but a line in the log".to_string());
        assert_eq!(session.turns(), 5);
    }

    #[test]
    fn debug_log_keeps_two_bounded_files() {
        let tmp = crate::test_support::tempdir();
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
            assert_eq!(artifact_index(name), None);
        }
        assert_eq!(artifact_index("tool-0.bin"), Some(0));
        assert_eq!(artifact_index("tool-12.bin"), Some(12));
    }

    #[test]
    fn empty_logs_and_interrupted_headers_are_not_continuable() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("session");
        let (session, _) = Session::open(&path).unwrap();
        drop(session);
        assert_eq!(load_error(&path).name(), "InvalidSession");
        fs::write(path.join(LOG), b"{\"type\":\"session\"").unwrap();
        assert_eq!(load_error(&path).name(), "IncompleteRecord");
        assert_eq!(fs::read(path.join(LOG)).unwrap(), b"{\"type\":\"session\"");
    }

    #[test]
    fn reopening_never_follows_links_or_relaxes_permissions() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let tmp = crate::test_support::tempdir();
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
        let tmp = crate::test_support::tempdir();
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

    /// What a log loads to: its messages, pending calls, and output count.
    type Snapshot = (Vec<Message>, Vec<String>, usize);
    fn snapshot(history: &History) -> Snapshot {
        let pending = history.transcript.pending().iter().cloned().collect();
        (history.messages.clone(), pending, history.tool_index)
    }
    /// A record a writer may be asked to append: often one that fits the
    /// conversation so far, often one that does not.
    fn record(rng: &mut Rng, session: &Session, last: &Value) -> Value {
        let history = &session.history;
        let pending = history.transcript.pending().front();
        // How the last policy record says the call ends, if it came last.
        let policy = serde_json::from_value::<PolicyRecord>(last.clone()).ok();
        let skip = policy.map(|p| {
            let skip = crate::policy::skip_reason(p.decision.map(|d| d.action), p.approval);
            skip.unwrap()
                .map(|status| serde_json::to_value(status).unwrap())
        });
        let id = match pending {
            Some(id) if !rng.chance(10) => id.clone(),
            _ => rng.pick(&["c0", "x"]).to_string(),
        };
        let calls = history.messages.iter().flat_map(|m| &m.tool_calls);
        let called = calls
            .filter(|c| c.id == id)
            .find_map(|c| c.arguments(true).ok());
        let command = match called {
            Some(arguments) if !rng.chance(10) => arguments.command,
            _ => "true".into(),
        };
        let message = |message: Value| json!({"type": "message", "message": message});
        // A pending call is mostly answered; otherwise the turn goes on.
        let kind = match (pending, &skip) {
            (Some(_), Some(_)) => *rng.pick(&["result", "result", "result", "policy", "user"]),
            (Some(_), None) => *rng.pick(&["policy", "policy", "policy", "result", "edit"]),
            (None, _) => *rng.pick(&["user", "answer", "calls", "calls", "edit", "result"]),
        };
        match kind {
            "user" => message(json!({"role": "user", "content": rng.pick(&["ask", "é", ""])})),
            "answer" => {
                let mut record = message(json!({"role": "assistant", "content": "answer"}));
                if rng.chance(50) {
                    record["usage"] = json!({"prompt_tokens": 3, "completion_tokens": 1});
                }
                record
            }
            "calls" => {
                let mut assistant = Message::text(Role::Assistant, String::new());
                for n in 0..rng.range(1..=3) {
                    let id = format!("c{}", history.messages.len() * 4 + n);
                    let arguments = json!({"command": rng.pick(&["printf a", "true"])});
                    (assistant.tool_calls).push(Call::shell(id, arguments.to_string()));
                }
                message(serde_json::to_value(assistant).unwrap())
            }
            "policy" => {
                let decision = [
                    json!(null),
                    json!({"action": "allow"}),
                    json!({"action": "deny"}),
                ];
                let approval = [json!(null), json!(null), json!("allow_once"), json!("deny")];
                json!({"type": "policy", "tool_call_id": id, "command": command, "cwd": "/fixture",
                    "decision": rng.pick(&decision), "approval": rng.pick(&approval)})
            }
            "result" => {
                // Mostly the status the policy allows, sometimes any.
                let ran = ["exited", "exited", "signaled", "failed"];
                let status = match &skip {
                    _ if rng.chance(10) => json!(rng.pick(&["exited", "interrupted", "denied"])),
                    Some(Some(status)) => status.clone(),
                    Some(None) => json!(rng.pick(&ran)),
                    None => json!("interrupted"),
                };
                let mut result = json!({"status": status});
                match status.as_str().unwrap() {
                    "exited" => result["exit_code"] = json!(rng.below(3)),
                    "signaled" => result["signal"] = json!(9),
                    "failed" => result["error"] = json!("Broken"),
                    _ => {}
                }
                if rng.chance(if result.get("error").is_none() {
                    80
                } else {
                    10
                }) {
                    // The next output file, or one out of turn.
                    let name = artifact(history.tool_index + rng.chance(10) as usize);
                    let _ = session.dir.file(&name, Open::New);
                    result["artifact"] = json!(name);
                    result["output_bytes"] = json!(rng.below(3));
                }
                message(
                    json!({"role": "tool", "tool_call_id": id, "content": "x", "result": result}),
                )
            }
            _ => {
                let all = history.messages.len();
                let kept = if rng.chance(50) {
                    all
                } else {
                    rng.range(1..=all)
                };
                let mut messages: Vec<_> = (0..kept).map(Entry::Keep).collect();
                if rng.chance(50) {
                    let prompt = Message::text(Role::User, "new".into());
                    messages.push(Entry::New(Box::new(prompt)));
                }
                serde_json::to_value(Record::Edit { messages }).unwrap()
            }
        }
    }
    /// Writes a random conversation and returns what each line of its log
    /// loads to. A record the writer refuses must change nothing.
    fn conversation(rng: &mut Rng, path: &Path) -> Vec<Snapshot> {
        let mut session = start(path);
        let (mut snapshots, mut last) = (vec![snapshot(&session.history)], Value::Null);
        for _ in 0..rng.range(0..=40) {
            let record = record(rng, &session, &last);
            let before = (
                snapshot(&session.history),
                fs::read(path.join(LOG)).unwrap(),
            );
            let parsed = serde_json::from_value(record.clone());
            let taken = parsed.is_ok_and(|r| session.append(r).is_ok());
            let after = (
                snapshot(&session.history),
                fs::read(path.join(LOG)).unwrap(),
            );
            if taken {
                snapshots.push(after.0);
                last = record;
            } else {
                assert!(before == after, "a refused record changed the session");
            }
        }
        snapshots
    }

    #[test]
    fn every_whole_line_prefix_loads_and_a_torn_tail_recovers() {
        fuzz(50, |rng| {
            let tmp = crate::test_support::tempdir();
            let path = tmp.path().join("session");
            let snapshots = conversation(rng, &path);
            let log = fs::read(path.join(LOG)).unwrap();
            let ends: Vec<usize> = (1..=log.len()).filter(|&n| log[n - 1] == b'\n').collect();
            assert_eq!(ends.len(), snapshots.len());
            for (&end, expected) in ends.iter().zip(&snapshots) {
                fs::write(path.join(LOG), &log[..end]).unwrap();
                assert!(read(&path).ok().map(|h| snapshot(&h)).as_ref() == Some(expected));
            }
            // A crash mid-write leaves a log cut at any byte.
            let cut = rng.below(log.len());
            let whole = ends.iter().filter(|&&end| end <= cut).count();
            fs::write(path.join(LOG), &log[..cut]).unwrap();
            let torn = !(cut == 0 || ends.contains(&cut));
            let loaded = read(&path).err().map(|error| error.name());
            let recovered = recover(&path, &flag());
            if !torn {
                assert_eq!(recovered.err().unwrap().name(), "NothingToRecover");
                assert_eq!(fs::read(path.join(LOG)).unwrap(), &log[..cut]);
                return;
            }
            assert_eq!(loaded, Some("IncompleteRecord"));
            if whole == 0 {
                assert_eq!(recovered.err().unwrap().name(), "IncompleteRecord");
                assert_eq!(fs::read(path.join(LOG)).unwrap(), &log[..cut]);
                return;
            }
            let recovery = recovered.unwrap();
            assert_eq!(recovery.line, whole + 1);
            assert_eq!(recovery.saved.as_deref(), Some("damaged-1.jsonl"));
            assert_eq!(fs::read(path.join("damaged-1.jsonl")).unwrap(), &log[..cut]);
            assert_eq!(fs::read(path.join(LOG)).unwrap(), &log[..ends[whole - 1]]);
            assert!(snapshot(&read(&path).unwrap()) == snapshots[whole - 1]);
        });
    }

    #[test]
    fn damaged_logs_load_recover_or_fail_by_name_and_never_panic() {
        fuzz(100, |rng| {
            let tmp = crate::test_support::tempdir();
            let path = tmp.path().join("session");
            conversation(rng, &path);
            let damaged = rng.mutate(&fs::read(path.join(LOG)).unwrap());
            fs::write(path.join(LOG), &damaged).unwrap();
            let loaded = read(&path);
            let log = || fs::read(path.join(LOG)).unwrap();
            match recover(&path, &flag()) {
                Ok(recovery) => {
                    assert!(loaded.is_err());
                    if recovery.saved.is_none() {
                        assert_eq!(log(), damaged);
                        return;
                    }
                    // What is left is whole lines of the damaged log, and loads.
                    let kept = log();
                    assert!(damaged.starts_with(&kept) && kept.ends_with(b"\n"));
                    let again = recover(&path, &flag()).err().unwrap();
                    assert_eq!(again.name(), "NothingToRecover");
                }
                Err(error) => {
                    assert!(!error.name().is_empty());
                    assert!(loaded.is_err() || error.name() == "NothingToRecover");
                    assert_eq!(log(), damaged);
                }
            }
        });
    }
}
