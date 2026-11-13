//! One append log, locked by its one writer, and the record that names it.
//! Readers take no lock: they read the whole lines the log holds. Loading
//! history never executes or repairs anything. A last line cut short by a
//! crash is ignored, and the next write drops it after saving the log as it
//! was.
pub mod follow;
pub mod id;
pub mod journal;
pub mod list;
pub mod physical;
pub mod spending;
pub mod trace;

#[cfg(test)]
mod cold_open;

use id::new_id;
use journal::{Fence, Journal, Sync};
#[cfg(test)]
use list::recorded;

use crate::{
    cancel::{self, Flag},
    error::PathLabel,
    file::{self, Directory, Open},
};
use lh_core::error::{Error, Fact, Result};
use lh_core::{
    conversation::Message,
    history::History,
    json,
    record::{Entry, Frame, Header, Record, Settings},
};
use serde_json::Value;
use std::{
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom},
    ops::Range,
    path::{Path, PathBuf},
};

/// The log's file name inside its session directory.
pub const LOG: &str = "conversation.jsonl";
/// The only session format accepted by this build; older logs are never converted.
pub const VERSION: u64 = 20;
const RECORD_LIMIT: usize = 16 * 1024 * 1024;
/// The session record itself is far smaller than a general record; bound the
/// header-only read independently so listing many sessions stays cheap.
const HEADER_LIMIT: usize = 512 * 1024;

/// One identity allocator for validated reloads AND newly created folds.
fn next_epoch() -> Result<u64> {
    static EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    EPOCH
        .try_update(
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
            |n| n.checked_add(1),
        )
        .map(|n| n + 1)
        .map_err(|_| Error::new("ProjectionEpoch"))
}

/// The log, its writer and the history it holds. Every record is checked
/// against the history, written, then committed to it, so a written log
/// always loads.
pub struct Session {
    pub journal: Journal,
    pub history: History,
}
impl Session {
    /// Opens the session at `path`, and whether it is new: start it next,
    /// else load it.
    pub fn open(path: &Path) -> Result<(Self, bool)> {
        let (dir, created) = match Directory::create(path) {
            Ok(dir) => (dir, true),
            Err(error) if error.name() == Error::PATH_ALREADY_EXISTS => {
                (Directory::open(path)?, false)
            }
            Err(error) => return Err(error),
        };
        let mut session = Self::lock(dir, created)?;
        // A crash or failed creation fence can leave an empty log. Under the
        // lock it is still new, and must complete BOTH directory fences before
        // initialization or any accepted input can succeed.
        let empty = session.journal.file().metadata()?.len() == 0;
        if created || empty {
            #[cfg(any(test, feature = "testing"))]
            fault::check(path, "create-directory")?;
            session.journal.dir.sync()?;
            #[cfg(any(test, feature = "testing"))]
            fault::check(path, "create-parent")?;
            file::sync_directory(match path.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent,
                _ => Path::new("."),
            })?;
        }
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
        // Even an empty fold has a lifetime identity, so a replacement
        // created at the same path never matches an old continuation.
        let mut history = History::default();
        history.epoch = next_epoch()?;
        Ok(Self {
            journal: Journal::new(dir, log)?,
            history,
        })
    }
    pub fn load(&mut self, flag: &Flag) -> Result<()> {
        self.writer().load(flag)
    }
    /// Takes the log's lock again after `release`. The history stays unless
    /// another writer changed the log meanwhile: then it is loaded again.
    /// `false` when the session's path no longer names this log: the caller
    /// lets this session go and opens the path again.
    pub fn acquire(&mut self, flag: &Flag) -> Result<bool> {
        self.writer().acquire(flag)
    }
    /// Whether the log is still the one this session last read or wrote.
    pub fn unchanged(&self) -> bool {
        self.journal.unchanged().unwrap_or(false)
    }
    /// Lets another writer take the log until `acquire`.
    pub fn release(&mut self) {
        self.journal.release();
    }
    pub fn bytes(&self) -> u64 {
        self.journal.applied_end()
    }
    pub fn writer(&mut self) -> Writer<'_> {
        Writer {
            journal: &mut self.journal,
            history: &mut self.history,
        }
    }
    pub fn start(&mut self, header: Header, frame: Frame) -> Result<()> {
        self.writer().start(header, frame)
    }
    pub fn frame(&mut self, frame: Frame) -> Result<bool> {
        self.writer().frame(frame)
    }
    pub fn append(&mut self, record: Record) -> Result<()> {
        self.writer().append(record)
    }
    pub fn append_with(&mut self, record: Record, sync: Sync) -> Result<()> {
        self.writer().append_with(record, sync)
    }
    pub fn sync_decisions(&mut self) -> Result<()> {
        self.writer().sync_decisions()
    }
}

/// A journal adapter borrowing the engine's sole fold on its session thread.
/// It holds no History and never escapes to an effect worker.
pub struct Writer<'a> {
    pub journal: &'a mut Journal,
    pub history: &'a mut History,
}
impl Writer<'_> {
    pub fn bytes(&self) -> u64 {
        self.journal.applied_end()
    }
    pub fn load(&mut self, flag: &Flag) -> Result<()> {
        let path = self.journal.dir.path().join(LOG);
        let log = self.journal.file();
        log.seek(SeekFrom::Start(0))?;
        let input = physical::Reader::new(
            (&*log).take(log.metadata()?.len()),
            &path,
            physical::Kind::Validation,
        );
        let scan = replay(input, false, None, flag)?;
        #[cfg(any(test, feature = "testing"))]
        {
            self.journal.loaded_bytes += scan.read_bytes;
        }
        *self.history = scan.history;
        self.history.epoch = next_epoch()?;
        self.journal.loaded(scan.bytes, self.history.torn)?;
        Ok(())
    }
    pub fn acquire(&mut self, flag: &Flag) -> Result<bool> {
        self.journal.projection_end()?;
        if !self.journal.held() {
            return Ok(false);
        }
        self.journal.lock()?;
        if !self.journal.held() {
            self.journal.release();
            return Ok(false);
        }
        if !self.journal.unchanged()? {
            self.load(flag)?;
        }
        Ok(true)
    }
    pub fn start(&mut self, header: Header, frame: Frame) -> Result<()> {
        header.validate()?;
        // A log begun from nothing extends the empty fold a view may have
        // read, so its epoch stays; one that replaces a history is new.
        let epoch = match self.history.header() {
            None => self.history.epoch,
            Some(_) => next_epoch()?,
        };
        let mut record = serde_json::to_value(&header)?;
        record["version"] = VERSION.into();
        record["type"] = "session".into();
        let line = self.journal.encode(&record, RECORD_LIMIT)?;
        // The picker reads the header alone, within a smaller bound.
        if line.len() > HEADER_LIMIT {
            return Err(Error::new("JsonLimit"));
        }
        self.journal.write(line)?;
        *self.history = History::new(header);
        self.history.epoch = epoch;
        self.journal.applied();
        self.append(Record::Frame(frame))?;
        self.journal.fence(Fence::Create)
    }
    /// Writes `frame` when it differs from the newest, and whether it did.
    pub fn frame(&mut self, frame: Frame) -> Result<bool> {
        let differs = self.history.frame.as_ref() != Some(&frame);
        if differs {
            self.append(Record::Frame(frame))?;
        }
        Ok(differs)
    }
    /// Checks `record` against the history, writes it, then commits it.
    /// The journal refuses a record that does not fit before the check.
    /// Idle refresh billing has no later Done to make it durable: it and a
    /// Done reach the disk before anyone acts on their publication.
    pub fn append(&mut self, record: Record) -> Result<()> {
        let sync = match &record {
            Record::Warm(_) | Record::Diagnostic(_) => Sync::Warm,
            Record::Done { .. } => Sync::Done,
            Record::Accepted { .. } => Sync::Fence(Fence::Accepted),
            Record::Acked { .. } => Sync::Fence(Fence::Acked),
            Record::Started { .. } => Sync::Fence(Fence::Started),
            _ => Sync::Later,
        };
        self.append_with(record, sync)
    }
    /// Explicit shared transaction: accepted/start, or input message batches.
    /// Check → append → apply; publication belongs after its successful fence.
    pub fn append_with(&mut self, record: Record, sync: Sync) -> Result<()> {
        let start = self.journal.end();
        let history = &self.history;
        self.journal
            .append(&record, sync, || history.check(&record))?;
        self.history.torn = false;
        self.history.commit_source(
            record,
            lh_core::projection::Source {
                start,
                end: self.journal.end(),
                slot: 0,
            },
        );
        self.journal.applied();
        Ok(())
    }
    /// Makes the decisions appended so far durable: a call's policy record
    /// reaches the disk before the call has any effect.
    pub fn sync_decisions(&mut self) -> Result<()> {
        self.journal.fence(Fence::Policy)
    }
}

/// Planted sync failures and stalls, for tests that drive a session through
/// a turn or the runtime: the next sync of that kind in that session
/// directory fails, or waits.
#[cfg(any(test, feature = "testing"))]
pub mod fault {
    use std::{
        path::{Path, PathBuf},
        sync::{
            Mutex,
            mpsc::{Receiver, Sender, channel},
        },
    };
    pub(super) enum Planted {
        Fail,
        /// Says it began, then waits until released or the sender is gone.
        Stall(Sender<()>, Receiver<()>, bool),
    }
    static PLANTED: Mutex<Vec<(PathBuf, &'static str, Planted)>> = Mutex::new(Vec::new());
    /// A directory not made yet is named through its parent's real path.
    fn canonical(path: &Path) -> PathBuf {
        std::fs::canonicalize(path)
            .or_else(|_| {
                let parent = std::fs::canonicalize(path.parent().unwrap_or(path))?;
                Ok::<_, std::io::Error>(parent.join(path.file_name().unwrap_or_default()))
            })
            .unwrap_or_else(|_| path.to_owned())
    }
    /// The next `kind` sync under `dir` fails. Creation also names its
    /// `create-directory` and `create-parent` fences separately.
    pub fn plant(dir: &Path, kind: &'static str) {
        let mut planted = lh_core::lock(&PLANTED);
        planted.push((canonical(dir), kind, Planted::Fail));
    }
    /// The next `kind` sync under `dir` stalls: the first receiver hears when
    /// it began, and it goes on once the second sender sends or is dropped.
    pub fn stall(dir: &Path, kind: &'static str) -> (Receiver<()>, Sender<()>) {
        let (began, stalled) = channel();
        let (release, wait) = channel();
        let mut planted = lh_core::lock(&PLANTED);
        planted.push((canonical(dir), kind, Planted::Stall(began, wait, false)));
        (stalled, release)
    }
    /// As `stall`, but release injects a sync failure after the complete write.
    pub fn stall_failure(dir: &Path, kind: &'static str) -> (Receiver<()>, Sender<()>) {
        let (began, stalled) = channel();
        let (release, wait) = channel();
        let mut planted = lh_core::lock(&PLANTED);
        planted.push((canonical(dir), kind, Planted::Stall(began, wait, true)));
        (stalled, release)
    }
    /// Creation uses the same directory-scoped fault seam as journal syncs,
    /// without replacing filesystem operations or changing non-testing builds.
    pub(super) fn check(dir: &Path, kind: &str) -> lh_core::error::Result<()> {
        let fail = match take(dir, kind) {
            Some(Planted::Fail) => true,
            Some(Planted::Stall(began, wait, fail)) => {
                let _ = began.send(());
                let _ = wait.recv();
                fail
            }
            None => false,
        };
        if fail {
            return Err(std::io::Error::from_raw_os_error(libc::EIO).into());
        }
        Ok(())
    }
    pub(super) fn take(dir: &Path, kind: &str) -> Option<Planted> {
        let mut planted = lh_core::lock(&PLANTED);
        if planted.is_empty() {
            return None;
        }
        let dir = canonical(dir);
        let found = planted
            .iter()
            .position(|(at, k, _)| *at == dir && *k == kind);
        found.map(|at| planted.remove(at).2)
    }
}

/// The current log's last whole-line boundary, before a new writer starts.
/// Ignore only an unterminated suffix; do not load history, repair the log,
/// or validate records here. The writer retains the sole header/version and
/// history validation path, so unsupported logs are never repaired.
/// Read at most one record plus its preceding newline into an 8 KiB buffer.
pub fn complete_end(path: &Path) -> Result<Option<u64>> {
    let Some(dir) = file::missing(Directory::open(path))? else {
        return Ok(None);
    };
    let Some(log) = file::missing(dir.file(LOG, Open::Read))? else {
        return Ok(None);
    };
    let mut log = physical::File::new(log, &path.join(LOG), physical::Kind::Journal);
    let len = log.metadata()?.len();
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

/// What of a log loads: the history of its records and their size.
struct Scan {
    history: History,
    bytes: u64,
    #[cfg(any(test, feature = "testing"))]
    read_bytes: u64,
}
impl Scan {
    /// Applies one line, or fails and changes nothing. A line longer than a
    /// record comes cut, so the size check fails.
    fn line(&mut self, line: &[u8]) -> Result<()> {
        let count = line.len();
        if count
            > if self.history.header().is_none() {
                HEADER_LIMIT
            } else {
                RECORD_LIMIT
            }
        {
            return Err(Error::new("RecordLimit"));
        }
        if line.last() != Some(&b'\n') {
            return Err(Error::new(Error::INCOMPLETE_RECORD));
        }
        match self.history.header() {
            None => {
                let limit = self.history.limit();
                self.history = History::new(parse_header(line)?);
                self.history.set_limit(limit);
            }
            Some(_) => {
                let record = json::parse(line)?;
                self.history.check(&record)?;
                let end = self
                    .bytes
                    .checked_add(count as u64)
                    .ok_or(Error::new("LogOffsetOverflow"))?;
                self.history.commit_source(
                    record,
                    lh_core::projection::Source {
                        start: self.bytes,
                        end,
                        slot: 0,
                    },
                );
            }
        }
        self.bytes = self
            .bytes
            .checked_add(count as u64)
            .ok_or_else(|| Error::new("LogOffsetOverflow"))?;
        Ok(())
    }
}
/// The whole log, which must load but for a last line a crash cut short or a
/// writer is still writing. An output file it names is checked only when
/// read. `keep` keeps the tail of records, up to `limit` messages (`None`
/// keeps `REPLAY_LIMIT`). What a writer appends after the read began is left out.
fn replay(input: impl Read, keep: bool, limit: Option<usize>, flag: &Flag) -> Result<Scan> {
    #[cfg(any(test, feature = "testing"))]
    let read_bytes = std::cell::Cell::new(0);
    #[cfg(any(test, feature = "testing"))]
    let input = CountRead(input, &read_bytes);
    let mut reader = BufReader::new(input);
    let mut scan = Scan {
        history: History::keeping(limit),
        bytes: 0,
        #[cfg(any(test, feature = "testing"))]
        read_bytes: 0,
    };
    loop {
        cancel::check(flag)?;
        let limit = if scan.history.header().is_none() {
            HEADER_LIMIT
        } else {
            RECORD_LIMIT
        };
        let line = file::line(&mut reader, limit + 1)?;
        if line.is_empty() {
            break;
        }
        scan.history.keep = keep;
        match scan.line(&line) {
            Err(error)
                if error.name() == Error::INCOMPLETE_RECORD && scan.history.header().is_some() =>
            {
                scan.history.torn = true;
            }
            result => result?,
        }
    }
    // An empty log is no session yet.
    if scan.history.header().is_none() {
        return Err(Error::new("InvalidSession"));
    }
    #[cfg(any(test, feature = "testing"))]
    {
        scan.read_bytes = read_bytes.get();
    }
    Ok(scan)
}
struct CountRead<'a, R>(R, &'a std::cell::Cell<u64>);
impl<R: Read> Read for CountRead<'_, R> {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        let count = self.0.read(bytes)?;
        self.1.set(self.1.get() + count as u64);
        Ok(count)
    }
}
/// Decode and validate a session header without loading or changing a log.
pub fn parse_header(line: &[u8]) -> Result<Header> {
    let mut value = json::value(line)?;
    let object = value.as_object_mut().ok_or(Error::new("InvalidSession"))?;
    if object.remove("type").as_ref().and_then(Value::as_str) != Some("session") {
        return Err(Error::new("InvalidSession"));
    }
    let version = object
        .remove("version")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| Error::new("InvalidSession"))?;
    if version != VERSION {
        let mut error = Error::new("UnsupportedVersion");
        error = error.with(Fact::Detail("found", version.to_string()));
        error = error.with(Fact::Detail(
            "next",
            format!("format {version}: open with the previous lh build"),
        ));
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
    let dir = recognized(path)?;
    file::replace_with(&dir, REMOVED, &[]).map_err(|error| error.path(path))?;
    for (_, child) in children(path) {
        // A child whose log this build cannot read keeps its directory as is.
        if recognized(&child).is_ok() {
            removed_by(&child)?;
        }
    }
    Ok(())
}
/// Delete the session at `path`, and its children with it: nothing stays, so
/// the id names nothing. Only a session under `sessions` goes, and a link is
/// removed, never followed. A failure leaves the session marked, so the picker
/// still leaves it out.
pub fn deleted_by(sessions: &Path, path: &Path) -> Result<()> {
    if !id::under_root(sessions, path) {
        return Err(Error::new("OutsideSessions").path(path));
    }
    let dir = Directory::open(path)?;
    file::replace_with(&dir, REMOVED, &[]).map_err(|error| error.path(path))?;
    remove_tree(&dir)?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| Error::new("InvalidPath").path(path))?;
    let parent = path
        .parent()
        .ok_or_else(|| Error::new("InvalidPath").path(path))?;
    let parent = Directory::open(parent)?;
    parent.remove_dir(name)?;
    parent.sync()
}
/// Removes what `dir` holds: a directory with its entries, and a link on its
/// own, never followed.
fn remove_tree(dir: &Directory) -> Result<()> {
    for name in dir.entries()? {
        let path = dir.path().join(&name);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => {
                let child = Directory::open(&path)?;
                remove_tree(&child)?;
                dir.remove_dir(&name)?;
            }
            Ok(_) => dir.remove(&name)?,
            Err(error) => return Err(Error::from(error).path(&path)),
        }
    }
    dir.sync()
}
/// A session directory this build may mark: its log reads, or it has none.
fn recognized(path: &Path) -> Result<Directory> {
    let dir = Directory::open(path)?;
    if let Some(log) = file::missing(dir.file(LOG, Open::Read))? {
        let log = physical::File::new(log, &path.join(LOG), physical::Kind::Journal);
        list::header_of(&log)?;
    }
    Ok(dir)
}

/// Whether `path` is marked removed.
pub fn is_removed(path: &Path) -> bool {
    Directory::open(path)
        .and_then(|dir| dir.file(REMOVED, Open::Read))
        .is_ok()
}
/// Open the log to read it, without a lock: a turn may be writing it.
fn reader(path: &Path) -> Result<physical::File> {
    Ok(physical::File::new(
        Directory::open(path)?.file(LOG, Open::Read)?,
        &path.join(LOG),
        physical::Kind::Journal,
    ))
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
/// Count durable typed Message records through one captured physical end. A
/// continuation must start on an actual newline boundary. Only a torn final
/// line is ignored; malformed complete records are errors. No History is made.
pub fn typed_since(path: &Path, since: u64) -> Result<u64> {
    let mut log = reader(path)?;
    let end = log.metadata()?.len();
    if since > end {
        return Err(Error::new("SessionChanged"));
    }
    if since != 0 {
        log.seek(SeekFrom::Start(since - 1))?;
        let mut byte = [0];
        log.read_exact(&mut byte)?;
        if byte[0] != b'\n' {
            return Err(Error::new("InvalidRecordBoundary"));
        }
    }
    log.seek(SeekFrom::Start(since))?;
    let mut input = BufReader::new(log.take(end - since));
    typed_lines(&mut input, since)
}
fn typed_lines(input: &mut impl std::io::BufRead, since: u64) -> Result<u64> {
    let mut at = since;
    let mut count = 0u64;
    loop {
        let limit = if at == 0 { HEADER_LIMIT } else { RECORD_LIMIT };
        let line = file::line(input, limit + 1)?;
        if line.len() > limit {
            return Err(Error::new("RecordLimit"));
        }
        if line.last() != Some(&b'\n') {
            break;
        }
        if at == 0 {
            parse_header(&line)?;
        } else if let Record::Message { message, .. } = json::parse(&line)?
            && message.typed()
        {
            count = count
                .checked_add(1)
                .ok_or(Error::new("MessageCountOverflow"))?;
        }
        at = at
            .checked_add(line.len() as u64)
            .ok_or(Error::new("LogOffsetOverflow"))?;
    }
    Ok(count)
}
/// Validated, read-only snapshot, with the tail of records to show. Never
/// creates or repairs a session.
pub fn history(path: &Path, flag: &Flag) -> Result<History> {
    history_with(path, None, flag)
}
fn history_with(path: &Path, limit: Option<usize>, flag: &Flag) -> Result<History> {
    let log = reader(path)?;
    // The empty log a turn makes before its header is no session yet, to a
    // reader as much as no log is.
    if log.metadata()?.len() == 0 {
        return Err(Error::new(Error::FILE_NOT_FOUND));
    }
    let scan = replay((&log).take(log.metadata()?.len()), true, limit, flag)?;
    Ok(scan.history)
}
/// Whether some writer holds the log's lock right now, in this process or
/// another. A view's own runtime says whether its work still runs (its
/// status' `busy`); this is only for a writer not owned by that runtime.
pub fn locked(path: &Path) -> bool {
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
    session.append(Record::Edit {
        kind: lh_core::record::EditKind::Manual,
        tokens: None,
        frame: None,
        messages: entries,
    })?;
    let written = start..session.bytes();
    Ok((std::mem::take(&mut session.history), written))
}

/// Copy the log to the first free `damaged-N.jsonl`, durably.
fn save(dir: &Directory, log: &mut File) -> Result<String> {
    for n in 1..=1000 {
        let name = format!("damaged-{n}.jsonl");
        let mut copy = match dir.file(&name, Open::New) {
            Err(error) if error.name() == Error::PATH_ALREADY_EXISTS => continue,
            copy => copy?,
        };
        log.seek(SeekFrom::Start(0))?;
        std::io::copy(
            &mut physical::Reader::new(&mut *log, &dir.path().join(LOG), physical::Kind::Journal),
            &mut copy,
        )?;
        copy.sync_all()?;
        dir.sync()?;
        return Ok(name);
    }
    Err(Error::new(Error::PATH_ALREADY_EXISTS))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::conversation::{Call, Role, artifact, artifact_index};
    use lh_core::trace::Trace;
    use lh_core::{
        record::{Attempt, Child, Outcome, PolicyRecord, REPLAY_LIMIT, Warm},
        wire::Wire,
    };
    use lh_testkit::{Rng, TempDir, fuzz, tempdir};
    use list::{checked, inventory};
    use serde_json::json;
    use std::fs;
    use std::io::Write;

    fn header() -> Header {
        Header {
            shell: vec!["/bin/sh".into(), "-c".into()].try_into().unwrap(),
            created_ms: 0,
        }
    }
    /// The header line of format `version`, as JSON.
    fn header_line(version: u64) -> Value {
        let mut value = serde_json::to_value(header()).unwrap();
        value["type"] = "session".into();
        value["version"] = version.into();
        value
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
        Flag::new(false)
    }
    fn start(path: &Path) -> Session {
        let (mut session, created) = Session::open(path).unwrap();
        assert!(created);
        session.start(header(), frame()).unwrap();
        session
    }
    /// A started session at `session` in a new directory.
    fn fresh() -> (TempDir, PathBuf, Session) {
        let tmp = tempdir();
        let path = tmp.path().join("session");
        let session = start(&path);
        (tmp, path, session)
    }
    fn reopen(path: &Path) -> Session {
        let (mut session, created) = Session::open(path).unwrap();
        assert!(!created);
        session.load(&flag()).unwrap();
        session
    }
    fn log(path: &Path) -> Vec<u8> {
        fs::read(path.join(LOG)).unwrap()
    }
    fn lines(bytes: &[u8]) -> Vec<&[u8]> {
        bytes.split_inclusive(|&b| b == b'\n').collect()
    }
    fn started(at_ms: u64, inputs: &[u64]) -> Record {
        Record::Started {
            at_ms,
            inputs: inputs.to_vec(),
        }
    }
    fn completed() -> Record {
        Record::done(&Ok(Outcome::Completed), 0)
    }
    fn warm() -> Warm {
        let usage = json!({"prompt_tokens": 20, "completion_tokens": 1, "cost": 0.125});
        Warm {
            at_ms: 0,
            phase: lh_core::warming::Phase::Idle,
            source: 0,
            exchange: Attempt {
                attempt: 1,
                http_status: 200,
                usage: Some(lh_core::usage::Usage::parse(&usage).unwrap()),
                body_sha256: "0123456789abcdef".into(),
                ..Attempt::default()
            },
        }
    }
    fn message(session: &mut Session, message: Message) {
        session
            .append(Record::Message {
                input: None,
                message,
            })
            .unwrap();
    }
    fn settings(profile: &str) -> Record {
        let name = Some("parser".into());
        Record::Settings(Settings {
            name,
            profile: profile.into(),
            effort: None,
            shell: None,
        })
    }
    /// Appends `record` if the session takes it, else writes it as it is.
    /// True if taken: what a writer may append must load, and nothing else.
    fn write(session: &mut Session, record: Value) -> bool {
        let taken = takes(session, record.clone());
        if !taken {
            session
                .journal
                .log
                .write_all(format!("{record}\n").as_bytes())
                .unwrap();
        }
        taken
    }
    fn takes(session: &mut Session, mut record: Value) -> bool {
        if record["type"] == "edit" {
            record["kind"] = json!("manual");
            if let Some(entries) = record["messages"].as_array_mut() {
                for entry in entries {
                    if let Some(index) = entry.as_u64() {
                        *entry = json!(
                            session
                                .history
                                .sources
                                .get(index as usize)
                                .copied()
                                .unwrap_or_default()
                        );
                    }
                }
            }
        }
        serde_json::from_value(record).is_ok_and(|r| session.append(r).is_ok())
    }
    fn prompts(history: &History) -> usize {
        history
            .messages
            .iter()
            .filter(|m| m.role == Role::User)
            .count()
    }
    fn keep_system(history: &History) -> Record {
        Record::Edit {
            kind: lh_core::record::EditKind::Manual,
            tokens: None,
            frame: None,
            messages: vec![Entry::Keep(history.sources[0])],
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
        let arguments = r#"{"command":"printf unsafe >> counter"}"#;
        assistant
            .tool_calls
            .push(Call::shell(id.into(), arguments.into()));
        message(session, assistant);
    }
    fn issued(session: &mut Session, id: &str, command: &str) {
        session
            .append(Record::Policy(PolicyRecord {
                layer: 0,
                tool_call_id: id.into(),
                command: Some(command.into()),
                mcp: None,
                agent: None,
                decision: Some(lh_core::policy::Action::Allow),
                rule: None,
                why: None,
                approval: None,
                loads: Vec::new(),
            }))
            .unwrap();
    }
    fn result(session: &mut Session, id: &str, result: Value) -> bool {
        let message = json!({"role":"tool","tool_call_id":id,"content":"x","result":result});
        write(session, json!({"type":"message","message":message}))
    }
    /// An issued call `id` whose turn was interrupted with output `artifact`.
    fn interrupted(session: &mut Session, id: &str, artifact: &str) {
        issued(session, id, "printf unsafe >> counter");
        session.journal.dir.file(artifact, Open::New).unwrap();
        assert!(result(
            session,
            id,
            json!({"status":"interrupted","artifact":artifact})
        ));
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
    fn bounded_tail_does_not_drop_authoritative_messages() {
        let (_tmp, path, mut session) = fresh();
        for n in 0..(REPLAY_LIMIT + 1) {
            text(&mut session, Role::User, &format!("q{n}"));
            text(&mut session, Role::Assistant, &format!("a{n}"));
        }
        drop(session);
        let messages = |history: &History| {
            (history.tail.iter())
                .filter(|record| matches!(record, Record::Message { .. }))
                .count()
        };
        let all = history_with(&path, Some(usize::MAX), &flag()).unwrap();
        assert_eq!(all.messages.len(), 2 * (REPLAY_LIMIT + 1) + 1);
        assert_eq!(messages(&all), 2 * (REPLAY_LIMIT + 1));
        assert_eq!(all.skipped, 0);
        let web = read(&path).unwrap();
        assert_eq!(messages(&web), REPLAY_LIMIT);
        assert_eq!(web.skipped, 2 * (REPLAY_LIMIT + 1) - REPLAY_LIMIT);
    }

    #[test]
    fn warm_only_appends_advance_log_boundaries_and_keep_full_lifetime_accounting() {
        let (_tmp, path, mut session) = fresh();
        let source = session.bytes();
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
        let read = follow::records(&path, source, end, &mut Default::default()).unwrap();
        let appended = read.records;
        assert_eq!(appended.len(), 2);
        assert!(
            appended
                .iter()
                .all(|(_, record)| matches!(record, Record::Warm(_)))
        );
        assert_eq!(read.end, end);
        drop(session);
        for limit in [None, Some(usize::MAX)] {
            let history = history_with(&path, limit, &flag()).unwrap();
            assert_eq!((history.warm_requests, history.warming.prompt), (2, 40));
            assert_eq!(history.usage, lh_core::usage::UsageTotal::default());
            assert_eq!(
                (history.tail.len(), history.turns, history.open),
                (3, 0, false)
            );
        }
    }

    #[test]
    fn complete_end_ignores_and_bounds_only_the_unterminated_suffix_without_changing_the_log() {
        let tmp = tempdir();
        let path = tmp.path().join("session");
        assert_eq!(complete_end(&path).unwrap(), None);
        crate::file::create_dir(&path).unwrap();
        crate::file::create_file(&path.join(LOG), b"").unwrap();
        assert_eq!(complete_end(&path).unwrap(), Some(0));
        fs::write(path.join(LOG), b"unterminated header").unwrap();
        assert_eq!(complete_end(&path).unwrap(), Some(0));
        let path = tmp.path().join("valid");
        let end = start(&path).bytes();
        assert_eq!(complete_end(&path).unwrap(), Some(end));
        let mut bytes = log(&path);
        bytes.extend_from_slice(br#"{"type":"message","message":"#);
        fs::write(path.join(LOG), &bytes).unwrap();
        assert_eq!(complete_end(&path).unwrap(), Some(end));
        assert_eq!(log(&path), bytes);
        let file = fs::OpenOptions::new()
            .write(true)
            .open(path.join(LOG))
            .unwrap();
        file.set_len(end + RECORD_LIMIT as u64).unwrap();
        assert_eq!(complete_end(&path).unwrap(), Some(end));
        file.set_len(end + RECORD_LIMIT as u64 + 1).unwrap();
        assert_eq!(complete_end(&path).unwrap_err().name(), "RecordLimit");
    }

    #[test]
    fn marker_replacements_never_follow_links_and_failed_ones_keep_the_log() {
        use std::os::unix::fs::{MetadataExt, symlink};
        for marker in [list::SEEN, REMOVED] {
            let (_tmp, path, session) = fresh();
            drop(session);
            let original = log(&path);
            symlink(LOG, path.join(marker)).unwrap();
            if marker == list::SEEN {
                checked(&path, 123456789);
                assert_eq!(fs::read(path.join(marker)).unwrap(), b"123456789");
                checked(&path, 7);
                assert_eq!(fs::read(path.join(marker)).unwrap(), b"7");
            } else {
                removed_by(&path).unwrap();
                assert!(fs::read(path.join(marker)).unwrap().is_empty());
                assert!(is_removed(&path));
            }
            let metadata = fs::symlink_metadata(path.join(marker)).unwrap();
            assert!(metadata.is_file());
            assert_eq!(metadata.mode() & 0o7777, 0o600);
            assert_eq!(log(&path), original);
        }
        // A marker that cannot be replaced: seen is best effort, removal fails.
        let (_tmp, path, session) = fresh();
        drop(session);
        let original = log(&path);
        Directory::create(&path.join(list::SEEN)).unwrap();
        Directory::create(&path.join(REMOVED)).unwrap();
        checked(&path, 7);
        assert!(path.join(list::SEEN).is_dir());
        assert!(removed_by(&path).is_err());
        assert!(!is_removed(&path));
        assert_eq!(log(&path), original);
        let mut names = Directory::open(&path).unwrap().entries().unwrap();
        names.sort();
        assert_eq!(names, [REMOVED, list::SEEN, LOG]);
    }

    #[test]
    fn removed_by_marks_a_session_and_its_children_and_deletes_nothing() {
        let (_tmp, path, mut session) = fresh();
        text(&mut session, Role::User, "q");
        drop(session);
        let child = path.join("agents").join("review");
        crate::file::create_dir(&child).unwrap();
        crate::file::create_file(&child.join(LOG), b"").unwrap();
        let mut child_session = start(&child);
        text(&mut child_session, Role::User, "q");
        drop(child_session);
        assert!(!is_removed(&path) && !is_removed(&child));
        removed_by(&path).unwrap();
        // The marker hides both, and both keep every file they had.
        assert!(is_removed(&path) && is_removed(&child));
        assert!(path.join(LOG).is_file() && child.join(LOG).is_file());
    }

    #[test]
    fn deleted_by_removes_a_session_and_its_children_and_leaves_nothing() {
        let (tmp, path, mut session) = fresh();
        text(&mut session, Role::User, "q");
        drop(session);
        let child = path.join("agents").join("review");
        crate::file::create_dir(&child).unwrap();
        crate::file::create_file(&child.join(LOG), b"").unwrap();
        crate::file::create_file(&path.join("tool-0.bin"), b"artifact").unwrap();
        let root = tmp.path();
        deleted_by(root, &path).unwrap();
        assert!(!path.exists() && !child.exists());
        assert!(root.is_dir(), "the sessions root stays");
    }

    #[test]
    fn deleted_by_refuses_a_session_outside_the_root_and_follows_no_link() {
        use std::os::unix::fs::symlink;
        let (tmp, path, session) = fresh();
        drop(session);
        let outside = tmp.path().join("outside");
        crate::file::create_dir(&outside).unwrap();
        crate::file::create_file(&outside.join("keep"), b"keep").unwrap();
        symlink(&outside, path.join("link")).unwrap();
        let elsewhere = tmp.path().join("sessions");
        assert_eq!(
            deleted_by(&elsewhere, &path).unwrap_err().name(),
            "OutsideSessions"
        );
        assert!(path.join(LOG).is_file() && outside.join("keep").is_file());
        // Inside the root, the link goes on its own: what it names stays.
        deleted_by(tmp.path(), &path).unwrap();
        assert!(!path.exists());
        assert!(outside.join("keep").is_file());
    }

    #[test]
    fn exclusive_writer_and_readers_and_empty_directories() {
        let (tmp, path, mut session) = fresh();
        assert_eq!(Session::open(&path).err().unwrap().name(), "SessionBusy");
        // Readers take no lock: they read the whole lines a writer wrote.
        turn(&mut session, "one");
        session.journal.log.write_all(b"{\"type\":\"mess").unwrap();
        assert_eq!(prompts(&read(&path).unwrap()), 1);
        assert_eq!(recorded(&path).unwrap().0, header());
        // A child forked before the session drops holds a copy of the
        // descriptor until it execs, and the lock is the descriptor's.
        let copy = session.journal.log.try_clone().unwrap();
        drop(session);
        assert!(Session::open(&path).is_ok());
        drop(copy);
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
        let shell = vec!["/bin/sh".to_owned(), "\u{1}".repeat(100_000)];
        let escaped = Header {
            shell: shell.try_into().unwrap(),
            ..header()
        };
        let (mut session, _) = Session::open(&tmp.path().join("escaped")).unwrap();
        let refused = session.start(escaped, frame());
        assert_eq!(refused.unwrap_err().name(), "InvalidArgv");
    }

    #[test]
    fn followers_read_whole_lines_through_an_applied_end() {
        use follow::{Budget, records};
        let tmp = tempdir();
        let path = tmp.path().join("session");
        let read = |from, through| records(&path, from, through, &mut Budget::default());
        let changed = |from, through| read(from, through).err().unwrap().name();
        // Nothing to read reads nothing, even where no session is yet.
        assert!(read(0, 0).unwrap().records.is_empty());
        assert_eq!(changed(0, 1), "SessionChanged");
        let mut session = start(&path);
        let begun = session.bytes();
        turn(&mut session, "one");
        let end = session.bytes();
        // At zero the header is checked and skipped.
        let whole = read(0, end).unwrap();
        assert_eq!((whole.records.len(), whole.end), (3, end));
        assert_eq!(read(begun, end).unwrap().records.len(), 2);
        // A record still being written lies past any applied end.
        session.journal.log.write_all(b"{\"type\":\"mess").unwrap();
        assert_eq!(read(begun, end).unwrap().end, end);
        // An end that cuts a line, a start inside one, or a log shorter
        // than the end: the log no longer goes on from what was read.
        assert_eq!(changed(begun, end + 3), "SessionChanged");
        assert_eq!(changed(begun + 1, end), "SessionChanged");
        assert_eq!(changed(begun, end + 1000), "SessionChanged");
        drop(session);
        fs::remove_dir_all(&path).unwrap();
        assert_eq!(changed(begun, end), "SessionChanged");
    }

    #[test]
    fn repeated_turns_preserve_prefix() {
        let (_tmp, path, mut session) = fresh();
        turn(&mut session, "one");
        drop(session);
        let original = log(&path);
        let mut session = reopen(&path);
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
        assert!(log(&path).starts_with(&original));
        let history = read(&path).unwrap();
        assert_eq!((prompts(&history), history.messages.len()), (2, 6));
    }

    #[test]
    fn recorded_whitespace_responses_still_load_without_conversion() {
        for content in [" ", " \t\n"] {
            let tmp = tempdir();
            let path = tmp.path().join("session");
            let (mut session, _) = Session::open(&path).unwrap();
            let frame = Frame {
                wire: Wire::OpenaiResponses,
                ..frame()
            };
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
                input: None,
                message: assistant.clone(),
            };
            writeln!(
                session.journal.log,
                "{}",
                serde_json::to_string(&record).unwrap()
            )
            .unwrap();
            drop(session);
            let original = log(&path);
            assert_eq!(
                lh_core::wire::check(&assistant).err().map(|e| e.name()),
                None
            );
            let session = reopen(&path);
            assert_eq!(session.history.messages.last(), Some(&assistant));
            assert_eq!(log(&path), original);
        }
    }

    #[test]
    fn a_released_journal_refuses_writes_without_poisoning_itself() {
        let (_tmp, _path, mut session) = fresh();
        let end = session.bytes();
        session.release();
        assert_eq!(
            session
                .append(keep_system(&session.history))
                .unwrap_err()
                .name(),
            "SessionBusy"
        );
        assert_eq!(
            session.journal.fence(Fence::Inputs).unwrap_err().name(),
            "SessionBusy"
        );
        assert!(!session.journal.failed);
        assert_eq!(session.bytes(), end);
        assert!(session.acquire(&flag()).unwrap());
        session.append(keep_system(&session.history)).unwrap();
        assert!(session.bytes() > end);
    }

    #[test]
    fn failed_append_poisons_the_session() {
        let (_tmp, _, mut session) = fresh();
        session.journal.log = session.journal.dir.file(LOG, Open::Read).unwrap();
        assert!(session.append(keep_system(&session.history)).is_err());
        assert_eq!(
            session
                .append(keep_system(&session.history))
                .unwrap_err()
                .name(),
            "LogFailed"
        );
    }

    #[test]
    fn a_torn_last_line_is_ignored_then_saved_and_dropped_by_the_next_write() {
        let (tmp, path, mut session) = fresh();
        text(&mut session, Role::User, "one");
        called(&mut session, "pending");
        drop(session);
        let intact = log(&path);
        assert!(!reopen(&path).history.torn);
        assert_eq!(log(&path), intact);
        let damaged = [&intact[..], b"{\"type\":\"mess"].concat();
        fs::write(path.join(LOG), &damaged).unwrap();
        // Reading and loading change nothing.
        let history = read(&path).unwrap();
        assert!(history.torn);
        assert_eq!(history.transcript.pending(), &["pending"]);
        let mut session = reopen(&path);
        assert_eq!(log(&path), damaged);
        // The next write keeps the log as it was, then drops the cut line.
        session.append(settings("fixture")).unwrap();
        drop(session);
        assert_eq!(fs::read(path.join("damaged-1.jsonl")).unwrap(), damaged);
        let kept = log(&path);
        assert!(kept.starts_with(&intact) && kept.ends_with(b"\n"));
        let history = read(&path).unwrap();
        assert!(!history.torn && history.settings.is_some());
        // A whole line that does not load, anywhere, is damage: a hard error.
        let lines = lines(&intact);
        for damaged in [
            [&intact[..], b"{\"type\":\"other\"}\n"].concat(),
            [lines[0], lines[1], b"{\n", lines[2]].concat(),
        ] {
            fs::write(path.join(LOG), &damaged).unwrap();
            assert!(read(&path).is_err());
            assert!(load_error(&path).name() != "");
            assert_eq!(log(&path), damaged);
        }
        // So is a cut header: nothing is left to load.
        fs::write(path.join(LOG), &lines[0][..9]).unwrap();
        assert_eq!(read(&path).err().unwrap().name(), "IncompleteRecord");
        assert!(!path.join("damaged-2.jsonl").exists());
        // A missing output file fails only what reads it, not the load.
        let path = tmp.path().join("artifact");
        let mut session = start(&path);
        text(&mut session, Role::User, "one");
        called(&mut session, "call");
        interrupted(&mut session, "call", "tool-0.bin");
        session.journal.log.write_all(b"{").unwrap();
        session.journal.dir.remove("tool-0.bin").unwrap();
        drop(session);
        assert_eq!(read(&path).unwrap().tool_index, 1);
    }

    #[test]
    fn only_not_run_and_invalid_results_may_skip_the_policy_record() {
        for (content, valid) in [
            (json!({"status":"interrupted"}), false),
            (json!({"status":"skipped","reason":"not_run"}), true),
            (
                json!({"status":"interrupted","artifact":"tool-0.bin"}),
                false,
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
            let (_tmp, path, mut session) = fresh();
            text(&mut session, Role::User, "one");
            called(&mut session, "call");
            session.journal.dir.file("tool-0.bin", Open::New).unwrap();
            assert_eq!(result(&mut session, "call", content.clone()), valid);
            drop(session);
            let (mut session, _) = Session::open(&path).unwrap();
            assert_eq!(session.load(&flag()).is_ok(), valid, "{content}");
            if valid {
                let expected = content.get("artifact").is_some() as usize;
                assert_eq!(session.history.tool_index, expected);
            }
        }
    }

    #[test]
    fn a_policy_says_which_rule_decided_in_bounded_text_and_an_approval_cannot_override_a_deny() {
        let (_tmp, path, mut session) = fresh();
        text(&mut session, Role::User, "one");
        called(&mut session, "call");
        let policy = |why: Value, decision: Value| {
            json!({"type":"policy","tool_call_id":"call","command":"printf unsafe >> counter",
                "decision":decision,"why":why,"approval":null})
        };
        let long = "x".repeat(lh_core::record::WHY_LIMIT + 1);
        for (why, decision) in [
            ("", json!("deny")),
            (long.as_str(), json!("deny")),
            ("shell rule 1: deny", Value::Null),
        ] {
            assert!(
                !takes(&mut session, policy(json!(why), decision)),
                "{why:?}"
            );
        }
        let decided = policy(json!("shell rule 1 \"printf.*\": deny"), json!("deny"));
        // A recorded approval cannot override a deny.
        let mut approved = decided.clone();
        approved["approval"] = json!("allow_once");
        assert!(!write(&mut session, approved));
        assert!(takes(&mut session, decided));
        drop(session);
        assert_eq!(load_error(&path).name(), "InvalidApproval");
    }

    #[test]
    fn an_mcp_policy_names_the_server_tool_and_arguments() {
        let mcp = json!({"server":"fake","tool":"echo","arguments":{"text":"hi"}});
        let other = json!({"server":"fake","tool":"echo","arguments":{"text":"bye"}});
        let command = json!("printf unsafe >> counter");
        for (key, value, valid) in [
            ("mcp", mcp.clone(), true),
            ("mcp", other, false),
            ("command", command, false),
        ] {
            let (_tmp, path, mut session) = fresh();
            text(&mut session, Role::User, "one");
            let mut assistant = Message::text(Role::Assistant, String::new());
            let mut call = Call::shell("call".into(), mcp.to_string());
            call.function.name = "mcp".into();
            assistant.tool_calls.push(call);
            message(&mut session, assistant);
            let mut policy = json!({"type":"policy","tool_call_id":"call","decision":"ask","approval":"allow_once"});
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
        let (_tmp, path, mut session) = fresh();
        text(&mut session, Role::User, "one");
        let mut assistant = Message::text(Role::Assistant, String::new());
        for (id, output) in [("c1", "a"), ("c2", "b"), ("c3", "a"), ("c4", "b")] {
            let arguments = json!({"command": "true", "store": output});
            (assistant.tool_calls).push(Call::shell(id.into(), arguments.to_string()));
        }
        message(&mut session, assistant);
        for id in ["c1", "c2", "c3", "c4"] {
            issued(&mut session, id, "true");
        }
        for (id, artifact) in [
            ("c1", "tool-0.bin"),
            ("c2", "tool-1.bin"),
            ("c3", "tool-2.bin"),
        ] {
            session.journal.dir.file(artifact, Open::New).unwrap();
            let interrupted = json!({"status": "interrupted", "artifact": artifact});
            assert!(result(&mut session, id, interrupted));
        }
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
        let (_tmp, path, mut session) = fresh();
        let keep = |path: &Path, count: usize| {
            let history = read(path).unwrap();
            let seen = history.messages;
            edit(
                path,
                &seen,
                history.sources[..count]
                    .iter()
                    .copied()
                    .map(Entry::Keep)
                    .collect(),
                &flag(),
            )
            .unwrap()
            .0
        };
        turn(&mut session, "one");
        text(&mut session, Role::User, "two");
        called(&mut session, "call");
        interrupted(&mut session, "call", "tool-0.bin");
        drop(session);
        let history = keep(&path, 3);
        assert_eq!((history.messages.len(), history.tool_index), (3, 1));
        let mut session = reopen(&path);
        let history = &session.history;
        assert_eq!((history.messages.len(), history.tool_index), (3, 1));
        // A dropped call ID may return; artifact numbers never repeat.
        text(&mut session, Role::User, "two again");
        called(&mut session, "call");
        interrupted(&mut session, "call", "tool-1.bin");
        drop(session);
        assert_eq!(keep(&path, 1).messages.len(), 1);
        assert_eq!(prompts(&read(&path).unwrap()), 0);
    }

    #[test]
    fn edits_keep_numbered_messages_and_check_new_ones() {
        let (_tmp, path, mut session) = fresh();
        turn(&mut session, "one");
        text(&mut session, Role::User, "two");
        called(&mut session, "call");
        interrupted(&mut session, "call", "tool-0.bin");
        drop(session);
        let seen = read(&path).unwrap().messages;
        let new = |message: Message| Entry::New(Box::new(message));
        let user = |text: &str| new(Message::text(Role::User, text.into()));
        let edited = |status: &str, artifact: &str| {
            let message = json!({"role":"tool","tool_call_id":"call","content":"y",
                "result":{"status":status,"artifact":artifact}});
            new(serde_json::from_value(message).unwrap())
        };
        let edit_error =
            |seen: &[Message], entries| edit(&path, seen, entries, &flag()).err().unwrap().name();
        let sources = read(&path).unwrap().sources;
        let keep = |index: usize| Entry::Keep(sources.get(index).copied().unwrap_or_default());
        // Authored context may reorder or leave calls open, but it starts with
        // the system message and keeps each existing message at most once.
        for entries in [
            vec![keep(1)],
            vec![keep(0), keep(1), keep(1)],
            vec![keep(0), keep(1), keep(9)],
        ] {
            assert_eq!(edit_error(&seen, entries), "InvalidRecord");
        }
        // A result is an existing one or the user's, naming an existing file.
        let call = |last: Entry| vec![keep(0), keep(1), keep(2), keep(3), keep(4), last];
        assert_eq!(
            edit_error(&seen, call(edited("exited", "tool-0.bin"))),
            "InvalidToolResult"
        );
        assert_eq!(
            edit_error(&seen, call(edited("edited", "tool-1.bin"))),
            "InvalidToolResult"
        );
        assert_eq!(edit_error(&seen[..2], call(keep(5))), "SessionChanged");
        let history = edit(&path, &seen, call(edited("edited", "tool-0.bin")), &flag())
            .unwrap()
            .0;
        assert_eq!(history.messages[5].content.as_deref(), Some("y"));
        // The record replays; later turns and rewinds count the new prompts.
        let entries = vec![keep(0), user("zero"), keep(1), keep(2), keep(3)];
        edit(&path, &history.messages, entries, &flag()).unwrap();
        let history = read(&path).unwrap();
        let users: Vec<_> = (history.messages.iter())
            .filter(|m| m.role == Role::User)
            .map(|m| m.content.as_deref().unwrap())
            .collect();
        assert_eq!((users, history.tool_index), (vec!["zero", "one", "two"], 1));
        // A prompt holds text, files, or both.
        let seen = history.messages;
        let mut only = Message::text(Role::User, String::new());
        assert_eq!(
            edit_error(&seen, vec![keep(0), new(only.clone())]),
            "InvalidRecord"
        );
        only.files = vec![lh_core::media::Media {
            kind: lh_core::media::Kind::Png,
            bytes: 10,
            width: 1,
            height: 1,
            sha256: "a".repeat(64),
            name: None,
        }];
        edit(&path, &seen, vec![keep(0), new(only)], &flag()).unwrap();
    }

    #[test]
    fn corrupt_records_are_not_skipped_even_when_followed_by_a_valid_turn() {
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
            json!({"type":"done","outcome":"completed","error":null,"total_ms":0,"ended_unix_ms":0,"by_phase":{"queued":0}}),
            header_line(VERSION),
        ] {
            let (_tmp, path, mut session) = fresh();
            turn(&mut session, "one");
            assert!(!write(&mut session, corrupt.clone()), "{corrupt}");
            turn(&mut session, "two");
            drop(session);
            let original = log(&path);
            assert!(read(&path).is_err(), "{corrupt}");
            load_error(&path);
            assert_eq!(log(&path), original);
        }
        // An answer needs a question.
        let (_tmp, path, mut session) = fresh();
        let answer =
            json!({"type":"message","message":{"role":"assistant","content":"outside a turn"}});
        assert!(!write(&mut session, answer));
        drop(session);
        assert_eq!(load_error(&path).name(), "InvalidRecord");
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

    #[test]
    fn older_formats_are_rejected_not_migrated_and_change_no_byte_file_or_marker() {
        let (_tmp, path, session) = fresh();
        drop(session);
        Directory::create(&path.join("agents")).unwrap();
        let child = path.join("agents/w");
        drop(start(&child));
        let parent = log(&path);
        for version in [1, 8, 9, 11, 12, 13] {
            fs::write(path.join(LOG), format!("{}\n", header_line(version))).unwrap();
            let error = load_error(&path);
            assert_eq!(error.name(), "UnsupportedVersion");
            assert!(
                error
                    .facts()
                    .contains(&Fact::Detail("found", version.to_string()))
            );
            assert!(
                error
                    .facts()
                    .contains(&Fact::Detail("expected", VERSION.to_string()))
            );
            assert!(error.report(false).contains("previous lh build"));
        }
        fs::write(path.join(LOG), &parent).unwrap();
        for version in [12, 13, 16, VERSION + 1] {
            fs::write(
                child.join(LOG),
                format!("{}\n{{\"type\":\"mess", header_line(version)),
            )
            .unwrap();
            let before = tree(&child);
            assert_eq!(load_error(&child).name(), "UnsupportedVersion");
            let mut existing = Session::existing(&child).unwrap();
            assert_eq!(
                existing.load(&flag()).unwrap_err().name(),
                "UnsupportedVersion"
            );
            drop(existing);
            checked(&child, 0);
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
    fn a_recorded_launcher_is_bounded_and_never_empty() {
        let (_tmp, _, mut session) = fresh();
        turn(&mut session, "one");
        let settings = |shell: Value| json!({"type":"settings","name":null,"profile":"fixture","effort":null,"shell":shell});
        for invalid in [
            json!([]),
            json!([""]),
            json!(["bad\0program"]),
            json!(["/bin/sh", "a\0b"]),
            json!("/bin/sh"),
            json!(["/bin/sh", "a".repeat(lh_core::argv::LAUNCHER_LIMIT)]),
        ] {
            assert!(!write(&mut session, settings(invalid.clone())), "{invalid}");
        }
        // No launcher at all is no override: the header's stays in effect.
        assert!(write(&mut session, settings(json!(null))));
        // The bound is the whole argv: just under it fits.
        let fits = format!(
            "/bin/sh{}",
            "a".repeat(lh_core::argv::LAUNCHER_LIMIT - "/bin/sh".len())
        );
        assert!(write(&mut session, settings(json!([fits]))));
        assert!(write(&mut session, settings(json!(["/bin/sh", "-c"]))));
    }

    #[test]
    fn the_saved_launcher_is_required_has_unambiguous_program_paths_and_counts_toward_the_limit() {
        let mut value = header_line(VERSION);
        let parse = |value: &Value| parse_header(&serde_json::to_vec(value).unwrap());
        for shell in [json!(["ssh", "-T", "box"]), json!(["/bin/sh", "-c"])] {
            value["shell"] = shell.clone();
            let parsed = parse(&value).unwrap();
            assert_eq!(serde_json::to_value(parsed.shell).unwrap(), shell);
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
            value["shell"] = invalid.clone();
            assert!(parse(&value).is_err(), "{invalid}");
        }
        // No record names a directory: a header that still has one is unknown.
        value["shell"] = json!(["/bin/sh", "-c"]);
        value["cwd"] = json!("/srv/project");
        assert!(parse(&value).is_err());
        value.as_object_mut().unwrap().remove("cwd");
        value.as_object_mut().unwrap().remove("shell");
        assert!(parse(&value).is_err());

        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let tmp = tempdir();
        let (mut session, _) = Session::open(&tmp.path().join("invalid")).unwrap();
        let mut invalid = header();
        invalid.shell.program = OsString::from_vec(b"/bad/\xff".to_vec()).into();
        let error = session.start(invalid, frame()).unwrap_err();
        assert_eq!(error.name(), "InvalidArgv");
        assert_eq!(error.facts(), [Fact::Field("shell")]);
        assert_eq!(session.journal.log.metadata().unwrap().len(), 0);
        assert!(session.history.header().is_none());
        // A shell holds at most `LAUNCHER_LIMIT` bytes.
        let limit = lh_core::argv::LAUNCHER_LIMIT;
        let saved = header();
        let room = limit - saved.shell.bytes();
        for bytes in [room, room + 1] {
            let mut saved = saved.clone();
            saved.shell.args.push("a".repeat(bytes));
            let (mut session, _) = Session::open(&tmp.path().join(bytes.to_string())).unwrap();
            let result = session.start(saved.clone(), frame());
            if bytes == room {
                result.unwrap();
                assert_eq!(session.history.header(), Some(&saved));
                assert_eq!(recorded(session.journal.dir.path()).unwrap().0, saved);
            } else {
                assert_eq!(result.unwrap_err().name(), "InvalidArgv");
                assert_eq!(session.journal.log.metadata().unwrap().len(), 0);
            }
        }
    }

    #[test]
    fn a_frame_comes_first_and_the_newest_one_makes_the_system_message() {
        let (_tmp, path, mut session) = fresh();
        let first = log(&path);
        let lines = lines(&first);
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
        fs::write(path.join(LOG), [lines[0], &settings, b"\n"].concat()).unwrap();
        assert_eq!(load_error(&path).name(), "InvalidRecord");
    }

    #[test]
    fn combined_edit_byte_prefixes_keep_instructions_and_messages_atomic() {
        let tmp = tempdir();
        let path = tmp.path().join("session");
        let (mut session, created) = Session::open(&path).unwrap();
        assert!(created);
        let old = Frame {
            instructions: "old instructions\n".into(),
            ..frame()
        };
        session.start(header(), old).unwrap();
        text(&mut session, Role::User, "old question");
        text(&mut session, Role::Assistant, "old answer");
        let before = session.bytes();
        let new = |role, text: &str| Entry::New(Box::new(Message::text(role, text.into())));
        session
            .append(Record::Edit {
                kind: lh_core::record::EditKind::Manual,
                tokens: None,
                frame: Some(Frame {
                    instructions: "new instructions\n".into(),
                    ..frame()
                }),
                messages: vec![
                    Entry::Keep(session.history.sources[0]),
                    new(Role::User, "new question é"),
                    new(Role::Assistant, "new answer"),
                ],
            })
            .unwrap();
        let end = session.bytes();
        drop(session);

        let bytes = log(&path);
        assert_eq!(bytes.len() as u64, end);
        assert!(bytes.len() <= 2048);
        let edit = &bytes[before as usize..];
        assert!(edit.len() <= 1024); // At most 1025 byte-prefix cases.
        assert_eq!(edit.last(), Some(&b'\n'));
        assert_eq!(edit.iter().filter(|&&byte| byte == b'\n').count(), 1);

        // Literal expectations, independent of the writer's live fold/system helper.
        let messages = |texts: [&str; 3]| {
            let roles = [Role::System, Role::User, Role::Assistant];
            roles
                .into_iter()
                .zip(texts)
                .map(|(role, text)| Message::text(role, text.into()))
                .collect::<Vec<_>>()
        };
        let old_messages = messages(["old instructions", "old question", "old answer"]);
        let new_messages = messages(["new instructions", "new question é", "new answer"]);
        let log = fs::OpenOptions::new()
            .write(true)
            .open(path.join(LOG))
            .unwrap();
        // Reuse one fixture, truncating backwards without repeated setup or syncs.
        // Includes complete JSON missing its newline and a cut inside UTF-8.
        for cut in (before..=end).rev() {
            log.set_len(cut).unwrap();
            let mut reopened = Session::existing(&path).unwrap();
            reopened.load(&flag()).unwrap();
            let (instructions, messages, applied) = if cut == end {
                ("new instructions\n", &new_messages, end)
            } else {
                ("old instructions\n", &old_messages, before)
            };
            let at = format!("at byte {cut} of {before}..={end}");
            let history = &reopened.history;
            assert_eq!(
                history.frame.as_ref().unwrap().instructions,
                instructions,
                "frame {at}"
            );
            assert_eq!(&history.messages, messages, "messages {at}");
            assert_eq!(history.torn, cut > before && cut < end, "torn {at}");
            assert_eq!(reopened.bytes(), applied, "applied end {at}");
        }
    }

    fn acceptance(input: u64, id: u64, text: &str) -> Record {
        Record::Accepted {
            input,
            client: "0123456789abcdef".into(),
            id,
            text: text.into(),
            at_ms: 0,
            origin: lh_core::record::InputOrigin::View,
        }
    }
    fn pending_inputs(history: &History) -> Vec<(u64, bool)> {
        history
            .inputs
            .pending()
            .map(|p| (p.input, p.fenced))
            .collect()
    }
    fn user_input(input: u64, text: &str) -> Record {
        Record::Message {
            message: Message::text(Role::User, text.into()),
            input: Some(input),
        }
    }
    /// A process kill cannot distinguish readable from durable. Explicitly
    /// discard the unsynced suffix at the journal seam at every boundary.
    #[test]
    fn crash_prefixes_preserve_input_fences_and_all_possibly_issued_slots() {
        for crash in 0..=12 {
            let (_tmp, path, mut s) = fresh();
            let mut step = 0;
            let mut expected = (Vec::<(u64, bool)>::new(), 0, 0, false);
            macro_rules! point {
                ($pending:expr, $slots:expr, $calls:expr, $open:expr) => {{
                    if step == crash {
                        expected = ($pending, $slots, $calls, $open);
                    }
                    step += 1;
                    step <= crash
                }};
            }
            // At each selected point leave the rest unwritten; the expected
            // state below describes the last successful sync, not RAM.
            let mut go = point!(vec![], 0, 0, false);
            if go {
                s.append_with(acceptance(1, 1, "first"), Sync::Later)
                    .unwrap();
                go = point!(vec![], 0, 0, false);
            }
            if go {
                s.append(started(1, &[1])).unwrap();
                go = point!(vec![(1, true)], 0, 0, true);
            }
            if go {
                s.append_with(user_input(1, "first"), Sync::Later).unwrap();
                go = point!(vec![(1, true)], 0, 0, true);
            }
            if go {
                s.journal.fence(Fence::Inputs).unwrap();
                go = point!(vec![], 0, 0, true);
            }
            if go {
                s.append(acceptance(2, 2, "pending")).unwrap();
                go = point!(vec![(2, false)], 0, 0, true);
            }
            if go {
                let mut assistant = Message::text(Role::Assistant, String::new());
                for id in ["one", "two"] {
                    assistant
                        .tool_calls
                        .push(Call::shell(id.into(), r#"{"command":"true"}"#.into()));
                }
                message(&mut s, assistant);
                for id in ["one", "two"] {
                    issued(&mut s, id, "true");
                }
                go = point!(vec![(2, false)], 0, 0, true);
            }
            if go {
                s.sync_decisions().unwrap();
                go = point!(vec![(2, false)], 2, 2, true);
            }
            if go {
                for (number, id) in ["one", "two"].into_iter().enumerate() {
                    s.journal.dir.file(&artifact(number), Open::New).unwrap();
                    let interrupted = json!({"status":"interrupted", "artifact": artifact(number)});
                    assert!(result(&mut s, id, interrupted));
                }
                go = point!(vec![(2, false)], 2, 2, true);
            }
            if go {
                s.append(completed()).unwrap();
                go = point!(vec![(2, false)], 2, 0, false);
            }
            if go {
                s.append(Record::Acked { inputs: vec![2] }).unwrap();
                go = point!(vec![], 2, 0, false);
            }
            if go {
                s.append(Record::Warm(warm())).unwrap();
                go = point!(vec![], 2, 0, false);
            }
            // Flush-only metadata after Warm cannot move the durable boundary.
            if go {
                s.append(settings("later")).unwrap();
                let _ = point!(vec![], 2, 0, false);
            }
            let durable = s.journal.durable_end();
            s.journal.log.set_len(durable).unwrap();
            drop(s);
            let h = read(&path).unwrap();
            let state = (
                pending_inputs(&h),
                h.tool_index,
                h.transcript.pending().len(),
                h.open,
            );
            assert_eq!(state, expected, "crash point {crash}");
            if expected.2 == 2 {
                assert_eq!(h.call_artifact("one"), Some(0));
                assert_eq!(h.call_artifact("two"), Some(1));
            }
        }
    }

    #[test]
    fn explicit_input_fences_fault_on_sync_failure_and_never_advance_durable_end() {
        for kind in [
            "accepted", "started", "inputs", "acked", "policy", "done", "warm",
        ] {
            let tmp = tempdir();
            let path = tmp.path().join(kind);
            let mut s = start(&path);
            s.append(acceptance(1, 1, "one")).unwrap();
            s.append(started(1, &[1])).unwrap();
            let durable = s.journal.durable_end();
            fault::plant(&path, kind);
            let result = match kind {
                "accepted" => s.append(acceptance(2, 2, "two")),
                "started" => {
                    s.append_with(acceptance(2, 2, "two"), Sync::Later).unwrap();
                    s.append(started(2, &[2]))
                }
                "acked" => s.append(Record::Acked { inputs: vec![1] }),
                "done" => s.append(completed()),
                "warm" => s.append(Record::Warm(warm())),
                "policy" => {
                    s.append(settings("later")).unwrap();
                    s.sync_decisions()
                }
                _ => {
                    s.append(user_input(1, "one")).unwrap();
                    s.journal.fence(Fence::Inputs)
                }
            };
            assert!(result.is_err(), "{kind}");
            assert!(s.journal.failed, "{kind}");
            assert_eq!(s.journal.durable_end(), durable, "{kind}");
            assert_eq!(
                s.append(settings("no-followup")).unwrap_err().name(),
                "LogFailed"
            );
            s.journal.log.set_len(durable).unwrap();
            drop(s);
            assert_eq!(pending_inputs(&read(&path).unwrap()), [(1, true)]);
        }
    }

    #[test]
    fn stalled_input_sync_does_not_publish_or_allow_a_competing_writer() {
        use std::sync::mpsc::channel;
        let (_tmp, path, mut s) = fresh();
        let durable = s.journal.durable_end();
        let (began, release) = fault::stall(&path, "accepted");
        let (published, receipt) = channel();
        let worker = std::thread::spawn(move || {
            let result = s.append(acceptance(1, 1, "one"));
            published.send(result).unwrap();
            s
        });
        began.recv_timeout(lh_testkit::HANG).unwrap();
        assert!(
            receipt.try_recv().is_err(),
            "readable acceptance is not a receipt"
        );
        assert_eq!(
            Session::existing(&path).err().unwrap().name(),
            "SessionBusy"
        );
        release.send(()).unwrap();
        receipt.recv_timeout(lh_testkit::HANG).unwrap().unwrap();
        let s = worker.join().unwrap();
        assert!(s.journal.durable_end() > durable);
        assert_eq!(s.journal.durable_end(), s.bytes());
    }

    /// Real lines cross BOTH old thresholds; no synthetic length counters.
    #[test]
    fn valid_logs_cross_old_size_and_count_caps_and_still_append() {
        let (_tmp, path, mut s) = fresh();
        let large = Frame {
            instructions: "x".repeat(4_096),
            ..frame()
        };
        for _ in 0..16_400 {
            s.append(Record::Frame(large.clone())).unwrap();
        }
        assert!(s.bytes() > 64 * 1024 * 1024);
        let end = s.bytes();
        drop(s);
        let mut s = Session::existing(&path).unwrap();
        s.load(&flag()).unwrap();
        assert_eq!(s.bytes(), end);
        assert_eq!(
            s.journal.loaded_bytes(),
            end,
            "H4: actual reads visit every byte once"
        );
        s.release();
        assert!(s.acquire(&flag()).unwrap());
        assert_eq!(
            s.journal.loaded_bytes(),
            end,
            "unchanged reacquire does not replay"
        );
        s.append(settings("after-old-limits")).unwrap();
        assert!(s.bytes() > end);
        drop(s);
        assert_eq!(
            read(&path).unwrap().settings.unwrap().profile,
            "after-old-limits"
        );
    }

    #[test]
    fn turns_are_counted_and_their_attempts_and_end_belong_to_one() {
        let (_tmp, path, mut session) = fresh();
        let Record::Settings(fixture) = settings("fixture") else {
            unreachable!()
        };
        session.append(Record::Settings(fixture.clone())).unwrap();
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
        // Only a turn takes attempts and an end.
        assert!(session.append(attempt(None, Some(usage))).is_err());
        assert!(session.append(completed()).is_err());
        session.append(started(1, &[])).unwrap();
        // A failed attempt keeps the usage that arrived before it failed.
        session
            .append(attempt(Some("Cancelled"), Some(usage)))
            .unwrap();
        session.append(attempt(None, Some(usage))).unwrap();
        session
            .append(Record::done(&Ok(Outcome::Completed), 5))
            .unwrap();
        assert!(session.append(completed()).is_err());
        // A crash may leave a turn without an end; the next goes on.
        session.append(started(1, &[])).unwrap();
        session.append(attempt(Some("Broken"), None)).unwrap();
        drop(session);
        let mut session = reopen(&path);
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
        session.append(started(1, &[])).unwrap();
        session
            .append(Record::done(&Err(Error::new(Error::CANCELLED)), 5))
            .unwrap();
        assert!(!session.history.open);
    }

    #[test]
    fn trace_metadata_is_strict_bounded_and_does_not_change_the_conversation() {
        let (_tmp, path, mut session) = fresh();
        let trace: Trace = serde_json::from_value(json!({
            "build":{"version":"fixture","revision":null,"dirty":null},
            "cost":{"input_usd_per_million":1.0,"output_usd_per_million":2.0,
                "above":{"tokens":1,"input_usd_per_million":3.0,"output_usd_per_million":4.0}},
            "retry_budget_s":2,"idle_timeout_s":60,"command_timeout_s":30,
            "command_output_bytes":1024,"max_running_agents":16,
            "compact_threshold":100000,"origin":null
        }))
        .unwrap();
        let record = || Record::Trace(trace.clone());
        let mut retries = trace.clone();
        retries.retry_budget_s.0 = 1801;
        let mut tier = trace.clone();
        tier.cost.as_mut().unwrap().above.as_mut().unwrap().tokens = lh_core::json::Int(0);
        assert!(
            session.append(record()).is_err(),
            "metadata needs an open turn"
        );
        session.append(started(1, &[])).unwrap();
        let messages = serde_json::to_vec(&session.history.messages).unwrap();
        let frame = session.history.frame.clone();
        let bytes = session.bytes();
        let source = log(&path);
        assert!(session.append(Record::Trace(retries.clone())).is_err());
        assert_eq!(session.bytes(), bytes, "invalid metadata changes nothing");
        assert!(session.append(Record::Trace(tier)).is_err());
        assert_eq!(session.bytes(), bytes, "invalid tier changes nothing");
        assert_eq!(log(&path), source);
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
        assert!(session.append(Record::Trace(retries)).is_err());
        assert_eq!(session.bytes(), after, "invalid metadata changes nothing");
        assert_eq!(
            serde_json::to_vec(&session.history.messages).unwrap(),
            messages
        );
        assert_eq!(session.history.frame, frame);
        assert_eq!(session.history.usage.prompt, 0);
        session.append(completed()).unwrap();
        session.append(started(2, &[])).unwrap();
        session.append(record()).unwrap();
        drop(session);
        let unchanged = |history: &History| {
            assert_eq!(history.frame, frame);
            assert_eq!(serde_json::to_vec(&history.messages).unwrap(), messages);
        };
        let history = read(&path).unwrap();
        assert_eq!(history.turns, 2);
        unchanged(&history);
        assert!(history.open, "a traced turn can remain open after a crash");
        let mut session = reopen(&path);
        let before = log(&path);
        assert!(
            session.append(record()).is_err(),
            "replay remembers the trace"
        );
        assert_eq!(log(&path), before);
        // A resumed invocation starts a new turn even after an open crashed one.
        session.append(started(3, &[])).unwrap();
        session.append(record()).unwrap();
        drop(session);
        let history = read(&path).unwrap();
        assert_eq!((history.turns, history.open), (3, true));
        unchanged(&history);
        let original = serde_json::to_value(trace).unwrap();
        for (field, value) in [
            ("retry_budget_s", json!(1801)),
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
        let (_tmp, path, mut session) = fresh();
        let child = |name: &str, profile: &str| Record::Child {
            dispatch: None,
            name: name.into(),
            profile: profile.into(),
        };
        session.append(child("w", "worker")).unwrap();
        session.append(child("w", "worker")).unwrap();
        assert!(session.append(child("w", "other")).is_err());
        assert!(session.append(child("../w", "worker")).is_err());
        drop(session);
        let expected = Child {
            profile: "worker".into(),
            sent: 2,
        };
        assert_eq!(reopen(&path).history.children["w"], expected);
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
    fn failed_directory_creation_fences_are_retried_before_initialization() {
        for kind in ["create-directory", "create-parent"] {
            let tmp = tempdir();
            let path = tmp.path().join("session");
            // The first failure leaves an existing empty log. The second failure
            // must still hit the SAME directory fence, before initialization.
            for attempt in 0..2 {
                fault::plant(&path, kind);
                let error = Session::open(&path)
                    .err()
                    .expect("creation fence must fail");
                assert!(
                    error.facts().contains(&Fact::Os(libc::EIO)),
                    "{kind}: {error:?}"
                );
                assert!(
                    fault::take(&path, kind).is_none(),
                    "hook unused on attempt {attempt}"
                );
                assert!(log(&path).is_empty(), "no initialization before {kind}");
            }
            let (mut session, created) = Session::open(&path).unwrap();
            assert!(created, "retry still initializes the existing empty log");
            session.start(header(), frame()).unwrap();
            session
                .append(acceptance(1, 1, "whole\naccepted input"))
                .unwrap();
            assert_eq!(session.bytes(), session.journal.durable_end());
            let original = log(&path);
            drop(session);
            let reopened = reopen(&path);
            let pending = reopened.history.inputs.pending().collect::<Vec<_>>();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].input, 1);
            assert_eq!(pending[0].text.as_ref(), "whole\naccepted input");
            assert_eq!(log(&path), original);
        }
    }

    #[test]
    fn nonempty_open_skips_creation_fences_without_mutation_or_releasing_flock() {
        let (_tmp, path, mut session) = fresh();
        session
            .append(acceptance(1, 1, "existing accepted input"))
            .unwrap();
        let original = log(&path);
        drop(session);
        for kind in ["create-directory", "create-parent"] {
            fault::plant(&path, kind);
        }
        let mut existing = reopen(&path);
        assert_eq!(log(&path), original);
        assert_eq!(existing.bytes(), existing.journal.durable_end());
        let other = existing.journal.dir.file(LOG, Open::Write).unwrap();
        assert!(
            !file::lock(&other).unwrap(),
            "the existing journal still holds flock"
        );
        for kind in ["create-directory", "create-parent"] {
            assert!(matches!(
                fault::take(&path, kind),
                Some(fault::Planted::Fail)
            ));
        }
        existing.release();
        assert!(file::lock(&other).unwrap());
        file::unlock(&other);
    }

    #[test]
    fn empty_logs_start_over_and_interrupted_headers_are_not_continuable() {
        let tmp = tempdir();
        let path = tmp.path().join("session");
        drop(Session::open(&path).unwrap());
        // Readers see no session yet; the next writer starts one.
        assert_eq!(read(&path).err().unwrap().name(), Error::FILE_NOT_FOUND);
        assert!(Session::open(&path).unwrap().1);
        fs::write(path.join(LOG), b"{\"type\":\"session\"").unwrap();
        assert_eq!(load_error(&path).name(), "IncompleteRecord");
        assert_eq!(log(&path), b"{\"type\":\"session\"");
    }

    #[test]
    fn reopening_never_follows_links_or_relaxes_permissions() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let (tmp, path, mut session) = fresh();
        turn(&mut session, "one");
        drop(session);
        let original = log(&path);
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
        assert_eq!(log(&path), original);
    }

    #[test]
    fn header_only_read_and_bounded_inventory_are_newest_first() {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        let tmp = tempdir();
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
            let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(modified);
            log.set_modified(at).unwrap();
        }
        let (_, settings) = recorded(&tmp.path().join("newer")).unwrap();
        assert_eq!(settings.unwrap().profile, "elsewhere");
        let listed = inventory(tmp.path(), 1).unwrap();
        assert_eq!(listed.entries.len(), 1);
        assert_eq!(listed.entries[0].id, "newer");
        let named = listed.entries[0].settings.as_ref().unwrap();
        assert_eq!(named.name.as_deref(), Some("parser"));
        assert_eq!((listed.hidden, listed.unavailable), (1, 0));
        // Directories without a session record are counted, never listed.
        let mkdir = |path: &Path| fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        mkdir(&tmp.path().join("broken"));
        let listed = inventory(tmp.path(), 8).unwrap();
        assert_eq!(
            (listed.entries.len(), listed.hidden, listed.unavailable),
            (2, 0, 1)
        );
        // A first record that is not a session header is not a resumable header.
        let not_a_session = tmp.path().join("not-a-session");
        mkdir(&not_a_session);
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
        assert_eq!(inventory(tmp.path(), 8).unwrap().unavailable, 2);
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
            let skip = lh_core::policy::skip_reason(p.decision, p.approval);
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
            _ => Some("true".into()),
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
                    "cost":null,"retry_budget_s":2,"idle_timeout_s":60,"command_timeout_s":30,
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
                        ("retry_budget_s", json!(1801)),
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
                    "total_ms":5,"ended_unix_ms":0,"by_phase":{"queued":5}})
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
                    let name = artifact(
                        history.call_artifact(&id).unwrap_or(history.tool_index)
                            + rng.chance(10) as usize,
                    );
                    let _ = session.journal.dir.file(&name, Open::New);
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
                let mut messages: Vec<_> = history.sources[..kept]
                    .iter()
                    .copied()
                    .map(Entry::Keep)
                    .collect();
                if rng.chance(50) {
                    let prompt = Message::text(Role::User, "new".into());
                    messages.push(Entry::New(Box::new(prompt)));
                }
                serde_json::to_value(Record::Edit {
                    kind: lh_core::record::EditKind::Manual,
                    tokens: None,
                    frame: None,
                    messages,
                })
                .unwrap()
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
            let before = (snapshot(&session.history), log(path));
            let taken = takes(&mut session, record.clone());
            let after = (snapshot(&session.history), log(path));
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
            let tmp = tempdir();
            let path = tmp.path().join("session");
            let snapshots = conversation(rng, &path);
            let bytes = log(&path);
            let ends: Vec<usize> = (1..=bytes.len())
                .filter(|&n| bytes[n - 1] == b'\n')
                .collect();
            // A session starts with its header and its frame.
            assert_eq!(ends.len(), snapshots.len() + 1);
            for (&end, expected) in ends[1..].iter().zip(&snapshots) {
                fs::write(path.join(LOG), &bytes[..end]).unwrap();
                assert!(read(&path).ok().map(|h| snapshot(&h)).as_ref() == Some(expected));
            }
            // A crash mid-write leaves a log cut at any byte.
            let cut = rng.below(bytes.len());
            let whole = ends.iter().filter(|&&end| end <= cut).count();
            fs::write(path.join(LOG), &bytes[..cut]).unwrap();
            let loaded = read(&path);
            // Cut to nothing, there is no session yet: the next writer
            // starts one.
            if cut == 0 {
                assert_eq!(loaded.err().unwrap().name(), Error::FILE_NOT_FOUND);
                assert!(Session::open(&path).unwrap().1);
                return;
            }
            if whole == 0 {
                assert_eq!(loaded.err().unwrap().name(), "IncompleteRecord");
                assert_eq!(write_once(&path).err().unwrap().name(), "IncompleteRecord");
                assert_eq!(log(&path), &bytes[..cut]);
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
            assert_eq!(log(&path), &bytes[..cut]);
            write_once(&path).unwrap();
            assert_eq!(
                fs::read(path.join("damaged-1.jsonl")).unwrap(),
                &bytes[..cut]
            );
            let kept = log(&path);
            let line = serde_json::to_vec(&settings("fixture")).unwrap();
            assert_eq!(kept, [&bytes[..ends[whole - 1]], &line, b"\n"].concat());
            assert!(!read(&path).unwrap().torn);
        });
    }

    #[test]
    fn damaged_logs_load_or_fail_by_name_and_never_panic() {
        fuzz!(100, |rng| {
            let tmp = tempdir();
            let path = tmp.path().join("session");
            conversation(rng, &path);
            let damaged = rng.mutate(&log(&path));
            fs::write(path.join(LOG), &damaged).unwrap();
            match read(&path) {
                Ok(history) => {
                    assert_eq!(log(&path), damaged);
                    // A log cut before its first frame refuses the write.
                    if write_once(&path).is_err() {
                        assert_eq!(log(&path), damaged);
                        assert!(!path.join("damaged-1.jsonl").exists());
                        return;
                    }
                    let saved = fs::read(path.join("damaged-1.jsonl")).ok();
                    assert_eq!(saved.is_some(), history.torn);
                    assert!(saved.is_none_or(|saved| saved == damaged));
                    // What is left is whole lines of the damaged log, and loads.
                    let line = serde_json::to_vec(&settings("fixture")).unwrap();
                    let kept = log(&path);
                    let whole = &kept[..kept.len() - line.len() - 1];
                    assert!(damaged.starts_with(whole) && kept.ends_with(b"\n"));
                    assert!(!read(&path).unwrap().torn);
                }
                Err(error) => {
                    assert!(!error.name().is_empty());
                    assert!(write_once(&path).is_err());
                    assert_eq!(log(&path), damaged);
                }
            }
        });
    }
}

#[cfg(test)]
mod typed_count_tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    #[test]
    fn counts_durable_typed_records_not_accepted_harness_edited_or_appended_during_the_read() {
        let dir = lh_testkit::tempdir();
        let mut bytes = Vec::new();
        for line in [
            json!({"type":"session", "version":crate::session::VERSION, "shell":["/bin/sh","-c"], "created_ms":0}),
            json!({"type":"accepted", "input":1, "client":"hidden-client", "id":1, "text":"not delivered", "at_ms":0}),
            json!({"type":"message", "message":{"role":"user","content":"first é"}}),
            json!({"type":"message", "message":{"role":"assistant","content":"harness", "prompt":"checkpoint"}}),
            json!({"type":"message", "message":{"role":"assistant","content":"reply"}}),
            json!({"type":"message", "message":{"role":"user","content":"second 😀"}}),
            json!({"type":"edit", "kind":"manual", "messages":[]}),
        ] {
            bytes.extend(serde_json::to_vec(&line).unwrap());
            bytes.push(b'\n');
        }
        let path = dir.path().join(LOG);
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(typed_since(dir.path(), 0).unwrap(), 2);
        assert_eq!(typed_since(dir.path(), bytes.len() as u64).unwrap(), 0);
        for at in (1..bytes.len()).filter(|&at| bytes[at - 1] != b'\n') {
            let error = typed_since(dir.path(), at as u64).unwrap_err();
            assert_eq!(error.name(), "InvalidRecordBoundary");
        }
        // An append during the read is outside the captured end.
        struct Append {
            log: File,
            path: PathBuf,
            once: bool,
        }
        impl Read for Append {
            fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
                if !self.once {
                    self.once = true;
                    let mut out = std::fs::OpenOptions::new().append(true).open(&self.path)?;
                    out.write_all(b"{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"later\"}}\n")?;
                }
                self.log.read(bytes)
            }
        }
        let input = Append {
            log: File::open(&path).unwrap(),
            path: path.clone(),
            once: false,
        };
        let mut input = BufReader::new(input.take(bytes.len() as u64));
        assert_eq!(typed_lines(&mut input, 0).unwrap(), 2);
        assert_eq!(typed_since(dir.path(), 0).unwrap(), 3);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(br#"{"type":"message","message":{bad"#)
            .unwrap();
        assert_eq!(
            typed_since(dir.path(), 0).unwrap(),
            3,
            "only a torn final line is ignored"
        );
        file.write_all(b"\n").unwrap();
        assert!(
            typed_since(dir.path(), 0).is_err(),
            "malformed complete records cannot be bridged"
        );
    }
}
