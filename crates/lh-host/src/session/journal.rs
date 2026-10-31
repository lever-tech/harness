//! The writer of one session log: the file, its lock, the end offset and
//! sync. It holds no history: `Session` checks a record against its history,
//! has the journal write it, then commits it.
use super::{HISTORY_LIMIT, RECORD_COUNT_LIMIT, RECORD_LIMIT, WARM_RECORD_LIMIT, full, save};
use crate::file::{self, Directory};
use lh_core::error::{Error, Result};
use lh_core::json;
use serde::Serialize;
use std::{
    fs::File,
    io::{Seek, SeekFrom, Write},
    os::unix::fs::MetadataExt,
    time::SystemTime,
};

/// When an append must reach the disk before anyone acts on it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sync {
    /// A later sync covers it.
    Later,
    /// A turn's end.
    Done,
    /// Refresh billing, which no later `Done` may follow.
    Warm,
}
/// Where the log ends after an append.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Written {
    pub end: u64,
}

pub struct Journal {
    pub dir: Directory,
    pub(super) log: File,
    locked: bool,
    /// A write or sync failed: what the log holds past the last sync may be
    /// lost, so it takes no more until the session is opened again.
    pub failed: bool,
    /// The last line was cut short: the next write saves the log as it was
    /// and drops that line.
    pub(super) torn: bool,
    pub(super) bytes: usize,
    pub(super) records: usize,
    pub(super) warm_reserved: bool,
    pub(super) done_reserved: bool,
    /// The log's length and modification time when this journal last read
    /// or wrote it. Another, when it takes the lock again, means another
    /// writer changed the log meanwhile.
    stamp: Option<(u64, SystemTime)>,
}
impl Journal {
    /// Takes the lock of `log`, which `dir` holds.
    pub(super) fn new(dir: Directory, log: File) -> Result<Self> {
        let mut journal = Self {
            dir,
            log,
            locked: false,
            failed: false,
            torn: false,
            bytes: 0,
            records: 0,
            warm_reserved: false,
            done_reserved: false,
            stamp: None,
        };
        journal.lock()?;
        Ok(journal)
    }
    /// `busy` holds the lock for an instant to look: retry briefly so a look
    /// from another process does not fail a turn.
    pub(super) fn lock(&mut self) -> Result<()> {
        if self.locked {
            return Ok(());
        }
        let mut tries = 0;
        while !file::lock(&self.log)? {
            tries += 1;
            if tries == 5 {
                return Err(Error::new("SessionBusy"));
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        self.locked = true;
        Ok(())
    }
    /// Lets go of the lock; the next `lock` notices what another writer did
    /// meanwhile.
    pub(super) fn unlock(&mut self) {
        if std::mem::take(&mut self.locked) {
            file::unlock(&self.log);
        }
    }
    /// Whether the log is the one this journal last read or wrote.
    pub(super) fn unchanged(&self) -> Result<bool> {
        Ok(self.held() && self.stamp.is_some() && self.stamp == Some(self.stat()?))
    }
    /// Whether the session's path still names the file this journal holds:
    /// not when the session was removed, or its log replaced.
    pub(super) fn held(&self) -> bool {
        let at = std::fs::symlink_metadata(self.dir.path().join(super::LOG));
        match (at, self.log.metadata()) {
            (Ok(at), Ok(held)) => (at.dev(), at.ino()) == (held.dev(), held.ino()),
            _ => false,
        }
    }
    fn stat(&self) -> Result<(u64, SystemTime)> {
        let meta = self.log.metadata()?;
        Ok((meta.len(), meta.modified()?))
    }
    /// After reading the whole log: it ends at `bytes`, the next append goes
    /// there.
    pub(super) fn loaded(&mut self, bytes: usize, records: usize, torn: bool) -> Result<()> {
        (self.bytes, self.records, self.torn) = (bytes, records, torn);
        self.log.seek(SeekFrom::Start(bytes as u64))?;
        self.stamp = Some(self.stat()?);
        Ok(())
    }
    pub(super) fn file(&mut self) -> &mut File {
        &mut self.log
    }
    /// The length of the log as read and written so far.
    pub fn end(&self) -> u64 {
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
    /// The bytes `value` takes as a line within `limit` and the room left,
    /// without writing them.
    pub(super) fn encode(&self, value: &impl Serialize, limit: usize) -> Result<Vec<u8>> {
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
    /// Encodes `record`, lets `check` refuse it, and writes it, then syncs
    /// as `sync` says: a record that does not fit is refused as such before
    /// the history judges it. Refresh billing and the completion after it
    /// spend the bytes and slots reserved for them.
    pub fn append(
        &mut self,
        record: &impl Serialize,
        sync: Sync,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<Written> {
        let reserved = (self.warm_reserved, self.done_reserved);
        let limit = match sync {
            Sync::Warm => WARM_RECORD_LIMIT,
            Sync::Done if self.done_reserved => WARM_RECORD_LIMIT,
            _ => RECORD_LIMIT,
        };
        match sync {
            Sync::Warm => {
                self.warm_reserved = false;
                // Even an unreserved refresh must leave room for a real Done.
                self.done_reserved = true;
            }
            Sync::Done => self.done_reserved = false,
            Sync::Later => {}
        }
        let line = match self
            .encode(record, limit)
            .and_then(|line| check().map(|()| line))
        {
            Ok(line) => line,
            Err(error) => {
                (self.warm_reserved, self.done_reserved) = reserved;
                return Err(error);
            }
        };
        self.write(line)?;
        match sync {
            Sync::Warm => self.sync("warm")?,
            Sync::Done => self.sync("done")?,
            Sync::Later => {}
        }
        Ok(Written { end: self.end() })
    }
    /// A failed sync faults the log as a failed write does: what it holds
    /// past the last sync may be lost, so the session takes no more.
    pub fn sync(&mut self, _kind: &'static str) -> Result<()> {
        #[cfg(any(test, feature = "testing"))]
        match super::fault::take(self.dir.path(), _kind) {
            Some(super::fault::Planted::Fail) => {
                self.failed = true;
                return Err(std::io::Error::from_raw_os_error(libc::EIO).into());
            }
            Some(super::fault::Planted::Stall(began, wait)) => {
                let _ = began.send(());
                let _ = wait.recv();
            }
            None => {}
        }
        if let Err(error) = file::sync(&self.log) {
            self.failed = true;
            return Err(error.into());
        }
        Ok(())
    }
    /// A write that fails takes back what it wrote, best effort, so the log
    /// still loads; the session takes no more. The first write after a load
    /// that found a cut last line saves the log as `damaged-N.jsonl`, then
    /// drops that line.
    pub(super) fn write(&mut self, line: Vec<u8>) -> Result<()> {
        self.failed = true;
        if self.torn {
            save(&self.dir, &mut self.log)?;
            self.log.set_len(self.bytes as u64)?;
            file::sync(&self.log)?;
            self.log.seek(SeekFrom::Start(self.bytes as u64))?;
            self.torn = false;
        }
        if let Err(error) = self.log.write_all(&line).and_then(|()| self.log.flush()) {
            let _ = self.log.set_len(self.bytes as u64);
            return Err(error.into());
        }
        self.bytes += line.len();
        self.records += 1;
        self.stamp = self.stat().ok();
        self.failed = false;
        Ok(())
    }
}
impl Drop for Journal {
    fn drop(&mut self) {
        self.unlock();
    }
}
