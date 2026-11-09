//! The writer of one session log: the file, its lock, the end offset and
//! sync. It holds no history: `Session` checks a record against its history,
//! has the journal write it, then commits it.
use super::{RECORD_LIMIT, save};
use crate::file::{self, Directory};
use lh_core::error::{Error, Result};
use lh_core::json;
use serde::Serialize;
use std::{
    fs::File,
    io::{Seek, SeekFrom, Write},
    os::unix::fs::MetadataExt,
};

/// When an append must reach the disk before anyone acts on it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sync {
    /// A later sync covers it.
    Later,
    /// Explicit transaction fence (shared admission/start or a message batch).
    Fence(Fence),
    /// A turn's end.
    Done,
    /// Refresh billing, which no later `Done` may follow.
    Warm,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fence {
    Accepted,
    Started,
    Inputs,
    Acked,
    Policy,
    Create,
    Recovery,
    /// One logical idle edit, rewind, frame or settings save.
    Saved,
}
impl Fence {
    fn name(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Started => "started",
            Self::Inputs => "inputs",
            Self::Acked => "acked",
            Self::Policy => "policy",
            Self::Create => "create",
            Self::Recovery => "recovery",
            Self::Saved => "saved",
        }
    }
}
/// Where the log ends after an append.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Written {
    pub end: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    bytes: u64,
    modified: (i64, i64),
    changed: (i64, i64),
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
    pub(super) bytes: u64,
    durable: u64,
    /// Exact end installed in the sole History, never a merely readable suffix.
    applied: u64,
    #[cfg(any(test, feature = "testing"))]
    pub(super) loaded_bytes: u64,
    #[cfg(any(test, feature = "testing"))]
    writer: Option<std::thread::ThreadId>,
    #[cfg(any(test, feature = "testing"))]
    writer_changed: bool,
    /// Strong identity/stamp when last read or written. Restoring mtime after
    /// a same-size rewrite must not keep stale head/fragment provenance valid.
    stamp: Option<Stamp>,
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
            durable: 0,
            applied: 0,
            #[cfg(any(test, feature = "testing"))]
            loaded_bytes: 0,
            #[cfg(any(test, feature = "testing"))]
            writer: None,
            #[cfg(any(test, feature = "testing"))]
            writer_changed: false,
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
    pub fn release(&mut self) {
        if std::mem::take(&mut self.locked) {
            file::unlock(&self.log);
        }
    }
    /// Refuse a write or sync after `release`, when another process may hold
    /// the log.
    fn held_lock(&self) -> Result<()> {
        if self.locked {
            Ok(())
        } else {
            Err(Error::new("SessionBusy"))
        }
    }
    /// Identity of the file locked by this journal, not merely its current path.
    pub fn identity(&self) -> Result<(u64, u64)> {
        let metadata = self.log.metadata()?;
        Ok((metadata.dev(), metadata.ino()))
    }
    /// Whether the log is the one this journal last read or wrote.
    pub fn unchanged(&self) -> Result<bool> {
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
    fn stat(&self) -> Result<Stamp> {
        let meta = self.log.metadata()?;
        Ok(Stamp {
            device: meta.dev(),
            inode: meta.ino(),
            bytes: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }
    /// After reading the whole log: it ends at `bytes`, the next append goes
    /// there.
    pub(super) fn loaded(&mut self, bytes: u64, torn: bool) -> Result<()> {
        (self.bytes, self.torn, self.durable, self.applied) = (bytes, torn, bytes, bytes);
        self.log.seek(SeekFrom::Start(bytes))?;
        self.stamp = Some(self.stat()?);
        Ok(())
    }
    pub(super) fn file(&mut self) -> &mut File {
        &mut self.log
    }
    /// The length of the log as read and written so far.
    pub fn end(&self) -> u64 {
        self.bytes
    }
    /// Publication/follow boundary after checked write, required sync and apply.
    pub fn applied_end(&self) -> u64 {
        self.applied
    }
    /// A failed journal cannot answer an exact snapshot before validated reload.
    pub fn projection_end(&self) -> Result<u64> {
        if self.failed {
            return Err(Error::new("LogFailed"));
        }
        Ok(self.applied)
    }
    pub(super) fn applied(&mut self) {
        self.applied = self.bytes;
    }
    pub fn durable_end(&self) -> u64 {
        self.durable
    }
    #[cfg(any(test, feature = "testing"))]
    pub fn loaded_bytes(&self) -> u64 {
        self.loaded_bytes
    }
    #[cfg(any(test, feature = "testing"))]
    pub fn writer_thread(&self) -> (Option<std::thread::ThreadId>, bool) {
        (self.writer, self.writer_changed)
    }
    #[cfg(any(test, feature = "testing"))]
    fn writing(&mut self) {
        let thread = std::thread::current().id();
        if let Some(first) = self.writer {
            self.writer_changed |= first != thread;
        } else {
            self.writer = Some(thread);
        }
    }
    /// The bytes `value` takes as a line within `limit`,
    /// without writing them.
    pub(super) fn encode(&self, value: &impl Serialize, limit: usize) -> Result<Vec<u8>> {
        if self.failed {
            return Err(Error::new("LogFailed"));
        }
        // Include the newline in the same bound used by the reader.
        let mut line = json::encode(value, limit - 1)?;
        line.push(b'\n');
        Ok(line)
    }
    /// Encodes `record`, lets `check` refuse it, and writes it, then syncs
    /// as `sync` says. The per-record bound is checked before the fold;
    /// there is no session byte/count limit or reserved completion capacity.
    pub fn append(
        &mut self,
        record: &impl Serialize,
        sync: Sync,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<Written> {
        let line = self.encode(record, RECORD_LIMIT)?;
        check()?;
        self.write(line)?;
        match sync {
            Sync::Warm => self.sync("warm")?,
            Sync::Done => self.sync("done")?,
            Sync::Later => {}
            Sync::Fence(fence) => self.sync(fence.name())?,
        }
        Ok(Written { end: self.end() })
    }
    /// A failed sync faults the log as a failed write does: what it holds
    /// past the last sync may be lost, so the session takes no more.
    pub fn sync(&mut self, _kind: &'static str) -> Result<()> {
        self.held_lock()?;
        #[cfg(any(test, feature = "testing"))]
        self.writing();
        if self.failed {
            return Err(Error::new("LogFailed"));
        }
        #[cfg(any(test, feature = "testing"))]
        match super::fault::take(self.dir.path(), _kind) {
            Some(super::fault::Planted::Fail) => {
                self.failed = true;
                return Err(std::io::Error::from_raw_os_error(libc::EIO).into());
            }
            Some(super::fault::Planted::Stall(began, wait, fail)) => {
                let _ = began.send(());
                let _ = wait.recv();
                if fail {
                    self.failed = true;
                    return Err(std::io::Error::from_raw_os_error(libc::EIO).into());
                }
            }
            None => {}
        }
        if let Err(error) = file::sync(&self.log) {
            self.failed = true;
            return Err(error.into());
        }
        self.durable = self.bytes;
        Ok(())
    }
    pub fn fence(&mut self, fence: Fence) -> Result<()> {
        self.sync(fence.name())
    }
    /// A write that fails takes back what it wrote, best effort, so the log
    /// still loads; the session takes no more. The first write after a load
    /// that found a cut last line saves the log as `damaged-N.jsonl`, then
    /// drops that line.
    pub(super) fn write(&mut self, line: Vec<u8>) -> Result<()> {
        self.held_lock()?;
        #[cfg(any(test, feature = "testing"))]
        self.writing();
        self.failed = true;
        if self.torn {
            save(&self.dir, &mut self.log)?;
            self.log.set_len(self.bytes)?;
            file::sync(&self.log)?;
            self.log.seek(SeekFrom::Start(self.bytes))?;
            self.torn = false;
        }
        if let Err(error) = self.log.write_all(&line).and_then(|()| self.log.flush()) {
            let _ = self.log.set_len(self.bytes);
            return Err(error.into());
        }
        self.bytes = self
            .bytes
            .checked_add(line.len() as u64)
            .ok_or_else(|| Error::new("LogOffsetOverflow"))?;
        self.stamp = self.stat().ok();
        self.failed = false;
        Ok(())
    }
}
impl Drop for Journal {
    fn drop(&mut self) {
        self.release();
    }
}
