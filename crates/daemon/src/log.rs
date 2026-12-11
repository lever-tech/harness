//! One session's log on disk: a JSON record per line, appended by the one
//! process that holds the file's lock, and never rewritten.
use lh_core::error::{Error, Fact, Result};
use lh_host::file::{self, Directory, Locked, Open};
use lh_session::record::{Record, Seq};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
    os::unix::fs::FileExt,
    path::PathBuf,
};

/// The log's name in its session's directory.
pub const NAME: &str = "log.jsonl";

/// The log of a session nothing was sent to: no session until a record is.
pub const DRAFT: &str = "log.draft";

/// Bytes of one record's line.
pub const RECORD_LIMIT: usize = crate::transport::RECORD_LIMIT;

pub struct Log {
    /// The locked file, until the session gives it up on leaving: what a
    /// session still holds is what a start of it again cannot take.
    file: Option<Locked>,
    /// The session's directory, kept to promote a draft.
    path: PathBuf,
    /// The file is `DRAFT` until the session's first record.
    draft: bool,
    /// Promote to `NAME` after the next sync, when what is written is on
    /// disk: a crash then leaves a session with a message, never an empty
    /// session.
    promote: bool,
    /// Where each record's line begins, then where the log ends.
    offsets: Vec<u64>,
    /// Appended since the last sync.
    dirty: bool,
}

impl Log {
    /// A new log in `dir`, which must not hold one yet.
    pub fn create(dir: &Directory) -> Result<Self> {
        Self::create_named(dir, NAME, false)
    }

    /// A new log for a session nothing was sent to: it is a draft until
    /// its first record.
    pub fn draft(dir: &Directory) -> Result<Self> {
        Self::create_named(dir, DRAFT, true)
    }

    fn create_named(dir: &Directory, name: &str, draft: bool) -> Result<Self> {
        let file = dir.file(name, Open::New)?;
        let file = lock(file)?;
        dir.sync()?;

        Ok(Self {
            file: Some(file),
            path: dir.path().to_owned(),
            draft,
            promote: false,
            offsets: vec![0],
            dirty: false,
        })
    }

    /// An existing log and its records. A last line without its newline is
    /// a write the process did not survive: it is cut off, since nobody was
    /// told of it. Any other line that is no record fails the open.
    pub fn open(dir: &Directory) -> Result<(Self, Vec<Record>)> {
        Self::open_named(dir, NAME, false)
    }

    /// The draft of a session nothing was sent to, and its records.
    pub fn open_draft(dir: &Directory) -> Result<(Self, Vec<Record>)> {
        Self::open_named(dir, DRAFT, true)
    }

    fn open_named(dir: &Directory, name: &str, draft: bool) -> Result<(Self, Vec<Record>)> {
        let file = dir.file(name, Open::Write)?;
        let file = lock(file)?;

        let mut records = Vec::new();
        let mut offsets = vec![0];
        let end = parse(&file, |seq, record, end| {
            // A foreign header owns even its torn tail. Validate it with
            // the session fold before repairing or sweeping anything.
            if seq == 0 {
                lh_session::fold::State::default().apply(&record)?;
            }

            records.push(record);
            offsets.push(end);
            Ok(())
        })?;

        file.set_len(end)?;
        lh_host::objects::Objects::open(dir.path())?.sweep()?;

        let log = Self {
            file: Some(file),
            path: dir.path().to_owned(),
            draft,
            promote: false,
            offsets,
            dirty: false,
        };
        Ok((log, records))
    }

    /// Whether the session has no record yet: only its draft exists.
    /// The session's directory, as a handle to what stands beside the log:
    /// the draft a person typed and no prompt took.
    pub fn dir(&self) -> Result<Directory> {
        Directory::open(&self.path)
    }

    pub fn is_draft(&self) -> bool {
        self.draft
    }

    /// Gives the file back: a session that leaves is one whoever holds its
    /// mail can start again, and what it wrote is on disk already, since every
    /// input that writes is synced as it ends.
    pub fn close(&mut self) {
        // Every input that writes is synced as it ends, so a record still
        // waiting here is one nobody would write: the file goes back with
        // the session's last word on disk, not in this process.
        debug_assert!(!self.dirty, "a log lets its file go synced");
        self.file = None;
        // Nothing is left to promote: the rename a draft waits for is the
        // file it still holds, and a closed log holds none.
        self.promote = false;
    }

    /// The file while the log holds it.
    fn held(&self) -> Result<&Locked> {
        self.file.as_ref().ok_or_else(|| Error::new("LogClosed"))
    }

    /// Makes the next sync rename the draft to the session's log.
    pub fn promote(&mut self) {
        self.promote = true;
    }

    /// How many records the log holds: the number the next one gets.
    pub fn len(&self) -> Seq {
        self.offsets.len() as Seq - 1
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Writes the record's line. It is on disk after the next `sync`.
    pub fn append(&mut self, record: &Record) -> Result<Seq> {
        let mut line = serde_json::to_vec(record)?;
        line.push(b'\n');

        if line.len() > RECORD_LIMIT {
            return Err(Error::new("RecordLimit"));
        }
        let end = self.offsets[self.offsets.len() - 1];
        self.held()?.write_all_at(&line, end)?;

        let seq = self.len();
        self.offsets.push(end + line.len() as u64);
        self.dirty = true;

        Ok(seq)
    }

    pub fn sync(&mut self) -> Result<()> {
        // A closed log writes nothing, and renames nothing: what it holds is
        // on disk already, and a sync of it is a caller that has lost it.
        self.held()?;

        if self.dirty {
            file::sync(self.held()?)?;
            self.dirty = false;
        }

        if self.promote {
            let dir = Directory::open(&self.path)?;
            dir.rename(DRAFT, NAME)?;
            dir.sync()?;

            self.draft = false;
            self.promote = false;
        }
        Ok(())
    }

    /// Up to `limit` records ending at `before`, bounded by `max_bytes`.
    /// Always takes at least one record when `before > 0` and `limit > 0`,
    /// checking each subsequent record's byte size before adding it so a
    /// single oversized record never causes a page to exceed `RECORD_LIMIT`.
    pub fn read_before(
        &self,
        before: Seq,
        limit: usize,
        max_bytes: usize,
    ) -> Result<(Seq, Vec<Record>)> {
        let end = (before as usize).min(self.offsets.len() - 1);
        if end == 0 || limit == 0 {
            return Ok((end as Seq, Vec::new()));
        }

        let mut start = end;
        let mut total = 0usize;
        while start > 0 && (end - start) < limit {
            let next = start - 1;
            let size = (self.offsets[start] - self.offsets[next]) as usize;
            if start < end && total.saturating_add(size) > max_bytes {
                break;
            }
            total = total.saturating_add(size);
            start = next;
        }

        let records = self.read_range(start, end)?;
        Ok((start as Seq, records))
    }

    /// Records `after..len`, if within `max_records` and `max_bytes`.
    /// Returns `Ok(None)` when `after` is out of range or exceeds either bound.
    pub fn read_after(
        &self,
        after: Seq,
        max_records: usize,
        max_bytes: usize,
    ) -> Result<Option<Vec<Record>>> {
        let len = self.offsets.len() - 1;
        let first = after as usize;
        if first > len {
            return Ok(None);
        }
        if first == len {
            return Ok(Some(Vec::new()));
        }
        if len - first > max_records {
            return Ok(None);
        }
        let byte_len = (self.offsets[len] - self.offsets[first]) as usize;
        if byte_len > max_bytes {
            return Ok(None);
        }

        self.read_range(first, len).map(Some)
    }

    fn read_range(&self, first: usize, last: usize) -> Result<Vec<Record>> {
        if first >= last {
            return Ok(Vec::new());
        }

        let mut bytes = vec![0; (self.offsets[last] - self.offsets[first]) as usize];
        self.held()?
            .read_exact_at(&mut bytes, self.offsets[first])?;

        let mut records = Vec::with_capacity(last - first);
        for line in bytes.split_inclusive(|byte| *byte == b'\n') {
            records.push(serde_json::from_slice(line)?);
        }

        Ok(records)
    }
}

/// The records of the log in `dir`, read as a stranger: without its lock,
/// so beside whoever writes it, and up to the last whole line.
pub fn read(dir: &Directory) -> Result<Vec<Record>> {
    let mut records = Vec::new();
    scan(dir, |_, record| {
        records.push(record);
        Ok(())
    })?;
    Ok(records)
}

/// Visits whole records without retaining the log or taking the writer's lock.
pub fn scan(dir: &Directory, mut each: impl FnMut(Seq, Record) -> Result<()>) -> Result<()> {
    let file = dir.file(NAME, Open::Read)?;
    parse(&file, |seq, record, _| each(seq, record))?;
    Ok(())
}

/// One bounded line parser for owners, snapshots and streaming readers; returns the last whole byte.
fn parse(file: &File, mut each: impl FnMut(Seq, Record, u64) -> Result<()>) -> Result<u64> {
    let mut seq = 0;
    let mut end = 0;
    let mut reader = BufReader::new(file);
    loop {
        let mut line = Vec::new();
        let read = (&mut reader)
            .take(RECORD_LIMIT as u64 + 1)
            .read_until(b'\n', &mut line)?;
        if read > RECORD_LIMIT {
            return Err(Error::new("RecordLimit"));
        }
        if read == 0 || line.last() != Some(&b'\n') {
            break;
        }
        let record = serde_json::from_slice(&line).map_err(|error| {
            Error::from(error).with(Fact::Detail("record", (seq + 1).to_string()))
        })?;
        end += read as u64;
        each(seq, record, end)?;
        seq += 1;
    }
    Ok(end)
}

/// One writer per log: a second owner fails here instead of interleaving.
fn lock(file: File) -> Result<Locked> {
    Locked::take(file)?.map_err(|_| Error::new("SessionBusy"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record() -> Record {
        serde_json::from_value(json!({"type": "started", "turn": 1, "at_ms": 0})).unwrap()
    }

    /// A log gives its file back once, and a caller that writes or syncs it
    /// after is told it holds nothing: the records it wrote are on disk, and
    /// nothing it says goes in behind the next holder of the session.
    #[test]
    fn a_write_after_close_is_refused() {
        let root = lh_testkit::tempdir();
        let dir = Directory::open(root.path()).unwrap();
        let mut log = Log::draft(&dir).unwrap();
        log.append(&record()).unwrap();
        log.sync().unwrap();
        log.promote();
        log.close();

        let written = log.append(&record()).unwrap_err();
        assert_eq!(written.name(), "LogClosed", "{written}");

        // A sync of a closed log is refused too, and an armed promotion goes
        // with the file: nothing is renamed by a log that holds nothing.
        let synced = log.sync().unwrap_err();
        assert_eq!(synced.name(), "LogClosed", "{synced}");
        assert!(log.is_draft(), "a closed log promoted nothing");
        assert!(!dir.path().join(NAME).exists(), "nothing was renamed");
    }
}
