//! One append log, locked by its one writer, and the record that names it.
//! Readers take no lock: they read the whole lines the log holds. Loading
//! history never executes or repairs anything. A last line cut short by a
//! crash is ignored, and the next write drops it after saving the log as it
//! was.
mod follow;
mod history;
mod id;
mod list;
mod live;
mod spending;
mod trace;

pub use follow::{Appended, Follow, Tail};
pub use live::{
    Chunk, Disposition, Kind, LIVE_BYTES, LIVE_LINES, Level, Line, Live, Phase, Reader,
};

pub use history::{
    Attempt, Child, Entry, Frame, History, McpRecord, Outcome, PolicyRecord, REPLAY_LIMIT, Record,
    Settings, Warm,
};
pub use id::{argument, find, id, locate, new_id, under_root, valid_id};
pub use list::{Inventory, Listing, checked, inventory, recorded, unchecked, working};
pub use spending::{Agent, Snapshot, Spending};
pub(crate) use trace::turn;
pub use trace::{Build, Origin, Trace};

use crate::{
    cancel::{self, Flag},
    error::{Error, Fact, PathLabel, Result},
    executor::Argv,
    file::{self, Directory, Open},
};
use lh_core::{conversation::Message, json};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom, Write},
    ops::Range,
    path::{Path, PathBuf},
};

const LOG: &str = "conversation.jsonl";
/// The only session format accepted by this build; older logs are never converted.
pub const VERSION: u64 = 13;
const RECORD_LIMIT: usize = 16 * 1024 * 1024;
const HISTORY_LIMIT: usize = 64 * 1024 * 1024;
const RECORD_COUNT_LIMIT: usize = 16_384;
/// Each refresh reserves one bounded billing record and one bounded turn end,
/// including their newlines, before the provider may charge for the request.
const WARM_RECORD_LIMIT: usize = 64 * 1024;
/// The session record itself is far smaller than a general record; bound the
/// header-only read independently so listing many sessions stays cheap.
const HEADER_LIMIT: usize = 512 * 1024;

/// The command launcher the session began with, fixed for a loaded turn.
/// `/environment` records a later one as a settings record; lh edits neither.
/// Target context belongs to the launcher, whatever it is: a directory, a
/// host, a database. Where requests go and what the model sees are frames.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Header {
    pub environment: Argv,
    /// When the session began, unix milliseconds.
    pub created_ms: u64,
}
impl Header {
    fn validate(&self) -> Result<()> {
        self.environment
            .validate()
            .map_err(|e| e.field("environment"))?;
        let program = &self.environment.program;
        if program.to_str().unwrap().contains('/')
            && (!program.is_absolute()
                || file::resolve(Path::new("/"), program)?.as_os_str() != program.as_os_str())
        {
            return Err(Error::new("InvalidArgv").field("environment"));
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
    warm_reserved: bool,
    done_reserved: bool,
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
        let session = Self::lock(dir, created)?;
        // A new session's log, its directory and the parent's entry for it
        // reach the disk before any record names it.
        if created {
            session.dir.sync()?;
            file::sync_directory(match path.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent,
                _ => Path::new("."),
            })?;
        }
        // A crash between making the log and writing its first line leaves
        // it empty: under the lock, that is still a new session.
        let empty = session.log.metadata()?.len() == 0;
        Ok((session, created || empty))
    }
    /// A session that exists; load it next.
    pub fn existing(path: &Path) -> Result<Self> {
        Self::lock(Directory::open(path)?, false)
    }
    /// An existing directory without a log is not a new session: the log
    /// is only created along with the directory.
    fn lock(dir: Directory, created: bool) -> Result<Self> {
        let log = dir.file(LOG, if created { Open::New } else { Open::Write })?;
        // `busy` holds the lock for an instant to look: retry briefly so a
        // look from another process does not fail a turn.
        let mut tries = 0;
        while !file::lock(&log)? {
            tries += 1;
            if tries == 5 {
                return Err(Error::new("SessionBusy"));
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        Ok(Self {
            dir,
            log,
            failed: false,
            history: History::default(),
            bytes: 0,
            records: 0,
            warm_reserved: false,
            done_reserved: false,
        })
    }
    pub fn load(&mut self, flag: &Flag) -> Result<()> {
        self.log.seek(SeekFrom::Start(0))?;
        let scan = replay(&mut self.log, false, None, flag)?;
        (self.history, self.bytes, self.records) = (scan.history, scan.bytes, scan.records);
        // The exclusive lock covers both scanning and appending.
        self.log.seek(SeekFrom::Start(self.bytes as u64))?;
        // Only a log this build reads is one whose directory it tidies. Under
        // the lock, no turn is writing: the live files left here are ones no
        // reader will see finish.
        live::sweep(&self.dir);
        Ok(())
    }
    /// The length of the log as loaded and written so far.
    pub fn bytes(&self) -> u64 {
        self.bytes as u64
    }
    /// Reserve a refresh's billing and a subsequent completion before sending
    /// a billable request. Repeated calls are idempotent; refusal preserves any
    /// existing reservation, especially the completion owed after a refresh.
    pub fn reserve_warming(&mut self) -> bool {
        let bytes = HISTORY_LIMIT.saturating_sub(self.bytes);
        let records = RECORD_COUNT_LIMIT.saturating_sub(self.records);
        if self.failed || bytes < 2 * WARM_RECORD_LIMIT || records < 2 {
            return false;
        }
        self.warm_reserved = true;
        self.done_reserved = true;
        true
    }
    /// Writes the session record, then the first frame.
    pub fn start(&mut self, header: Header, frame: Frame) -> Result<()> {
        header.validate()?;
        let mut record = serde_json::to_value(&header)?;
        record["version"] = VERSION.into();
        record["type"] = "session".into();
        let line = self.encode(&record, RECORD_LIMIT)?;
        // The picker reads the header alone, within a smaller bound.
        if line.len() > HEADER_LIMIT {
            return Err(Error::new("JsonLimit"));
        }
        self.history = History::new(header);
        self.write(line)?;
        self.append(Record::Frame(frame))
    }
    /// Writes `frame` when it differs from the newest, and whether it did.
    pub fn frame(&mut self, frame: Frame) -> Result<bool> {
        let differs = self.history.frame.as_ref() != Some(&frame);
        if differs {
            self.append(Record::Frame(frame))?;
        }
        Ok(differs)
    }
    /// Applies `record` to the history, then writes it.
    pub fn append(&mut self, record: Record) -> Result<()> {
        let warm = matches!(&record, Record::Warm(_));
        let done = matches!(&record, Record::Done { .. });
        let reserved = (self.warm_reserved, self.done_reserved);
        let limit = if warm || (done && self.done_reserved) {
            WARM_RECORD_LIMIT
        } else {
            RECORD_LIMIT
        };
        if warm {
            self.warm_reserved = false;
            // Even an unreserved refresh must leave room for a real Done.
            self.done_reserved = true;
        } else if done {
            self.done_reserved = false;
        }
        let encoded = self.encode(&record, limit).and_then(|line| {
            self.history.apply(record)?;
            Ok(line)
        });
        let line = match encoded {
            Ok(line) => line,
            Err(error) => {
                (self.warm_reserved, self.done_reserved) = reserved;
                return Err(error);
            }
        };
        self.write(line)?;
        // Idle refresh billing has no later Done to make it durable.
        // Both reach the disk before anyone acts on their publication.
        match (warm, done) {
            (true, _) => self.sync("warm"),
            (_, true) => self.sync("done"),
            _ => Ok(()),
        }
    }
    /// Makes the decisions appended so far durable: a call's policy record
    /// reaches the disk before the call has any effect.
    pub fn sync_decisions(&mut self) -> Result<()> {
        self.sync("policy")
    }
    /// A failed sync faults the log as a failed write does: what it holds
    /// past the last sync may be lost, so the session takes no more.
    fn sync(&mut self, _kind: &'static str) -> Result<()> {
        #[cfg(test)]
        if fault::take(self.dir.path(), _kind) {
            self.failed = true;
            return Err(std::io::Error::from_raw_os_error(libc::EIO).into());
        }
        if let Err(error) = self.log.sync_data() {
            self.failed = true;
            return Err(error.into());
        }
        Ok(())
    }
    fn encode(&self, value: &impl Serialize, limit: usize) -> Result<Vec<u8>> {
        if self.failed {
            return Err(Error::new("LogFailed"));
        }
        // Include the newline in the same bound used by the reader.
        let mut line = json::encode(value, limit - 1)?;
        line.push(b'\n');
        let reserved = usize::from(self.warm_reserved) + usize::from(self.done_reserved);
        let bytes = HISTORY_LIMIT
            .checked_sub(self.bytes)
            .and_then(|bytes| bytes.checked_sub(reserved * WARM_RECORD_LIMIT))
            .ok_or_else(full)?;
        let records = RECORD_COUNT_LIMIT
            .checked_sub(self.records)
            .and_then(|records| records.checked_sub(reserved))
            .ok_or_else(full)?;
        if records == 0 || line.len() > bytes {
            return Err(full());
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

impl Drop for Session {
    fn drop(&mut self) {
        file::unlock(&self.log);
    }
}

/// Planted sync failures, for tests that drive a session through a turn or
/// the runtime: the next sync of that kind in that session directory fails.
#[cfg(test)]
pub(crate) mod fault {
    use std::{
        path::{Path, PathBuf},
        sync::Mutex,
    };
    static PLANTED: Mutex<Vec<(PathBuf, &'static str)>> = Mutex::new(Vec::new());
    /// A directory not made yet is named through its parent's real path.
    fn canonical(path: &Path) -> PathBuf {
        std::fs::canonicalize(path)
            .or_else(|_| {
                let parent = std::fs::canonicalize(path.parent().unwrap_or(path))?;
                Ok::<_, std::io::Error>(parent.join(path.file_name().unwrap_or_default()))
            })
            .unwrap_or_else(|_| path.to_owned())
    }
    /// The next `kind` sync (`done`, `warm` or `policy`) under `dir` fails.
    pub(crate) fn plant(dir: &Path, kind: &'static str) {
        let mut planted = PLANTED.lock().unwrap_or_else(|e| e.into_inner());
        planted.push((canonical(dir), kind));
    }
    pub(super) fn take(dir: &Path, kind: &str) -> bool {
        let mut planted = PLANTED.lock().unwrap_or_else(|e| e.into_inner());
        if planted.is_empty() {
            return false;
        }
        let dir = canonical(dir);
        let found = planted.iter().position(|(at, k)| *at == dir && *k == kind);
        found.map(|at| planted.remove(at)).is_some()
    }
}

/// The current log's last whole-line boundary, before a new writer starts.
/// Ignore only an unterminated suffix; do not load history, repair the log,
/// or validate records here. The writer retains the sole header/version and
/// history validation path, so unsupported logs are never repaired.
/// Read at most one record plus its preceding newline into an 8 KiB buffer.
pub(crate) fn complete_end(path: &Path) -> Result<Option<u64>> {
    let Some(dir) = file::missing(Directory::open(path))? else {
        return Ok(None);
    };
    let Some(mut log) = file::missing(dir.file(LOG, Open::Read))? else {
        return Ok(None);
    };
    let len = log.metadata()?.len();
    if len > HISTORY_LIMIT as u64 {
        return Err(full());
    }
    let first = len.saturating_sub(RECORD_LIMIT as u64 + 1);
    let mut end = len;
    let mut bytes = [0; 8192];
    while end > first {
        let count = (end - first).min(bytes.len() as u64) as usize;
        let start = end - count as u64;
        log.seek(SeekFrom::Start(start))?;
        log.read_exact(&mut bytes[..count])?;
        if let Some(index) = bytes[..count].iter().rposition(|byte| *byte == b'\n') {
            return Ok(Some(start + index as u64 + 1));
        }
        end = start;
    }
    if end != 0 {
        return Err(Error::new("RecordLimit"));
    }
    Ok(Some(0))
}

/// A log at its limit takes no more. Compaction cannot help: it only hides
/// records, and the log keeps them all.
fn full() -> Error {
    let next = "start a new session: :new, or lh run without --session";
    Error::new("HistoryLimit").with(Fact::Detail("next", next.into()))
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
            return Err(full());
        }
        if count > RECORD_LIMIT {
            return Err(Error::new("RecordLimit"));
        }
        if line.last() != Some(&b'\n') {
            return Err(Error::new("IncompleteRecord"));
        }
        match self.history.header {
            None => {
                let limit = self.history.limit();
                self.history = History::new(parse_header(line)?);
                self.history.set_limit(limit);
            }
            Some(_) => self.history.apply(json::parse(line)?)?,
        }
        self.bytes += count;
        self.records += 1;
        Ok(())
    }
}
/// The whole log, which must load but for a last line a crash cut short or a
/// writer is still writing. An output file it names is checked only when
/// read. `keep` keeps the tail of records, up to `limit` messages (`None`
/// keeps `REPLAY_LIMIT`). What a writer appends after the read began is left out.
fn replay(log: &mut File, keep: bool, limit: Option<usize>, flag: &Flag) -> Result<Scan> {
    let len = log.metadata()?.len();
    if len > HISTORY_LIMIT as u64 {
        return Err(full());
    }
    let mut reader = BufReader::new((&*log).take(len));
    let mut scan = Scan {
        history: History::keeping(limit),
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
    // An empty log is no session yet.
    if scan.history.header().is_none() {
        return Err(Error::new("InvalidSession"));
    }
    Ok(scan)
}
/// Decode and validate a session header without loading or changing a log.
pub fn parse_header(line: &[u8]) -> Result<Header> {
    let mut value = json::value(line)?;
    let object = value.as_object_mut().ok_or(Error::new("InvalidSession"))?;
    if object.remove("type").as_ref().and_then(Value::as_str) != Some("session") {
        return Err(Error::new("InvalidSession"));
    }
    let version = object.remove("version").and_then(|v| v.as_u64());
    if version != Some(VERSION) {
        let mut error = Error::new("UnsupportedVersion");
        if let Some(found) = version {
            error = error.with(Fact::Detail("found", found.to_string()));
        }
        return Err(error.with(Fact::Detail("expected", VERSION.to_string())));
    }
    let header: Header = serde_json::from_value(value)?;
    header.validate()?;
    Ok(header)
}

/// A path for a new session under `sessions`, with an id no session there
/// has; the root is made when it is not there. The first turn creates the
/// session: a directory nobody writes is never a session.
pub fn fresh(sessions: &Path) -> Result<PathBuf> {
    file::create_dir(sessions)?;
    Directory::open(sessions)?;
    // Unbounded: a draw collides with chance n/2^40 for n sessions.
    loop {
        let path = sessions.join(new_id()?);
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(path),
            Err(error) => return Err(Error::from(error).path(&path)),
            Ok(_) => {}
        }
    }
}
/// The file that marks a session removed: it and its children stay on disk,
/// and the picker leaves them out.
pub const REMOVED: &str = ".removed";

/// Mark `path` removed, and its children with it: nothing is deleted, so a
/// session's files stay readable by their id. A log this build does not read
/// is refused before anything is written.
pub fn removed_by(path: &Path) -> Result<()> {
    recognized(path)?;
    std::fs::write(path.join(REMOVED), "").map_err(|error| Error::from(error).path(path))?;
    for (_, child) in children(path) {
        // A child whose log this build cannot read keeps its directory as is.
        if recognized(&child).is_ok() {
            removed_by(&child)?;
        }
    }
    Ok(())
}
/// A session directory this build may mark: its log reads, or it has none.
fn recognized(path: &Path) -> Result<()> {
    match recorded(path) {
        Err(error) if error.name() == "FileNotFound" => Ok(()),
        result => result.map(drop),
    }
}

/// Whether `path` is marked removed.
pub fn is_removed(path: &Path) -> bool {
    path.join(REMOVED).exists()
}
/// Open the log to read it, without a lock: a turn may be writing it.
fn reader(path: &Path) -> Result<File> {
    Directory::open(path)?.file(LOG, Open::Read)
}
/// The records of `path` whose lines lie in `start..end`, each with the log
/// length it ends at, as following pairs them. A line `start` cut in two is
/// dropped, so a read backwards continues where the last one began, and a line
/// `end` cut in two is left for the read that covers it.
pub fn range(path: &Path, start: u64, end: u64) -> Result<Vec<(u64, Record)>> {
    let mut log = reader(path)?;
    let len = log.metadata()?.len();
    let end = end.min(len);
    if start >= end {
        return Ok(Vec::new());
    }
    let aligned = match start {
        0 => true,
        _ => {
            let mut before = [0u8; 1];
            log.seek(SeekFrom::Start(start - 1))?;
            log.read_exact(&mut before)?;
            before[0] == b'\n'
        }
    };
    let mut buffer = vec![0u8; usize::try_from(end - start).unwrap_or(0)];
    log.seek(SeekFrom::Start(start))?;
    log.read_exact(&mut buffer)?;
    let mut records = Vec::new();
    let mut at = start;
    for (index, line) in buffer.split_inclusive(|byte| *byte == b'\n').enumerate() {
        if line.last() != Some(&b'\n') {
            break;
        }
        at += line.len() as u64;
        if index == 0 && !aligned {
            continue;
        }
        if let Ok(record) = json::parse(line) {
            records.push((at, record));
        }
    }
    Ok(records)
}
/// Validated, read-only snapshot, with the tail of records to show. Never
/// creates or repairs a session.
pub fn history(path: &Path, flag: &Flag) -> Result<History> {
    Ok(follow(path, flag)?.0)
}
/// `history`, and where to follow the log from: the end of what it read.
pub fn follow(path: &Path, flag: &Flag) -> Result<(History, Tail)> {
    follow_with(path, None, flag)
}
/// `follow`, keeping every record the log holds, for a view that shows the
/// whole transcript. The byte limit still bounds the log.
pub fn follow_all(path: &Path, flag: &Flag) -> Result<(History, Tail)> {
    follow_with(path, Some(usize::MAX), flag)
}
fn follow_with(path: &Path, limit: Option<usize>, flag: &Flag) -> Result<(History, Tail)> {
    let mut log = reader(path)?;
    let scan = replay(&mut log, true, limit, flag)?;
    Ok((scan.history, Tail::new(path, scan.bytes as u64)))
}
/// Whether a turn holds the session at `path`, in this process or another.
pub fn busy(path: &Path) -> bool {
    let Ok(log) = reader(path) else {
        return false;
    };
    match file::lock(&log) {
        Ok(true) => {
            file::unlock(&log);
            false
        }
        _ => true,
    }
}
/// The children of the session at `path`, by name: the sessions in its
/// `agents` directory.
pub fn children(path: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(path.join("agents")) else {
        return Vec::new();
    };
    let mut children: Vec<_> = (entries.flatten())
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| Some((entry.file_name().into_string().ok()?, entry.path())))
        .collect();
    children.sort();
    children
}
/// What the children of the session at `path` spent, and theirs, priced as
/// they were; one that cannot be read has no price.
pub fn spent(path: &Path, flag: &Flag) -> lh_core::usage::UsageTotal {
    let mut total = lh_core::usage::UsageTotal::default();
    for (_, child) in children(path) {
        match history(&child, flag) {
            Ok(history) => {
                total.spent(&history.usage);
                total.spent(&history.warming);
            }
            Err(_) => total.unpriced = true,
        }
        total.spent(&spent(&child, flag));
    }
    total
}

/// Lock an existing session to change it, and load it.
fn change(path: &Path, flag: &Flag) -> Result<Session> {
    let mut session = Session::existing(path)?;
    session.load(flag)?;
    Ok(session)
}

/// Replace the conversation with `entries`, whose numbers index `seen`. Fails
/// if the session changed since `seen` was read. The history after, and the
/// part of the log written.
pub fn edit(
    path: &Path,
    seen: &[Message],
    entries: Vec<Entry>,
    flag: &Flag,
) -> Result<(History, Range<u64>)> {
    let mut session = change(path, flag)?;
    if session.history.messages != seen {
        return Err(Error::new("SessionChanged"));
    }
    let start = session.bytes();
    session.append(Record::Edit { messages: entries })?;
    let written = start..session.bytes();
    Ok((std::mem::take(&mut session.history), written))
}

/// Builds the frame to record from the session as it is under the lock: its
/// newest frame and its conversation.
pub type Framer<'a> = &'a dyn Fn(&History) -> Frame;

/// Record the settings in `now` that differ from `base`, the ones the view
/// had, over the session's newest: what another view changed meanwhile
/// stays. Without both, `now` whole. Then the frame `frame` builds for the
/// conversation, when given and it differs. The part of the log written,
/// empty if none.
pub fn settle(
    path: &Path,
    base: Option<&Settings>,
    now: &Settings,
    frame: Option<Framer<'_>>,
    flag: &Flag,
) -> Result<Range<u64>> {
    let mut session = change(path, flag)?;
    let start = session.bytes();
    let logged = session.history.settings.clone();
    let settings = match (base, logged.clone()) {
        (Some(base), Some(mut next)) => {
            if now.name != base.name {
                next.name.clone_from(&now.name);
            }
            if now.profile != base.profile {
                next.profile.clone_from(&now.profile);
            }
            if now.effort != base.effort {
                next.effort = now.effort;
            }
            if now.environment != base.environment {
                next.environment.clone_from(&now.environment);
            }
            next
        }
        _ => now.clone(),
    };
    if logged.as_ref() != Some(&settings) {
        session.append(Record::Settings(settings))?;
    }
    if let Some(frame) = frame {
        session.frame(frame(&session.history))?;
    }
    Ok(start..session.bytes())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::Wire;
    use lh_core::conversation::{Call, Role, artifact, artifact_index};
    use lh_testkit::{Rng, fuzz, tempdir};
    use serde_json::json;
    use std::{fs, sync::atomic::AtomicBool};

    fn header() -> Header {
        Header {
            environment: vec!["/bin/sh".into(), "-c".into()].try_into().unwrap(),
            created_ms: 0,
        }
    }
    fn frame() -> Frame {
        Frame {
            endpoint: "http://127.0.0.1:1/model".into(),
            wire: Wire::ChatCompletions,
            model: "fixture".into(),
            effort: None,
            max_tokens: None,
            instructions: "fixture instructions\n".into(),
            tools: vec![json!({"name": "shell"})],
            extra_body: None,
            cache_ttl: None,
        }
    }
    fn flag() -> Flag {
        AtomicBool::new(false)
    }
    fn start(path: &Path) -> Session {
        let (mut session, created) = Session::open(path).unwrap();
        assert!(created);
        session.start(header(), frame()).unwrap();
        session
    }
    fn warm() -> Warm {
        Warm {
            at_ms: 0,
            phase: lh_core::warming::Phase::Idle,
            source: 0,
            exchange: Attempt {
                attempt: 1,
                http_status: 200,
                usage: Some(
                    lh_core::usage::Usage::parse(&json!({
                        "prompt_tokens": 20, "completion_tokens": 1, "cost": 0.125
                    }))
                    .unwrap(),
                ),
                body_sha256: "0123456789abcdef".into(),
                ..Attempt::default()
            },
        }
    }
    #[test]
    fn follow_all_keeps_every_message_and_follow_keeps_the_web_tail() {
        let tmp = tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        for n in 0..(REPLAY_LIMIT + 1) {
            session
                .append(Record::Message {
                    message: Message::text(Role::User, format!("q{n}")),
                })
                .unwrap();
            session
                .append(Record::Message {
                    message: Message::text(Role::Assistant, format!("a{n}")),
                })
                .unwrap();
        }
        drop(session);
        let messages = |history: &History| {
            (history.tail.iter())
                .filter(|record| matches!(record, Record::Message { .. }))
                .count()
        };
        let (all, _) = follow_all(&path, &flag()).unwrap();
        assert_eq!(all.messages.len(), 2 * (REPLAY_LIMIT + 1) + 1);
        assert_eq!(messages(&all), 2 * (REPLAY_LIMIT + 1));
        assert_eq!(all.skipped, 0);
        let (web, _) = follow(&path, &flag()).unwrap();
        assert_eq!(messages(&web), REPLAY_LIMIT);
        assert_eq!(web.skipped, 2 * (REPLAY_LIMIT + 1) - REPLAY_LIMIT);
    }

    #[test]
    fn warm_only_appends_advance_log_boundaries_and_keep_full_lifetime_accounting() {
        let tmp = tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        let source = session.bytes();
        let mut tail = Tail::new(&path, source);
        for at_ms in 0..2 {
            session
                .append(Record::Warm(Warm {
                    at_ms,
                    source,
                    ..warm()
                }))
                .unwrap();
        }
        let end = session.bytes();
        assert!(end > source);
        let appended = tail.read().unwrap().unwrap();
        assert_eq!(appended.records.len(), 2);
        assert!(
            appended
                .records
                .iter()
                .all(|(_, record)| matches!(record, Record::Warm(_)))
        );
        assert_eq!(tail.bytes(), end);
        drop(session);
        for all in [false, true] {
            let (history, tail) = if all {
                follow_all(&path, &flag()).unwrap()
            } else {
                follow(&path, &flag()).unwrap()
            };
            assert_eq!(tail.bytes(), end);
            assert_eq!(history.warm_requests, 2);
            assert_eq!(history.warming.prompt, 40);
            assert_eq!(history.usage, lh_core::usage::UsageTotal::default());
            assert_eq!(history.tail.len(), 3);
            assert_eq!(history.turns, 0);
            assert!(!history.open);
        }
    }

    #[test]
    fn complete_end_ignores_only_the_unterminated_suffix_without_changing_the_log() {
        let tmp = tempdir();
        let path = tmp.path().join("session");
        assert_eq!(complete_end(&path).unwrap(), None);
        crate::file::create_dir(&path).unwrap();
        crate::file::create_file(&path.join(LOG), b"").unwrap();
        assert_eq!(complete_end(&path).unwrap(), Some(0));
        fs::write(path.join(LOG), b"unterminated header").unwrap();
        assert_eq!(complete_end(&path).unwrap(), Some(0));
        let path = tmp.path().join("valid");
        let session = start(&path);
        let end = session.bytes();
        drop(session);
        assert_eq!(complete_end(&path).unwrap(), Some(end));
        let mut bytes = fs::read(path.join(LOG)).unwrap();
        bytes.extend_from_slice(br#"{"type":"message","message":"#);
        fs::write(path.join(LOG), &bytes).unwrap();
        assert_eq!(complete_end(&path).unwrap(), Some(end));
        assert_eq!(fs::read(path.join(LOG)).unwrap(), bytes);
    }
    #[test]
    fn complete_end_bounds_the_torn_suffix_and_total_log_size() {
        let tmp = tempdir();
        let path = tmp.path().join("session");
        let session = start(&path);
        let end = session.bytes();
        drop(session);
        let log = fs::OpenOptions::new()
            .write(true)
            .open(path.join(LOG))
            .unwrap();
        log.set_len(end + RECORD_LIMIT as u64).unwrap();
        assert_eq!(complete_end(&path).unwrap(), Some(end));
        log.set_len(end + RECORD_LIMIT as u64 + 1).unwrap();
        assert_eq!(complete_end(&path).unwrap_err().name(), "RecordLimit");
        log.set_len(HISTORY_LIMIT as u64 + 1).unwrap();
        assert_eq!(complete_end(&path).unwrap_err().name(), "HistoryLimit");
    }
    #[test]
    fn removed_by_marks_a_session_and_its_children_and_deletes_nothing() {
        let tmp = tempdir();
        let path = tmp.path().join("abc");
        let mut session = start(&path);
        message(&mut session, Message::text(Role::User, "q".into()));
        drop(session);
        let child = path.join("agents").join("review");
        crate::file::create_dir(&child).unwrap();
        crate::file::create_file(&child.join(LOG), b"").unwrap();
        let mut child_session = start(&child);
        message(&mut child_session, Message::text(Role::User, "q".into()));
        drop(child_session);
        assert!(!is_removed(&path) && !is_removed(&child));
        removed_by(&path).unwrap();
        // The marker hides both, and both keep every file they had.
        assert!(is_removed(&path) && is_removed(&child));
        assert!(path.join(LOG).is_file() && child.join(LOG).is_file());
    }
    fn message(session: &mut Session, message: Message) {
        session.append(Record::Message { message }).unwrap();
    }
    fn settings(profile: &str) -> Record {
        Record::Settings(Settings {
            name: Some("parser".into()),
            profile: profile.into(),
            effort: None,
            environment: None,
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
        history(path, &flag())
    }
    fn load_error(path: &Path) -> Error {
        let (mut session, created) = Session::open(path).unwrap();
        assert!(!created);
        session.load(&flag()).err().unwrap()
    }

    #[test]
    fn exclusive_writer_and_readers_and_empty_directories() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        assert_eq!(Session::open(&path).err().unwrap().name(), "SessionBusy");
        // Readers take no lock: they read the whole lines a writer wrote.
        turn(&mut session, "one");
        session.log.write_all(b"{\"type\":\"mess").unwrap();
        assert_eq!(prompts(&read(&path).unwrap()), 1);
        assert_eq!(recorded(&path).unwrap().0, header());
        drop(session);
        let empty = tmp.path().join("empty");
        Directory::create(&empty).unwrap();
        assert_eq!(Session::open(&empty).err().unwrap().name(), "FileNotFound");
        assert!(!empty.join(LOG).exists());
        // A crash before the first line leaves an empty log: still new.
        let crashed = tmp.path().join("crashed");
        drop(Session::open(&crashed).unwrap());
        drop(start(&crashed));
        assert_eq!(prompts(&read(&crashed).unwrap()), 0);
        // A header the picker could not read is never written.
        let escaped = Header {
            environment: vec!["/bin/sh".to_owned(), "\u{1}".repeat(100_000)]
                .try_into()
                .unwrap(),
            ..header()
        };
        let (mut session, _) = Session::open(&tmp.path().join("escaped")).unwrap();
        let refused = session.start(escaped, frame());
        assert_eq!(refused.unwrap_err().name(), "JsonLimit");
    }

    #[test]
    fn followers_read_whole_lines_as_they_come() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let mut follow = Follow::new(&path, 0);
        assert!(follow.read().unwrap().unwrap().is_empty());
        // A session that began elsewhere is read whole, header and all.
        let mut session = start(&path);
        assert!(follow.read().unwrap().is_none());
        let (_, mut follow) = super::follow(&path, &flag()).unwrap();
        assert_eq!(follow.bytes(), session.bytes());
        turn(&mut session, "one");
        session.log.write_all(b"{\"type\":\"mess").unwrap();
        let records = follow.read().unwrap().unwrap();
        assert_eq!(records.records.len(), 2);
        assert!(follow.read().unwrap().unwrap().records.is_empty());
        // The cut line is dropped by the next write, as after a crash.
        drop(session);
        let (mut session, _) = Session::open(&path).unwrap();
        session.load(&flag()).unwrap();
        assert_eq!(follow.bytes(), session.bytes());
        turn(&mut session, "two");
        assert_eq!(follow.read().unwrap().unwrap().records.len(), 2);
        // A view's own write is not read again, unless others wrote first.
        let start = session.bytes();
        session.append(settings("one")).unwrap();
        follow.wrote(start..session.bytes());
        assert!(follow.read().unwrap().unwrap().records.is_empty());
        let start = session.bytes();
        turn(&mut session, "three");
        let own = session.bytes();
        session.append(settings("other")).unwrap();
        follow.wrote(own..session.bytes());
        assert_eq!(follow.read().unwrap().unwrap().records.len(), 3);
        assert_eq!(follow.bytes(), session.bytes());
        // A log that no longer goes on from what was read is read whole.
        session.log.set_len(start).unwrap();
        assert!(follow.read().unwrap().is_none());
    }

    #[test]
    fn a_follower_reads_a_vanished_log_whole_and_refuses_a_damaged_line() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        turn(&mut session, "one");
        drop(session);
        let (_, mut follow) = super::follow(&path, &flag()).unwrap();
        // Gone after bytes were read: the log changed, so it is read whole.
        fs::remove_dir_all(&path).unwrap();
        assert!(follow.read().unwrap().is_none());
        // A short tail still being written waits; one past the record limit
        // can never end, so it is an error.
        let mut session = start(&path);
        let (_, mut follow) = super::follow(&path, &flag()).unwrap();
        session.log.write_all(b"{\"type\":\"mess").unwrap();
        assert!(follow.read().unwrap().unwrap().records.is_empty());
        session.log.write_all(&vec![b'a'; RECORD_LIMIT]).unwrap();
        assert_eq!(follow.read().err().unwrap().name(), "RecordLimit");
    }

    #[test]
    fn a_forked_copy_of_the_log_does_not_keep_the_lock() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let session = start(&path);
        // A child forked before the session drops holds a copy of the
        // descriptor until it execs, and the lock is the descriptor's.
        let copy = session.log.try_clone().unwrap();
        drop(session);
        assert!(Session::open(&path).is_ok());
        drop(copy);
    }

    #[test]
    fn repeated_turns_preserve_prefix() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        turn(&mut session, "one");
        drop(session);
        let original = fs::read(path.join(LOG)).unwrap();
        let (mut session, created) = Session::open(&path).unwrap();
        assert!(!created);
        session.load(&flag()).unwrap();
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
    fn recorded_whitespace_responses_still_load_without_conversion() {
        for content in [" ", " \t\n"] {
            let tmp = lh_testkit::tempdir();
            let path = tmp.path().join("session");
            let (mut session, _) = Session::open(&path).unwrap();
            let mut frame = frame();
            frame.wire = Wire::OpenaiResponses;
            session.start(header(), frame.clone()).unwrap();
            text(&mut session, Role::User, "one");
            let mut assistant = Message::text(Role::Assistant, content.into());
            let mut replay = lh_core::conversation::Replay::new(
                Wire::OpenaiResponses,
                vec![json!({"type":"message","id":"m","role":"assistant",
                    "status":"completed","content":[{"type":"output_text","text":content}]})],
            );
            replay.endpoint = frame.endpoint;
            replay.model = frame.model;
            assistant.provider_state = Some(replay);
            // A response accepted before stricter fresh-reply checks.
            // Write the old record directly, without invoking today's writer.
            let record = Record::Message {
                message: assistant.clone(),
            };
            writeln!(session.log, "{}", serde_json::to_string(&record).unwrap()).unwrap();
            drop(session);
            let original = fs::read(path.join(LOG)).unwrap();
            let checked = crate::wire::check(&assistant);
            let (mut session, _) = Session::open(&path).unwrap();
            let loaded = session.load(&flag());
            assert_eq!(
                (
                    checked.err().map(|e| e.name()),
                    loaded.err().map(|e| e.name())
                ),
                (None, None),
            );
            assert_eq!(session.history.messages.last(), Some(&assistant));
            assert_eq!(fs::read(path.join(LOG)).unwrap(), original);
        }
    }

    #[test]
    fn failed_append_poisons_the_session() {
        let tmp = lh_testkit::tempdir();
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
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        text(&mut session, Role::User, "one");
        called(&mut session, "pending");
        drop(session);
        let intact = fs::read(path.join(LOG)).unwrap();
        let (mut session, _) = Session::open(&path).unwrap();
        session.load(&flag()).unwrap();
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
        session.load(&flag()).unwrap();
        assert_eq!(fs::read(path.join(LOG)).unwrap(), damaged);
        // The next write keeps the log as it was, then drops the cut line.
        session.append(settings("fixture")).unwrap();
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
        // A missing output file fails only what reads it, not the load.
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
        assert_eq!(read(&path).unwrap().tool_index, 1);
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
            let tmp = lh_testkit::tempdir();
            let path = tmp.path().join("session");
            let mut session = start(&path);
            text(&mut session, Role::User, "one");
            called(&mut session, "call");
            session.dir.file("tool-0.bin", Open::New).unwrap();
            assert_eq!(result(&mut session, "call", content.clone()), valid);
            drop(session);
            let (mut session, _) = Session::open(&path).unwrap();
            let loaded = session.load(&flag());
            assert_eq!(loaded.is_ok(), valid, "{content}");
            if valid {
                let expected = content.get("artifact").is_some() as usize;
                assert_eq!(session.history.tool_index, expected);
            }
        }
    }

    #[test]
    fn a_recorded_approval_cannot_override_a_deny() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        text(&mut session, Role::User, "one");
        called(&mut session, "call");
        let policy = json!({"type":"policy","tool_call_id":"call","command":"printf unsafe >> counter",
            "decision":"deny","approval":"allow_once"});
        assert!(!write(&mut session, policy));
        drop(session);
        assert_eq!(load_error(&path).name(), "InvalidApproval");
    }

    #[test]
    fn a_policy_says_which_rule_decided_in_bounded_text() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        text(&mut session, Role::User, "one");
        called(&mut session, "call");
        let policy = |why: Value, decision: Value| {
            json!({"type":"policy","tool_call_id":"call","command":"printf unsafe >> counter",
                "decision":decision,"why":why,"approval":null})
        };
        let long = "x".repeat(lh_core::record::WHY_LIMIT + 1);
        for (why, decision) in [
            ("", "deny"),
            (long.as_str(), "deny"),
            ("shell rule 1: deny", ""),
        ] {
            let decision = if decision.is_empty() {
                Value::Null
            } else {
                json!(decision)
            };
            let refused = policy(json!(why), decision);
            let taken = serde_json::from_value(refused).is_ok_and(|r| session.append(r).is_ok());
            assert!(!taken, "{why:?}");
        }
        assert!(write(
            &mut session,
            policy(json!("shell rule 1 \"printf.*\": deny"), json!("deny"))
        ));
    }

    #[test]
    fn an_mcp_policy_names_the_server_tool_and_arguments() {
        let mcp = json!({"server":"fake","tool":"echo","arguments":{"text":"hi"}});
        let command = json!("printf unsafe >> counter");
        let other = json!({"server":"fake","tool":"echo","arguments":{"text":"bye"}});
        for (key, value, valid) in [
            ("mcp", mcp.clone(), true),
            ("mcp", other, false),
            ("command", command, false),
        ] {
            let tmp = lh_testkit::tempdir();
            let path = tmp.path().join("session");
            let mut session = start(&path);
            text(&mut session, Role::User, "one");
            let mut assistant = Message::text(Role::Assistant, String::new());
            let mut call = Call::shell("call".into(), mcp.to_string());
            call.function.name = "mcp".into();
            assistant.tool_calls.push(call);
            message(&mut session, assistant);
            let mut policy = json!({"type":"policy","tool_call_id":"call",
                "decision":"ask","approval":"allow_once"});
            policy[key] = value;
            assert_eq!(write(&mut session, policy), valid);
            drop(session);
            let (mut session, _) = Session::open(&path).unwrap();
            let loaded = session.load(&flag());
            assert_eq!(
                loaded.err().map(|e| e.name()),
                (!valid).then_some("InvalidRecord")
            );
        }
    }

    #[test]
    fn a_name_is_the_newest_output_of_a_call_that_gave_it() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        text(&mut session, Role::User, "one");
        let mut assistant = Message::text(Role::Assistant, String::new());
        for (id, output) in [("c1", "a"), ("c2", "b"), ("c3", "a"), ("c4", "b")] {
            let arguments = json!({"command": "true", "output": output});
            (assistant.tool_calls).push(Call::shell(id.into(), arguments.to_string()));
        }
        message(&mut session, assistant);
        let made = |session: &mut Session, id, artifact: &str| {
            session.dir.file(artifact, Open::New).unwrap();
            let interrupted = json!({"status": "interrupted", "artifact": artifact});
            assert!(result(session, id, interrupted));
        };
        made(&mut session, "c1", "tool-0.bin");
        made(&mut session, "c2", "tool-1.bin");
        made(&mut session, "c3", "tool-2.bin");
        // A call that made no output takes the name away.
        assert!(result(&mut session, "c4", json!({"status": "interrupted"})));
        let names = |history: &History| {
            ["a", "b", "0", "2", "3", "02", "c"].map(|name| history.output(name))
        };
        let expected = [Some(2), None, Some(0), Some(2), None, None, None];
        assert_eq!(names(&session.history), expected);
        drop(session);
        assert_eq!(names(&read(&path).unwrap()), expected);
    }
    #[test]
    fn an_edit_that_drops_later_prompts_keeps_artifact_numbers() {
        let tmp = lh_testkit::tempdir();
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
            edit(path, &seen, entries, &flag()).unwrap().0
        };
        let mut session = start(&path);
        turn(&mut session, "one");
        text(&mut session, Role::User, "two");
        interrupted(&mut session, "tool-0.bin");
        drop(session);
        let history = keep(&path, 3);
        assert_eq!((history.messages.len(), history.tool_index), (3, 1));
        let (mut session, _) = Session::open(&path).unwrap();
        session.load(&flag()).unwrap();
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
        let tmp = lh_testkit::tempdir();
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
        let seen = history(&path, &flag()).unwrap().messages;
        let new = |message: Message| Entry::New(Box::new(message));
        let user = |text: &str| new(Message::text(Role::User, text.into()));
        let edited = |status: &str, artifact: &str| {
            let message = json!({"role":"tool","tool_call_id":"call","content":"y",
                "result":{"status":status,"artifact":artifact}});
            new(serde_json::from_value(message).unwrap())
        };
        let edit_error =
            |entries: Vec<Entry>| edit(&path, &seen, entries, &flag()).err().unwrap().name();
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
            edit(&path, &seen[..2], call(keep(5)), &flag())
                .err()
                .unwrap()
                .name(),
            "SessionChanged"
        );
        let history = edit(&path, &seen, call(edited("edited", "tool-0.bin")), &flag())
            .unwrap()
            .0;
        assert_eq!(history.messages[5].content.as_deref(), Some("y"));
        // The record replays; later turns and rewinds count the new prompts.
        let seen = history.messages;
        edit(
            &path,
            &seen,
            vec![keep(0), user("zero"), keep(1), keep(2), keep(3)],
            &flag(),
        )
        .unwrap();
        let history = super::history(&path, &flag()).unwrap();
        let users: Vec<_> = (history.messages.iter())
            .filter(|m| m.role == Role::User)
            .map(|m| m.content.as_deref().unwrap())
            .collect();
        assert_eq!((users, history.tool_index), (vec!["zero", "one", "two"], 1));
        // A prompt holds text, files, or both.
        let seen = super::history(&path, &flag()).unwrap().messages;
        let mut only = Message::text(Role::User, String::new());
        let prompt = |message: &Message| vec![keep(0), new(message.clone())];
        let refused = edit(&path, &seen, prompt(&only), &flag());
        assert_eq!(refused.err().unwrap().name(), "InvalidRecord");
        only.files = vec![crate::media::Media {
            kind: crate::media::Kind::Png,
            bytes: 10,
            width: 1,
            height: 1,
            sha256: "a".repeat(64),
            name: None,
        }];
        edit(&path, &seen, prompt(&only), &flag()).unwrap();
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
            json!({"type":"message","message":{"role":"assistant","content":"x","provider_state":{"output":[{"type":"reasoning.text","text":"t","signature":"s"}],"endpoint":"","wire":"chat_completions","model":"fixture"}}}),
            json!({"type":"message","message":{"role":"assistant","content":"x","provider_state":{"output":[{"type":"reasoning.text","text":"t","signature":"s"}],"endpoint":"http://127.0.0.1:1/model","wire":"chat_completions","model":""}}}),
            json!({"type":"message","message":{"role":"user","content":"x","result":{"status":"skipped","reason":"not_run"}}}),
            json!({"type":"policy","tool_call_id":"x","command":"c","decision":null,"approval":null}),
            json!({"type":"policy","tool_call_id":"x","command":"c","decision":null,"approval":null,"not_executed":"not_run"}),
            json!({"type":"edit","messages":[]}),
            json!({"type":"edit","messages":[1]}),
            json!({"type":"rewind","turns":0}),
            json!({"type":"final","outcome":"completed"}),
            json!({"type":"settings","name":null,"cwd":"/","profile":"fixture","effort":null}),
            json!({"type":"settings","name":"","profile":"fixture","effort":null}),
            json!({"type":"started","turn":2,"at_ms":0}),
            json!({"type":"frame","endpoint":"http://127.0.0.1:1/model","wire":"chat_completions",
                "model":"","effort":null,"max_tokens":null,"instructions":"x",
                "tools":[],"extra_body":null,"cache_ttl":null}),
            json!({"type":"frame","endpoint":"","wire":"chat_completions",
                "model":"fixture","effort":null,"max_tokens":null,"instructions":"x",
                "tools":[],"extra_body":null,"cache_ttl":null}),
            json!({"type":"attempt","attempt":1,"http_status":200,"error":null,"bytes":0,"ms":0,
                "retry_ms":null,"output_ms":null,"answer_ms":null,"usage":null,"timings":null,
                "body_sha256":"0000000000000000"}),
            json!({"type":"done","outcome":"completed","error":null,"ms":0}),
            session_header.clone(),
        ] {
            let tmp = lh_testkit::tempdir();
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
        let tmp = lh_testkit::tempdir();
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
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        drop(start(&path));
        let mut old = serde_json::to_value(header()).unwrap();
        old["type"] = "session".into();
        for version in [1, 8, 9, 11, 12] {
            old["version"] = version.into();
            fs::write(path.join(LOG), format!("{old}\n")).unwrap();
            let error = load_error(&path);
            assert_eq!(error.name(), "UnsupportedVersion");
            let found = Fact::Detail("found", version.to_string());
            let expected = Fact::Detail("expected", VERSION.to_string());
            assert_eq!(error.facts(), [found, expected]);
        }
    }

    /// Every file under `path`, with its bytes.
    fn tree(path: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files = Vec::new();
        for entry in fs::read_dir(path).unwrap().flatten() {
            let entry = entry.path();
            match entry.is_dir() {
                true => files.extend(tree(&entry)),
                false => files.push((entry.clone(), fs::read(&entry).unwrap())),
            }
        }
        files.sort();
        files
    }
    /// A live file whose turn never closed it.
    fn dead(path: &Path) -> String {
        let live = Live::create(&Directory::open(path).unwrap(), "c3", 9).unwrap();
        live.name().to_owned()
    }

    #[test]
    fn a_log_this_build_does_not_read_changes_no_byte_file_or_marker() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        drop(start(&path));
        Directory::create(&path.join("agents")).unwrap();
        let child = path.join("agents/w");
        drop(start(&child));
        dead(&child);
        let mut old = serde_json::to_value(header()).unwrap();
        old["type"] = "session".into();
        for version in [12, VERSION + 1] {
            old["version"] = version.into();
            fs::write(child.join(LOG), format!("{old}\n")).unwrap();
            let before = tree(&child);
            assert_eq!(load_error(&child).name(), "UnsupportedVersion");
            let mut existing = Session::existing(&child).unwrap();
            assert_eq!(
                existing.load(&flag()).unwrap_err().name(),
                "UnsupportedVersion"
            );
            drop(existing);
            checked(&child);
            assert_eq!(removed_by(&child).unwrap_err().name(), "UnsupportedVersion");
            assert_eq!(tree(&child), before, "version {version}");
        }
        // Removing the parent this build reads leaves that child as it is.
        let before = tree(&child);
        removed_by(&path).unwrap();
        assert!(path.join(REMOVED).exists());
        assert_eq!(tree(&child), before);
    }

    #[test]
    fn loading_an_existing_session_sweeps_the_live_files_of_dead_turns() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        drop(start(&path));
        let name = dead(&path);
        let mut session = Session::existing(&path).unwrap();
        assert!(path.join(&name).exists(), "opening alone tidies nothing");
        session.load(&flag()).unwrap();
        assert!(!path.join(&name).exists());
    }

    #[test]
    fn a_recorded_launcher_is_bounded_and_never_empty() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        turn(&mut session, "one");
        let settings = |environment: Value| {
            json!({"type":"settings","name":null,"profile":"fixture","effort":null,
                "environment":environment})
        };
        for invalid in [
            json!([]),
            json!([""]),
            json!(["bad\0program"]),
            json!(["/bin/sh", "a\0b"]),
            json!("/bin/sh"),
            json!(["/bin/sh", "a".repeat(crate::executor::LAUNCHER_LIMIT)]),
        ] {
            assert!(!write(&mut session, settings(invalid.clone())), "{invalid}");
        }
        // No launcher at all is no override: the header's stays in effect.
        assert!(write(&mut session, settings(json!(null))));
        // The bound is the whole argv: just under it fits.
        let mut fits = "/bin/sh".to_owned();
        fits.push_str(&"a".repeat(crate::executor::LAUNCHER_LIMIT - "/bin/sh".len()));
        assert!(write(&mut session, settings(json!([fits]))));
        assert!(write(&mut session, settings(json!(["/bin/sh", "-c"]))));
    }

    #[test]
    fn the_saved_launcher_is_required_and_has_unambiguous_program_paths() {
        let mut value = serde_json::to_value(header()).unwrap();
        value["type"] = "session".into();
        value["version"] = VERSION.into();
        for environment in [json!(["ssh", "-T", "box"]), json!(["/bin/sh", "-c"])] {
            value["environment"] = environment.clone();
            let parsed = parse_header(&serde_json::to_vec(&value).unwrap()).unwrap();
            assert_eq!(
                serde_json::to_value(parsed.environment).unwrap(),
                environment
            );
        }
        for invalid in [
            json!([]),
            json!([""]),
            json!(["./shell"]),
            json!(["bin/sh"]),
            json!(["/bin/../bin/sh"]),
            json!(["/bin/./sh"]),
            json!(["/bin/sh", "bad\0arg"]),
            json!(["bad\0program"]),
            json!(null),
            json!("sh"),
            json!({"program":"sh","args":[]}),
        ] {
            value["environment"] = invalid.clone();
            assert!(
                parse_header(&serde_json::to_vec(&value).unwrap()).is_err(),
                "{invalid}"
            );
        }
        // No record names a directory: a header that still has one is unknown.
        value["environment"] = json!(["/bin/sh", "-c"]);
        value["cwd"] = json!("/srv/project");
        assert!(parse_header(&serde_json::to_vec(&value).unwrap()).is_err());
        value.as_object_mut().unwrap().remove("cwd");
        value.as_object_mut().unwrap().remove("environment");
        assert!(parse_header(&serde_json::to_vec(&value).unwrap()).is_err());

        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let tmp = lh_testkit::tempdir();
        let (mut session, _) = Session::open(&tmp.path().join("invalid")).unwrap();
        let mut invalid = header();
        invalid.environment.program = OsString::from_vec(b"/bad/\xff".to_vec()).into();
        let error = session.start(invalid, frame()).unwrap_err();
        assert_eq!(error.name(), "InvalidArgv");
        assert_eq!(error.facts(), [Fact::Field("environment")]);
        assert_eq!(session.log.metadata().unwrap().len(), 0);
        assert!(session.history.header().is_none());
    }

    #[test]
    fn the_saved_launcher_counts_toward_the_header_byte_limit() {
        let mut saved = header();
        saved.environment.args = vec![String::new()];
        let mut value = serde_json::to_value(&saved).unwrap();
        value["type"] = "session".into();
        value["version"] = VERSION.into();
        let overhead = serde_json::to_vec(&value).unwrap().len() + 1;
        let tmp = lh_testkit::tempdir();
        for bytes in [HEADER_LIMIT - 1, HEADER_LIMIT, HEADER_LIMIT + 1] {
            let mut saved = saved.clone();
            saved.environment.args[0] = "a".repeat(bytes - overhead);
            let (mut session, _) = Session::open(&tmp.path().join(bytes.to_string())).unwrap();
            let result = session.start(saved.clone(), frame());
            if bytes <= HEADER_LIMIT {
                result.unwrap();
                assert_eq!(session.history.header(), Some(&saved));
                assert_eq!(recorded(session.dir.path()).unwrap().0, saved);
            } else {
                assert_eq!(result.unwrap_err().name(), "JsonLimit");
                assert_eq!(session.log.metadata().unwrap().len(), 0);
            }
        }
    }

    #[test]
    fn a_frame_comes_first_and_the_newest_one_makes_the_system_message() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        let lines: Vec<Vec<u8>> = (fs::read(path.join(LOG)).unwrap())
            .split_inclusive(|&b| b == b'\n')
            .map(<[u8]>::to_vec)
            .collect();
        assert_eq!(lines.len(), 2);
        // The same frame is not written again; another replaces message 0.
        assert!(!session.frame(frame()).unwrap());
        turn(&mut session, "one");
        let changed = Frame {
            model: "other".into(),
            instructions: "new\n".into(),
            ..frame()
        };
        assert!(session.frame(changed.clone()).unwrap());
        drop(session);
        let history = read(&path).unwrap();
        assert_eq!(history.frame, Some(changed));
        assert_eq!(history.messages[0].content.as_deref(), Some("new"));
        assert_eq!(prompts(&history), 1);
        // Any record before the first frame is refused.
        let settings = serde_json::to_vec(&settings("fixture")).unwrap();
        fs::write(path.join(LOG), [&lines[0][..], &settings, b"\n"].concat()).unwrap();
        assert_eq!(load_error(&path).name(), "InvalidRecord");
    }

    #[test]
    fn scanning_appending_and_history_are_bounded_and_cancellable() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        turn(&mut session, &"x".repeat(2048));
        drop(session);
        let original = fs::read(path.join(LOG)).unwrap();
        let (mut session, _) = Session::open(&path).unwrap();
        assert_eq!(
            session.load(&AtomicBool::new(true)).err().unwrap().name(),
            "Cancelled"
        );
        assert_eq!(fs::read(path.join(LOG)).unwrap(), original);
        session.bytes = HISTORY_LIMIT;
        let full = session.append(keep_system()).unwrap_err();
        assert_eq!(full.name(), "HistoryLimit");
        assert!(
            full.report(false).contains(":new"),
            "says what to do: {full}"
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
    fn ordinary_appends_cannot_spend_warm_and_done_bytes_or_slots() {
        let tmp = tempdir();
        for (bytes_limited, count_limited) in [(true, false), (false, true), (true, true)] {
            let mut session = start(&tmp.path().join(format!("{bytes_limited}-{count_limited}")));
            session.append(Record::Started { at_ms: 1 }).unwrap();
            let ordinary_bytes = serde_json::to_vec(&settings("fixture")).unwrap().len() + 1;
            // Synthetic counters reach both limits without creating a giant log.
            if bytes_limited {
                session.bytes = HISTORY_LIMIT - 2 * WARM_RECORD_LIMIT - ordinary_bytes;
            }
            if count_limited {
                session.records = RECORD_COUNT_LIMIT - 3;
            }
            assert!(session.reserve_warming());
            session.append(settings("fixture")).unwrap();
            assert!(session.reserve_warming(), "reserving twice is idempotent");
            let before = (session.bytes, session.records);
            let disk_bytes = session.log.metadata().unwrap().len();
            assert_eq!(
                session.append(settings("other")).unwrap_err().name(),
                "HistoryLimit"
            );
            assert_eq!((session.bytes, session.records), before);
            assert_eq!(session.log.metadata().unwrap().len(), disk_bytes);
            assert_eq!((session.warm_reserved, session.done_reserved), (true, true));

            session.append(Record::Warm(warm())).unwrap();
            assert_eq!(
                (session.warm_reserved, session.done_reserved),
                (false, true)
            );
            assert!(!session.reserve_warming(), "the last Done stays reserved");
            assert_eq!(
                (session.warm_reserved, session.done_reserved),
                (false, true)
            );
            if count_limited {
                assert_eq!(
                    session.append(settings("other")).unwrap_err().name(),
                    "HistoryLimit"
                );
            }
            session
                .append(Record::done(&Ok(Outcome::Completed), 0))
                .unwrap();
            assert_eq!(
                (session.warm_reserved, session.done_reserved),
                (false, false)
            );
            assert_eq!(session.records, before.1 + 2);
            assert!(session.bytes <= HISTORY_LIMIT);
            assert!(session.records <= RECORD_COUNT_LIMIT);
            assert_eq!(session.history.warm_requests, 1);
            assert!(!session.history.open);
        }
    }

    #[test]
    fn refusing_a_warming_reservation_changes_nothing() {
        let tmp = tempdir();
        let mut session = start(&tmp.path().join("session"));
        for (warm_reserved, done_reserved) in [(false, false), (false, true)] {
            for (bytes, records, failed) in [
                (HISTORY_LIMIT - 2 * WARM_RECORD_LIMIT + 1, 0, false),
                (0, RECORD_COUNT_LIMIT - 1, false),
                (HISTORY_LIMIT, RECORD_COUNT_LIMIT, false),
                (HISTORY_LIMIT + 1, RECORD_COUNT_LIMIT + 1, false),
                (usize::MAX, usize::MAX, false),
                (0, 0, true),
            ] {
                session.bytes = bytes;
                session.records = records;
                session.failed = failed;
                session.warm_reserved = warm_reserved;
                session.done_reserved = done_reserved;
                assert!(!session.reserve_warming());
                assert_eq!(
                    (session.bytes, session.records, session.failed),
                    (bytes, records, failed)
                );
                assert_eq!(
                    (session.warm_reserved, session.done_reserved),
                    (warm_reserved, done_reserved)
                );
            }
        }
    }

    #[test]
    fn reservation_arithmetic_never_underflows() {
        let tmp = tempdir();
        let mut session = start(&tmp.path().join("session"));
        session.append(Record::Started { at_ms: 1 }).unwrap();
        assert!(session.reserve_warming());
        for (bytes, records) in [
            (HISTORY_LIMIT - WARM_RECORD_LIMIT, RECORD_COUNT_LIMIT - 1),
            (HISTORY_LIMIT, 0),
            (0, RECORD_COUNT_LIMIT),
            (HISTORY_LIMIT + 1, 0),
            (0, RECORD_COUNT_LIMIT + 1),
            (usize::MAX, usize::MAX),
        ] {
            session.bytes = bytes;
            session.records = records;
            for record in [
                settings("fixture"),
                Record::Warm(warm()),
                Record::done(&Ok(Outcome::Completed), 0),
            ] {
                assert_eq!(session.append(record).unwrap_err().name(), "HistoryLimit");
                assert_eq!((session.bytes, session.records), (bytes, records));
                assert_eq!((session.warm_reserved, session.done_reserved), (true, true));
                assert!(!session.failed);
                assert!(session.history.open);
                assert_eq!(session.history.warm_requests, 0);
            }
        }
    }

    #[test]
    fn warming_reservations_refresh_after_warm_appends_and_reloads() {
        let tmp = tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        session.append(Record::Started { at_ms: 1 }).unwrap();
        assert_eq!(
            (session.warm_reserved, session.done_reserved),
            (false, false)
        );
        for _ in 0..2 {
            assert!(session.reserve_warming());
            session.append(settings("fixture")).unwrap();
            session.load(&flag()).unwrap();
            assert_eq!((session.warm_reserved, session.done_reserved), (true, true));
            assert!(session.reserve_warming());
            session.append(Record::Warm(warm())).unwrap();
            assert_eq!(
                (session.warm_reserved, session.done_reserved),
                (false, true)
            );
        }
        assert!(session.reserve_warming());
        session
            .append(Record::done(&Ok(Outcome::Completed), 0))
            .unwrap();
        assert_eq!(
            (session.warm_reserved, session.done_reserved),
            (true, false)
        );
        session.append(Record::Warm(warm())).unwrap();
        assert_eq!(
            (session.warm_reserved, session.done_reserved),
            (false, true)
        );
        assert!(!session.history.open);
        drop(session);
        let mut session = Session::existing(&path).unwrap();
        session.load(&flag()).unwrap();
        assert_eq!(
            (session.warm_reserved, session.done_reserved),
            (false, false)
        );
        assert!(session.reserve_warming());
        session.append(Record::Warm(warm())).unwrap();
        assert_eq!(session.history.warm_requests, 4);
        assert!(!session.history.open, "an idle refresh never opens a turn");
    }

    #[test]
    fn maximum_failure_metadata_fits_the_warm_and_done_reservations() {
        let tmp = tempdir();
        let mut session = start(&tmp.path().join("session"));
        session.append(Record::Started { at_ms: 1 }).unwrap();
        session.bytes = HISTORY_LIMIT - 2 * WARM_RECORD_LIMIT;
        session.records = RECORD_COUNT_LIMIT - 2;
        assert!(session.reserve_warming());
        let mut warm = warm();
        warm.exchange.error = Some("E".repeat(64));
        warm.exchange.detail = Some("\u{1}".repeat(4096));
        warm.exchange.at = Some("\u{1}".repeat(256));
        assert!(warm.valid());
        let done = Record::Done {
            outcome: None,
            error: warm.exchange.error.clone(),
            detail: warm.exchange.detail.clone(),
            at: warm.exchange.at.clone(),
            ms: u64::MAX,
            at_ms: Some(u64::MAX),
        };
        for record in [Record::Warm(warm), done] {
            let before = session.bytes;
            session.append(record).unwrap();
            assert!(session.bytes - before <= WARM_RECORD_LIMIT);
        }
        assert_eq!(
            (session.warm_reserved, session.done_reserved),
            (false, false)
        );
        assert_eq!(session.records, RECORD_COUNT_LIMIT);
        assert!(session.bytes <= HISTORY_LIMIT);
        assert!(!session.history.open);
    }

    #[test]
    fn failed_warm_and_done_appends_restore_their_reservations() {
        let tmp = tempdir();
        for warmed in [false, true] {
            let mut session = start(&tmp.path().join(warmed.to_string()));
            session.append(Record::Started { at_ms: 1 }).unwrap();
            assert!(session.reserve_warming());
            if warmed {
                session.append(Record::Warm(warm())).unwrap();
            }
            let mut oversized_warm = warm();
            oversized_warm.exchange.detail = Some("x".repeat(WARM_RECORD_LIMIT));
            let mut invalid_warm = warm();
            invalid_warm.exchange.attempt = 0;
            let oversized_done = Record::Done {
                outcome: None,
                error: Some("Broken".into()),
                detail: Some("x".repeat(WARM_RECORD_LIMIT)),
                at: None,
                ms: 0,
                at_ms: None,
            };
            let invalid_done = Record::Done {
                outcome: None,
                error: None,
                detail: None,
                at: None,
                ms: 0,
                at_ms: None,
            };
            let before = (session.bytes, session.records);
            let disk_bytes = session.log.metadata().unwrap().len();
            let warming = session.history.warming.clone();
            let warm_requests = session.history.warm_requests;
            for (record, error) in [
                (Record::Warm(oversized_warm), "JsonLimit"),
                (Record::Warm(invalid_warm), "InvalidRecord"),
                (oversized_done, "JsonLimit"),
                (invalid_done, "InvalidRecord"),
            ] {
                assert_eq!(session.append(record).unwrap_err().name(), error);
                assert_eq!(
                    (session.warm_reserved, session.done_reserved),
                    (!warmed, true)
                );
                assert_eq!((session.bytes, session.records), before);
                assert_eq!(session.log.metadata().unwrap().len(), disk_bytes);
                assert_eq!(session.history.warming, warming);
                assert_eq!(session.history.warm_requests, warm_requests);
                assert!(session.history.open);
                assert!(!session.failed);
            }
        }
    }

    #[test]
    fn ordinary_sessions_keep_their_record_and_completion_capacity() {
        let tmp = tempdir();
        let mut session = start(&tmp.path().join("session"));
        session.append(Record::Started { at_ms: 1 }).unwrap();
        text(&mut session, Role::User, "question");
        session
            .append(Record::Message {
                message: Message::text(Role::Assistant, "x".repeat(WARM_RECORD_LIMIT + 1)),
            })
            .unwrap();
        let done = Record::done(&Ok(Outcome::Completed), 0);
        session.bytes = HISTORY_LIMIT - serde_json::to_vec(&done).unwrap().len() - 1;
        session.records = RECORD_COUNT_LIMIT - 1;
        session.append(done).unwrap();
        assert_eq!(session.bytes, HISTORY_LIMIT);
        assert_eq!(session.records, RECORD_COUNT_LIMIT);
        assert_eq!(
            (session.warm_reserved, session.done_reserved),
            (false, false)
        );
        assert!(!session.history.open);
    }

    #[test]
    fn turns_are_counted_and_their_attempts_and_end_belong_to_one() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        let Record::Settings(fixture) = settings("fixture") else {
            unreachable!()
        };
        session.append(Record::Settings(fixture.clone())).unwrap();
        let started = || Record::Started { at_ms: 1 };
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
        let usage = lh_core::usage::Usage {
            prompt_tokens: 10,
            completion_tokens: 21,
            cached_tokens: None,
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
            reasoning_tokens: None,
            cost_usd: Some(0.5),
        };
        let done = |result: Result<Outcome>| Record::done(&result, 5);
        let completed = || done(Ok(Outcome::Completed));
        // Only a turn takes attempts and an end.
        assert!(session.append(attempt(None, Some(usage))).is_err());
        assert!(session.append(completed()).is_err());
        session.append(started()).unwrap();
        // A failed attempt keeps the usage that arrived before it failed.
        session
            .append(attempt(Some("Cancelled"), Some(usage)))
            .unwrap();
        session.append(attempt(None, Some(usage))).unwrap();
        session.append(completed()).unwrap();
        assert!(session.append(completed()).is_err());
        // A crash may leave a turn without an end; the next goes on.
        session.append(started()).unwrap();
        session.append(attempt(Some("Broken"), None)).unwrap();
        drop(session);
        let (mut session, _) = Session::open(&path).unwrap();
        session.load(&flag()).unwrap();
        let history = &session.history;
        assert_eq!((history.turns, history.open), (2, true));
        assert_eq!(history.settings.as_ref(), Some(&fixture));
        // The usage folds as it did live: tokens, cost, and the speed.
        let usage = &history.usage;
        assert_eq!((usage.prompt, usage.completion), (20, 42));
        assert!(
            !usage.complete,
            "a failure after output leaves counts unknown"
        );
        assert_eq!(usage.decode.tokens, 40);
        session.append(started()).unwrap();
        session.append(done(Err(Error::new("Cancelled")))).unwrap();
        assert!(!session.history.open);
    }

    #[test]
    fn trace_metadata_is_strict_bounded_and_does_not_change_the_conversation() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        let trace: Trace = serde_json::from_value(json!({
            "build":{"version":"fixture","revision":null,"dirty":null},
            "cost":{"input_usd_per_million":1.0,"output_usd_per_million":2.0,
                "above":{"tokens":1,"input_usd_per_million":3.0,"output_usd_per_million":4.0}},
            "retry_max":2,"idle_timeout_s":60,"command_timeout_s":30,
            "command_output_bytes":1024,"max_running_agents":16,
            "compact_threshold":100000,"origin":null
        }))
        .unwrap();
        let record = || Record::Trace(trace.clone());
        assert!(
            session.append(record()).is_err(),
            "metadata needs an open turn"
        );
        session.append(Record::Started { at_ms: 1 }).unwrap();
        let messages = serde_json::to_vec(&session.history.messages).unwrap();
        let frame = session.history.frame.clone();
        let bytes = session.bytes();
        let source = fs::read(path.join(LOG)).unwrap();
        let mut invalid = trace.clone();
        invalid.retry_max.0 = 17;
        assert!(session.append(Record::Trace(invalid)).is_err());
        assert_eq!(session.bytes(), bytes, "invalid metadata changes nothing");
        let mut invalid = trace.clone();
        let above = invalid.cost.as_mut().unwrap().above.as_mut().unwrap();
        above.tokens = lh_core::json::Int(0);
        assert!(session.append(Record::Trace(invalid)).is_err());
        assert_eq!(session.bytes(), bytes, "invalid tier changes nothing");
        assert_eq!(fs::read(path.join(LOG)).unwrap(), source);
        session.append(record()).unwrap();
        assert!(
            session.bytes() - bytes < 4096,
            "bounded incremental bytes per traced turn"
        );
        let after = session.bytes();
        assert!(
            session.append(record()).is_err(),
            "only one provenance record per turn"
        );
        let mut invalid = trace.clone();
        invalid.retry_max.0 = 17;
        assert!(session.append(Record::Trace(invalid)).is_err());
        assert_eq!(session.bytes(), after, "invalid metadata changes nothing");
        assert_eq!(
            serde_json::to_vec(&session.history.messages).unwrap(),
            messages
        );
        assert_eq!(session.history.frame, frame);
        assert_eq!(session.history.usage.prompt, 0);
        session
            .append(Record::done(&Ok(Outcome::Completed), 0))
            .unwrap();
        session.append(Record::Started { at_ms: 2 }).unwrap();
        session.append(record()).unwrap();
        drop(session);
        let history = read(&path).unwrap();
        assert_eq!(history.turns, 2);
        assert_eq!(history.frame, frame);
        assert_eq!(serde_json::to_vec(&history.messages).unwrap(), messages);
        assert!(history.open, "a traced turn can remain open after a crash");
        let (mut session, _) = Session::open(&path).unwrap();
        session.load(&flag()).unwrap();
        let before = fs::read(path.join(LOG)).unwrap();
        assert!(
            session.append(record()).is_err(),
            "replay remembers the trace"
        );
        assert_eq!(fs::read(path.join(LOG)).unwrap(), before);
        // A resumed invocation starts a new turn even after an open crashed one.
        session.append(Record::Started { at_ms: 3 }).unwrap();
        session.append(record()).unwrap();
        drop(session);
        let history = read(&path).unwrap();
        assert_eq!((history.turns, history.open), (3, true));
        assert_eq!(history.frame, frame);
        assert_eq!(serde_json::to_vec(&history.messages).unwrap(), messages);
        let original = serde_json::to_value(trace).unwrap();
        for (field, value) in [
            ("retry_max", json!(17)),
            ("max_running_agents", json!(0)),
            ("idle_timeout_s", json!(601)),
            ("compact_threshold", json!(0)),
            ("command_output_bytes", json!(1023)),
            ("unexpected", json!("synthetic-secret")),
        ] {
            let mut corrupt = original.clone();
            corrupt[field] = value;
            assert!(serde_json::from_value::<Trace>(corrupt).is_err(), "{field}");
        }
    }

    #[test]
    fn a_child_keeps_the_profile_it_began_with() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let mut session = start(&path);
        let child = |name: &str, profile: &str| Record::Child {
            name: name.into(),
            profile: profile.into(),
        };
        session.append(child("w", "worker")).unwrap();
        session.append(child("w", "worker")).unwrap();
        assert!(session.append(child("w", "other")).is_err());
        assert!(session.append(child("../w", "worker")).is_err());
        drop(session);
        let (mut session, _) = Session::open(&path).unwrap();
        session.load(&flag()).unwrap();
        let expected = history::Child {
            profile: "worker".into(),
            sent: 2,
        };
        assert_eq!(session.history.children["w"], expected);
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
    fn empty_logs_start_over_and_interrupted_headers_are_not_continuable() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let (session, _) = Session::open(&path).unwrap();
        drop(session);
        // Readers see no session yet; the next writer starts one.
        assert_eq!(read(&path).err().unwrap().name(), "InvalidSession");
        assert!(Session::open(&path).unwrap().1);
        fs::write(path.join(LOG), b"{\"type\":\"session\"").unwrap();
        assert_eq!(load_error(&path).name(), "IncompleteRecord");
        assert_eq!(fs::read(path.join(LOG)).unwrap(), b"{\"type\":\"session\"");
    }

    #[test]
    fn reopening_never_follows_links_or_relaxes_permissions() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let tmp = lh_testkit::tempdir();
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
        let tmp = lh_testkit::tempdir();
        for (name, prompt, modified) in [("older", "one", 100), ("newer", "two", 200)] {
            let path = tmp.path().join(name);
            let mut session = start(&path);
            turn(&mut session, prompt);
            if name == "newer" {
                session.append(settings("elsewhere")).unwrap();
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
        let (_, settings) = recorded(&tmp.path().join("newer")).unwrap();
        assert_eq!(settings.unwrap().profile, "elsewhere");

        let listed = inventory(tmp.path(), 1).unwrap();
        assert_eq!(listed.entries.len(), 1);
        assert_eq!(listed.entries[0].id, "newer");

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
            recorded(&not_a_session).err().unwrap().name(),
            "InvalidSession"
        );
        let listed = inventory(tmp.path(), 8).unwrap();
        assert_eq!(listed.unavailable, 2);
    }

    /// What a log loads to: its messages, pending calls, output count and
    /// names, turns, settings, and token counts.
    type Snapshot = (
        Vec<Message>,
        Vec<String>,
        (usize, Vec<(String, usize)>),
        (u64, bool),
        Option<Settings>,
        (u64, u64, bool),
    );
    fn snapshot(history: &History) -> Snapshot {
        let pending = history.transcript.pending().iter().cloned().collect();
        let usage = &history.usage;
        let mut outputs: Vec<_> = (history.outputs.iter())
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        outputs.sort();
        (
            history.messages.clone(),
            pending,
            (history.tool_index, outputs),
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
            let skip = crate::policy::skip_reason(p.decision, p.approval);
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
        let turn = [
            "started", "attempt", "attempt", "trace", "trace", "done", "settings", "frame",
        ];
        let kind = match (pending, &skip) {
            _ if rng.chance(25) => *rng.pick(&turn),
            (Some(_), Some(_)) => *rng.pick(&["result", "result", "result", "policy", "user"]),
            (Some(_), None) => *rng.pick(&["policy", "policy", "policy", "result", "edit"]),
            (None, _) => *rng.pick(&["user", "answer", "calls", "calls", "edit", "result"]),
        };
        let settings = |rng: &mut Rng| {
            let name = rng.pick(&[json!(null), json!("parser"), json!("")]).clone();
            json!({"name": name, "profile": "fixture", "effort": null})
        };
        match kind {
            "user" => message(json!({"role": "user", "content": rng.pick(&["ask", "é", ""])})),
            "answer" => message(json!({"role": "assistant", "content": "answer"})),
            "settings" => {
                let mut record = settings(rng);
                record["type"] = json!("settings");
                record
            }
            "started" => json!({"type": "started", "at_ms": 1}),
            "frame" => {
                let model = rng.pick(&["fixture", "other", ""]);
                json!({"type": "frame", "model": model, "effort": null, "max_tokens": null,
                    "instructions": rng.pick(&["new\n", "fixture instructions\n"]),
                    "tools": [{"name": "shell"}], "extra_body": null, "cache_ttl": null})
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
            "trace" => {
                let mut record = json!({
                    "type":"trace",
                    "build":{"version":"fixture","revision":null,"dirty":null},
                    "cost":null,"retry_max":2,"idle_timeout_s":60,"command_timeout_s":30,
                    "command_output_bytes":1024,"max_running_agents":16,
                    "compact_threshold":100000,"origin":null
                });
                if rng.chance(50) {
                    record["origin"] = json!({
                        "turn":history.turns.max(1),"tool_call_id":"call",
                        "parent_bytes":session.bytes()
                    });
                }
                if rng.chance(30) {
                    let invalid = [
                        ("retry_max", json!(17)),
                        ("build", json!({"version":"","revision":null,"dirty":null})),
                        (
                            "cost",
                            json!({"input_usd_per_million":-1.0,"output_usd_per_million":0.0}),
                        ),
                        (
                            "origin",
                            json!({"turn":1,"tool_call_id":"call","parent_bytes":0}),
                        ),
                        ("unexpected", json!(true)),
                    ];
                    let (field, value) = rng.pick(&invalid);
                    record[*field] = value.clone();
                }
                record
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
                    let mut arguments = json!({"command": rng.pick(&["printf a", "true"])});
                    // Sometimes the output gets a name, or one that is not.
                    if rng.chance(50) {
                        arguments["output"] = json!(rng.pick(&["a", "b", "7", "a b"]));
                    }
                    (assistant.tool_calls).push(Call::shell(id, arguments.to_string()));
                }
                message(serde_json::to_value(assistant).unwrap())
            }
            "policy" => {
                let decision = [json!(null), json!("allow"), json!("deny")];
                let approval = [json!(null), json!(null), json!("allow_once"), json!("deny")];
                json!({"type": "policy", "tool_call_id": id, "command": command,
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
        session.load(&flag())?;
        session.append(settings("fixture"))
    }

    #[test]
    fn every_whole_line_prefix_loads_and_a_torn_tail_is_dropped() {
        fuzz!(50, |rng| {
            let tmp = lh_testkit::tempdir();
            let path = tmp.path().join("session");
            let snapshots = conversation(rng, &path);
            let log = fs::read(path.join(LOG)).unwrap();
            let ends: Vec<usize> = (1..=log.len()).filter(|&n| log[n - 1] == b'\n').collect();
            // A session starts with its header and its frame.
            assert_eq!(ends.len(), snapshots.len() + 1);
            for (&end, expected) in ends[1..].iter().zip(&snapshots) {
                fs::write(path.join(LOG), &log[..end]).unwrap();
                assert!(read(&path).ok().map(|h| snapshot(&h)).as_ref() == Some(expected));
            }
            // A crash mid-write leaves a log cut at any byte.
            let cut = rng.below(log.len());
            let whole = ends.iter().filter(|&&end| end <= cut).count();
            fs::write(path.join(LOG), &log[..cut]).unwrap();
            let loaded = read(&path);
            // Cut to nothing, there is no session yet: the next writer
            // starts one.
            if cut == 0 {
                assert_eq!(loaded.err().unwrap().name(), "InvalidSession");
                assert!(Session::open(&path).unwrap().1);
                return;
            }
            if whole == 0 {
                assert_eq!(loaded.err().unwrap().name(), "IncompleteRecord");
                assert_eq!(write_once(&path).err().unwrap().name(), "IncompleteRecord");
                assert_eq!(fs::read(path.join(LOG)).unwrap(), &log[..cut]);
                return;
            }
            let loaded = loaded.unwrap();
            // Cut before its frame, a session has none yet.
            if whole == 1 {
                assert!(loaded.frame.is_none());
                return;
            }
            assert!(snapshot(&loaded) == snapshots[whole - 2]);
            if ends.contains(&cut) {
                assert!(!loaded.torn);
                return;
            }
            assert!(loaded.torn);
            assert_eq!(fs::read(path.join(LOG)).unwrap(), &log[..cut]);
            write_once(&path).unwrap();
            assert_eq!(fs::read(path.join("damaged-1.jsonl")).unwrap(), &log[..cut]);
            let kept = fs::read(path.join(LOG)).unwrap();
            let line = serde_json::to_vec(&settings("fixture")).unwrap();
            assert_eq!(kept, [&log[..ends[whole - 1]], &line, b"\n"].concat());
            assert!(!read(&path).unwrap().torn);
        });
    }

    #[test]
    fn damaged_logs_load_or_fail_by_name_and_never_panic() {
        fuzz!(100, |rng| {
            let tmp = lh_testkit::tempdir();
            let path = tmp.path().join("session");
            conversation(rng, &path);
            let damaged = rng.mutate(&fs::read(path.join(LOG)).unwrap());
            fs::write(path.join(LOG), &damaged).unwrap();
            let log = || fs::read(path.join(LOG)).unwrap();
            match read(&path) {
                Ok(history) => {
                    assert_eq!(log(), damaged);
                    // A log cut before its first frame refuses the write.
                    if write_once(&path).is_err() {
                        assert_eq!(log(), damaged);
                        assert!(!path.join("damaged-1.jsonl").exists());
                        return;
                    }
                    let saved = fs::read(path.join("damaged-1.jsonl")).ok();
                    assert_eq!(saved.is_some(), history.torn);
                    assert!(saved.is_none_or(|saved| saved == damaged));
                    // What is left is whole lines of the damaged log, and loads.
                    let line = serde_json::to_vec(&settings("fixture")).unwrap();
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
