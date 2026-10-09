//! One locked append log, and the record that names it. Loading history never
//! executes or repairs anything. A last line cut short by a crash is ignored,
//! and the next write drops it after saving the log as it was.
mod history;
mod list;

pub use history::{Attempt, Entry, Failure, History, PolicyRecord, REPLAY_LIMIT, Record, Settings};
pub use list::{Inventory, Listing, header, inventory, valid_id};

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
    io::{BufReader, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

const LOG: &str = "conversation.jsonl";
const VERSION: u64 = 6;
const RECORD_LIMIT: usize = 16 * 1024 * 1024;
const HISTORY_LIMIT: usize = 64 * 1024 * 1024;
const RECORD_COUNT_LIMIT: usize = 16_384;
/// The session record itself is far smaller than a general record; bound the
/// header-only read independently so listing many sessions stays cheap.
const HEADER_LIMIT: usize = 512 * 1024;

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
    /// When the session began, unix milliseconds.
    pub created_ms: u64,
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
            failed: false,
            history: History::default(),
            bytes: 0,
            records: 0,
        })
    }
    pub fn load(&mut self, expected: &Header, flag: &Flag) -> Result<()> {
        let scan = replay(&self.dir, &mut self.log, false, flag)?;
        scan.history.check(expected)?;
        (self.history, self.bytes, self.records) = (scan.history, scan.bytes, scan.records);
        // The exclusive lock covers both scanning and appending.
        self.log.seek(SeekFrom::Start(self.bytes as u64))?;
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
    /// still loads; the session takes no more. The first write after a load
    /// that found a cut last line saves the log as `damaged-N.jsonl`, then
    /// drops that line.
    fn write(&mut self, line: Vec<u8>) -> Result<()> {
        self.failed = true;
        if self.history.torn {
            save(&self.dir, &mut self.log)?;
            self.log.set_len(self.bytes as u64)?;
            self.log.sync_all()?;
            self.log.seek(SeekFrom::Start(self.bytes as u64))?;
            self.history.torn = false;
        }
        if let Err(error) = self.log.write_all(&line).and_then(|()| self.log.flush()) {
            let _ = self.log.set_len(self.bytes as u64);
            return Err(error.into());
        }
        self.bytes += line.len();
        self.records += 1;
        self.failed = false;
        Ok(())
    }
}

/// What of a log loads: the history of its records and their size.
struct Scan {
    history: History,
    bytes: usize,
    records: usize,
}
impl Scan {
    /// Applies one line, or fails and changes nothing. A line longer than a
    /// record comes cut, so the size check fails.
    fn line(&mut self, line: &[u8]) -> Result<()> {
        let count = line.len();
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
/// The whole log, which must load but for a last line a crash cut short,
/// and every output file it names. `keep` keeps the tail of records.
fn replay(dir: &Directory, log: &mut File, keep: bool, flag: &Flag) -> Result<Scan> {
    if log.metadata()?.len() > HISTORY_LIMIT as u64 {
        return Err(Error::new("HistoryLimit"));
    }
    let mut reader = BufReader::new(log);
    let mut scan = Scan {
        history: History::default(),
        bytes: 0,
        records: 0,
    };
    loop {
        cancel::check(flag)?;
        let line = file::line(&mut reader, RECORD_LIMIT + 1)?;
        if line.is_empty() {
            break;
        }
        scan.history.keep = keep;
        match scan.line(&line) {
            Err(error) if error.name() == "IncompleteRecord" && scan.records > 0 => {
                scan.history.torn = true;
            }
            result => result?,
        }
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
/// Validated, read-only snapshot, with the tail of records to show. Never
/// creates or repairs a session.
pub fn history(path: &Path, expected: &Header, flag: &Flag) -> Result<History> {
    let (dir, mut log) = shared(path)?;
    let history = replay(&dir, &mut log, true, flag)?.history;
    history.check(expected)?;
    Ok(history)
}

/// Lock an existing session to change it, and load it.
fn change(path: &Path, expected: &Header, flag: &Flag) -> Result<Session> {
    let mut session = Session::existing(path)?;
    session.load(expected, flag)?;
    Ok(session)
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

/// Record `settings` unless they are the session's already.
pub fn settle(path: &Path, expected: &Header, settings: Settings, flag: &Flag) -> Result<()> {
    let mut session = change(path, expected, flag)?;
    if session.history.settings.as_ref() != Some(&settings) {
        session.append(Record::Settings(settings))?;
    }
    Ok(())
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
            created_ms: 0,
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
        session.append(Record::Message { message }).unwrap();
    }
    fn settings(cwd: &str) -> Record {
        Record::Settings(Settings {
            name: Some("parser".into()),
            cwd: cwd.into(),
            profile: "fixture".into(),
            effort: None,
        })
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
    fn a_torn_last_line_is_ignored_then_saved_and_dropped_by_the_next_write() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        text(&mut session, Role::User, "one");
        called(&mut session, "pending");
        drop(session);
        let intact = fs::read(path.join(LOG)).unwrap();
        let (mut session, _) = Session::open(&path).unwrap();
        session.load(&header(), &flag()).unwrap();
        assert!(!session.history.torn);
        drop(session);
        assert_eq!(fs::read(path.join(LOG)).unwrap(), intact);
        let damaged = [&intact[..], b"{\"type\":\"mess"].concat();
        fs::write(path.join(LOG), &damaged).unwrap();
        // Reading and loading change nothing.
        let history = read(&path).unwrap();
        assert!(history.torn);
        assert_eq!(history.transcript.pending(), &["pending"]);
        let (mut session, _) = Session::open(&path).unwrap();
        session.load(&header(), &flag()).unwrap();
        assert_eq!(fs::read(path.join(LOG)).unwrap(), damaged);
        // The next write keeps the log as it was, then drops the cut line.
        session.append(settings("/fixture")).unwrap();
        drop(session);
        assert_eq!(fs::read(path.join("damaged-1.jsonl")).unwrap(), damaged);
        let kept = fs::read(path.join(LOG)).unwrap();
        assert!(kept.starts_with(&intact) && kept.ends_with(b"\n"));
        let history = read(&path).unwrap();
        assert!(!history.torn && history.settings.is_some());
        // A whole line that does not load, anywhere, is damage: a hard error.
        let lines: Vec<&[u8]> = intact.split_inclusive(|&b| b == b'\n').collect();
        for damaged in [
            [&intact[..], b"{\"type\":\"other\"}\n"].concat(),
            [lines[0], lines[1], b"{\n", lines[2]].concat(),
        ] {
            fs::write(path.join(LOG), &damaged).unwrap();
            assert!(read(&path).is_err());
            assert!(load_error(&path).name() != "");
            assert_eq!(fs::read(path.join(LOG)).unwrap(), damaged);
        }
        // So is a cut header: nothing is left to load.
        fs::write(path.join(LOG), &lines[0][..9]).unwrap();
        assert_eq!(read(&path).err().unwrap().name(), "IncompleteRecord");
        assert!(!path.join("damaged-2.jsonl").exists());
        // Output files the whole lines name must still exist.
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
        assert_eq!(read(&path).err().unwrap().name(), "MissingArtifact");
    }

    #[test]
    fn only_interrupted_and_invalid_results_may_skip_the_policy_record() {
        for (content, valid) in [
            (json!({"status":"interrupted"}), true),
            (
                json!({"status":"interrupted","artifact":"tool-0.bin"}),
                true,
            ),
            (json!({"status":"interrupted","artifact":"../x"}), false),
            (json!({"status":"interrupted","extra":1}), false),
            (json!({"status":"skipped","reason":"denied"}), false),
            (json!({"status":"interrupted","reason":"not_run"}), false),
            (
                json!({"status":"skipped","reason":"invalid","error":"why"}),
                true,
            ),
            (json!({"status":"skipped","reason":"invalid"}), false),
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
    fn an_edit_that_drops_later_prompts_keeps_artifact_numbers() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("session");
        let interrupted = |session: &mut Session, artifact: &str| {
            called(session, "call");
            session.dir.file(artifact, Open::New).unwrap();
            result(
                session,
                "call",
                json!({"status":"interrupted","artifact":artifact}),
            );
        };
        let keep = |path: &Path, count: usize| {
            let seen = read(path).unwrap().messages;
            let entries = (0..count).map(Entry::Keep).collect();
            edit(path, &header(), &seen, entries, &flag()).unwrap()
        };
        let mut session = start(&path);
        turn(&mut session, "one");
        text(&mut session, Role::User, "two");
        interrupted(&mut session, "tool-0.bin");
        drop(session);
        let history = keep(&path, 3);
        assert_eq!((history.messages.len(), history.tool_index), (3, 1));
        let (mut session, _) = Session::open(&path).unwrap();
        session.load(&header(), &flag()).unwrap();
        let history = &session.history;
        assert_eq!((history.messages.len(), history.tool_index), (3, 1));
        // A dropped call ID may return; artifact numbers never repeat.
        text(&mut session, Role::User, "two again");
        interrupted(&mut session, "tool-1.bin");
        drop(session);
        assert_eq!(keep(&path, 1).messages.len(), 1);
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
            json!({"type":"message","message":{"role":"user","content":"x","result":{"status":"skipped","reason":"not_run"}}}),
            json!({"type":"policy","tool_call_id":"x","command":"c","cwd":"/","decision":null,"approval":null}),
            json!({"type":"policy","tool_call_id":"x","command":"c","cwd":"/","decision":null,"approval":null,"not_executed":"not_run"}),
            json!({"type":"edit","messages":[]}),
            json!({"type":"edit","messages":[1]}),
            json!({"type":"rewind","turns":0}),
            json!({"type":"final","outcome":"completed"}),
            json!({"type":"settings","cwd":"relative","profile":"fixture","effort":null}),
            json!({"type":"settings","name":"","cwd":"/","profile":"fixture","effort":null}),
            json!({"type":"started","turn":2,"at_ms":0,"settings":{"cwd":"/","profile":"p","effort":null}}),
            json!({"type":"attempt","attempt":1,"http_status":200,"error":null,"bytes":0,"ms":0,
                "retry_ms":null,"output_ms":null,"answer_ms":null,"usage":null,"timings":null,
                "body_sha256":"0000000000000000"}),
            json!({"type":"done","outcome":"completed","error":null,"ms":0}),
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
    fn turns_are_numbered_and_their_attempts_and_end_belong_to_one() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        let Record::Settings(fixture) = settings("/fixture") else {
            unreachable!()
        };
        let started = |turn| Record::Started {
            turn,
            at_ms: 1,
            settings: fixture.clone(),
        };
        let attempt = |error: Option<&str>, usage| {
            Record::Attempt(Attempt {
                attempt: 1,
                http_status: 200,
                error: error.map(Into::into),
                usage,
                output_ms: Some([0, 2000]),
                body_sha256: "0123456789abcdef".into(),
                ..Attempt::default()
            })
        };
        let usage = crate::usage::Usage {
            prompt_tokens: 10,
            completion_tokens: 21,
            cached_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
            cost_usd: Some(0.5),
        };
        let done = |result: Result<crate::turn::Outcome>| Record::done(&result, 5);
        let completed = || done(Ok(crate::turn::Outcome::Completed));
        // Only a turn takes attempts and an end.
        assert!(session.append(attempt(None, Some(usage))).is_err());
        assert!(session.append(completed()).is_err());
        assert!(session.append(started(2)).is_err());
        session.append(started(1)).unwrap();
        // A failed attempt counts no tokens.
        assert!(
            session
                .append(attempt(Some("Broken"), Some(usage)))
                .is_err()
        );
        session.append(attempt(None, Some(usage))).unwrap();
        session.append(completed()).unwrap();
        assert!(session.append(completed()).is_err());
        // A crash may leave a turn without an end; the next goes on.
        session.append(started(2)).unwrap();
        session.append(attempt(Some("Broken"), None)).unwrap();
        drop(session);
        let (mut session, _) = Session::open(&path).unwrap();
        session.load(&header(), &flag()).unwrap();
        let history = &session.history;
        assert_eq!((history.turns, history.open), (2, true));
        assert_eq!(history.settings.as_ref(), Some(&fixture));
        // The usage folds as it did live: tokens, cost, and the speed.
        let usage = &history.usage;
        assert_eq!((usage.prompt, usage.completion), (10, 21));
        assert!(
            !usage.complete,
            "a failure after output leaves counts unknown"
        );
        assert_eq!(usage.decode.tokens, 20);
        session.append(started(3)).unwrap();
        session.append(done(Err(Error::new("Cancelled")))).unwrap();
        assert!(!session.history.open);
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
            if name == "newer" {
                session.append(settings("/elsewhere")).unwrap();
                // Settings further back than one read of the tail.
                turn(&mut session, &"x".repeat(100 * 1024));
            }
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
        assert_eq!(listed.entries[0].cwd, PathBuf::from("/elsewhere"));
        let named = listed.entries[0].settings.as_ref().unwrap();
        assert_eq!(named.name.as_deref(), Some("parser"));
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

    /// What a log loads to: its messages, pending calls, output count, turns,
    /// settings, and token counts.
    type Snapshot = (
        Vec<Message>,
        Vec<String>,
        usize,
        (u64, bool),
        Option<Settings>,
        (u64, u64, bool),
    );
    fn snapshot(history: &History) -> Snapshot {
        let pending = history.transcript.pending().iter().cloned().collect();
        let usage = &history.usage;
        (
            history.messages.clone(),
            pending,
            history.tool_index,
            (history.turns, history.open),
            history.settings.clone(),
            (usage.prompt, usage.completion, usage.complete),
        )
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
                .map(|reason| serde_json::to_value(reason).unwrap())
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
        // Turn records come anywhere, mostly where they fit.
        let turn = ["started", "attempt", "attempt", "done", "settings"];
        let kind = match (pending, &skip) {
            _ if rng.chance(25) => *rng.pick(&turn),
            (Some(_), Some(_)) => *rng.pick(&["result", "result", "result", "policy", "user"]),
            (Some(_), None) => *rng.pick(&["policy", "policy", "policy", "result", "edit"]),
            (None, _) => *rng.pick(&["user", "answer", "calls", "calls", "edit", "result"]),
        };
        let settings = |rng: &mut Rng| {
            let cwd = *rng.pick(&["/fixture", "/fixture/../x", "relative"]);
            let name = rng.pick(&[json!(null), json!("parser"), json!("")]).clone();
            json!({"name": name, "cwd": cwd, "profile": "fixture", "effort": null})
        };
        match kind {
            "user" => message(json!({"role": "user", "content": rng.pick(&["ask", "é", ""])})),
            "answer" => message(json!({"role": "assistant", "content": "answer"})),
            "settings" => {
                let mut record = settings(rng);
                record["type"] = json!("settings");
                record
            }
            "started" => {
                let turn = history.turns + 1 + rng.chance(10) as u64;
                json!({"type": "started", "turn": turn, "at_ms": 1, "settings": settings(rng)})
            }
            "attempt" => {
                let failed = rng.chance(30);
                let usage = json!({"prompt_tokens": 3, "completion_tokens": rng.below(3)});
                json!({"type": "attempt", "attempt": 1, "http_status": 200,
                    "error": if failed { json!("Broken") } else { json!(null) },
                    "bytes": 1, "ms": 1, "retry_ms": null,
                    "output_ms": if rng.chance(50) { json!([0, 1500]) } else { json!(null) },
                    "answer_ms": null,
                    "usage": if rng.chance(70) { usage } else { json!(null) },
                    "timings": null, "body_sha256": "0123456789abcdef"})
            }
            "done" => {
                let failed = rng.chance(30);
                json!({"type": "done",
                    "outcome": if failed { json!(null) } else { json!("completed") },
                    "error": if failed || rng.chance(10) { json!("Cancelled") } else { json!(null) },
                    "ms": 5})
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
                let ran = ["exited", "exited", "signaled", "failed", "limit"];
                let reasons = [json!(null), json!("denied"), json!("invalid")];
                let (status, reason) = match &skip {
                    _ if rng.chance(10) => (
                        *rng.pick(&["exited", "interrupted", "skipped"]),
                        rng.pick(&reasons).clone(),
                    ),
                    Some(Some(reason)) => ("skipped", reason.clone()),
                    Some(None) => (*rng.pick(&ran), json!(null)),
                    None if rng.chance(30) => ("skipped", json!("invalid")),
                    None => ("interrupted", json!(null)),
                };
                let mut result = json!({"status": status});
                let error = match status {
                    "exited" => {
                        result["exit_code"] = json!(rng.below(3));
                        None
                    }
                    "signaled" => {
                        result["signal"] = json!(9);
                        None
                    }
                    "failed" => Some(*rng.pick(&["Broken", "SpawnFailed", "CaptureFailed"])),
                    "limit" => Some(*rng.pick(&["OutputLimit", "Broken"])),
                    _ if reason == "invalid" => Some("why"),
                    _ => None,
                };
                if !reason.is_null() {
                    result["reason"] = reason;
                }
                if let Some(error) = error {
                    result["error"] = json!(error);
                }
                // Only a harness failure or an invalid call has no output file.
                if rng.chance(if matches!(error, Some("Broken" | "why")) {
                    10
                } else {
                    80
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

    /// Appends a settings record, the write that drops a torn tail.
    fn write_once(path: &Path) -> Result<()> {
        let (mut session, _) = Session::open(path)?;
        session.load(&header(), &flag())?;
        session.append(settings("/fixture"))
    }

    #[test]
    fn every_whole_line_prefix_loads_and_a_torn_tail_is_dropped() {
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
            let loaded = read(&path);
            if cut == 0 || whole == 0 {
                assert_eq!(loaded.err().unwrap().name(), "IncompleteRecord");
                assert_eq!(write_once(&path).err().unwrap().name(), "IncompleteRecord");
                assert_eq!(fs::read(path.join(LOG)).unwrap(), &log[..cut]);
                return;
            }
            let loaded = loaded.unwrap();
            assert!(snapshot(&loaded) == snapshots[whole - 1]);
            if ends.contains(&cut) {
                assert!(!loaded.torn);
                return;
            }
            assert!(loaded.torn);
            assert_eq!(fs::read(path.join(LOG)).unwrap(), &log[..cut]);
            write_once(&path).unwrap();
            assert_eq!(fs::read(path.join("damaged-1.jsonl")).unwrap(), &log[..cut]);
            let kept = fs::read(path.join(LOG)).unwrap();
            let line = serde_json::to_vec(&settings("/fixture")).unwrap();
            assert_eq!(kept, [&log[..ends[whole - 1]], &line, b"\n"].concat());
            assert!(!read(&path).unwrap().torn);
        });
    }

    #[test]
    fn damaged_logs_load_or_fail_by_name_and_never_panic() {
        fuzz(100, |rng| {
            let tmp = crate::test_support::tempdir();
            let path = tmp.path().join("session");
            conversation(rng, &path);
            let damaged = rng.mutate(&fs::read(path.join(LOG)).unwrap());
            fs::write(path.join(LOG), &damaged).unwrap();
            let log = || fs::read(path.join(LOG)).unwrap();
            match read(&path) {
                Ok(history) => {
                    assert_eq!(log(), damaged);
                    // A header from another config refuses the write.
                    if write_once(&path).is_err() {
                        assert_eq!(log(), damaged);
                        assert!(!path.join("damaged-1.jsonl").exists());
                        return;
                    }
                    let saved = fs::read(path.join("damaged-1.jsonl")).ok();
                    assert_eq!(saved.is_some(), history.torn);
                    assert!(saved.is_none_or(|saved| saved == damaged));
                    // What is left is whole lines of the damaged log, and loads.
                    let line = serde_json::to_vec(&settings("/fixture")).unwrap();
                    let kept = log();
                    let whole = &kept[..kept.len() - line.len() - 1];
                    assert!(damaged.starts_with(whole) && kept.ends_with(b"\n"));
                    assert!(!read(&path).unwrap().torn);
                }
                Err(error) => {
                    assert!(!error.name().is_empty());
                    assert!(write_once(&path).is_err());
                    assert_eq!(log(), damaged);
                }
            }
        });
    }
}
