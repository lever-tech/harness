//! Following a log as other processes append to it, without a lock: only
//! whole lines are read, so a record still being written waits for the next
//! read.
use super::{LOG, RECORD_LIMIT, Record};
use crate::{
    error::{Error, Result},
    file::{self, Directory, Open},
    json,
};
use std::{
    io::{BufReader, Read, Seek, SeekFrom},
    ops::Range,
    path::{Path, PathBuf},
};

/// How far one view of a session has read its log.
pub struct Follow {
    path: PathBuf,
    /// The length read, always the end of a whole line.
    pub bytes: u64,
}
impl Follow {
    pub fn new(path: &Path, bytes: u64) -> Self {
        Self {
            path: path.to_owned(),
            bytes,
        }
    }
    /// The records appended since the last read, in order; none while the
    /// session does not exist yet. `None` when the log no longer goes on from
    /// what was read, or a session began there, unchecked, or it is gone
    /// after bytes were read: read it whole.
    pub fn read(&mut self) -> Result<Option<Vec<Record>>> {
        let Some(dir) = file::missing(Directory::open(&self.path))? else {
            return Ok(self.gone());
        };
        let Some(mut log) = file::missing(dir.file(LOG, Open::Read))? else {
            return Ok(self.gone());
        };
        let len = log.metadata()?.len();
        if len < self.bytes {
            return Ok(None);
        }
        log.seek(SeekFrom::Start(self.bytes))?;
        let mut reader = BufReader::new(log.take(len - self.bytes));
        let (mut records, mut bytes) = (Vec::new(), self.bytes);
        loop {
            let line = file::line(&mut reader, RECORD_LIMIT + 1)?;
            if line.len() > RECORD_LIMIT {
                return Err(Error::new("RecordLimit"));
            }
            if line.last() != Some(&b'\n') {
                break;
            }
            if bytes == 0 {
                return Ok(None);
            }
            records.push(json::parse(&line)?);
            bytes += line.len() as u64;
        }
        self.bytes = bytes;
        Ok(Some(records))
    }
    /// A missing log has nothing new, unless bytes were read from it.
    fn gone(&self) -> Option<Vec<Record>> {
        (self.bytes == 0).then(Vec::new)
    }
    /// This view wrote `range` of the log itself, so it need not read it,
    /// unless the log grew elsewhere first.
    pub fn wrote(&mut self, range: Range<u64>) {
        if self.bytes == range.start {
            self.bytes = range.end;
        }
    }
}
