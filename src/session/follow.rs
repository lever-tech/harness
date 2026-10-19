//! Following a log as other processes append to it, without a lock: only
//! whole lines are read, so a record still being written waits for the next
//! read.
use super::{Frame, LOG, RECORD_LIMIT, Record, Settings};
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
    /// The records appended since the last read, in order, each with the log
    /// length it ends at; none while the session does not exist yet. `None`
    /// when the log no longer goes on from what was read, or a session began
    /// there, unchecked, or it is gone after bytes were read: read it whole.
    pub fn read(&mut self) -> Result<Option<Vec<(u64, Record)>>> {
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
            bytes += line.len() as u64;
            records.push((bytes, json::parse(&line)?));
        }
        self.bytes = bytes;
        Ok(Some(records))
    }
    /// A missing log has nothing new, unless bytes were read from it.
    fn gone(&self) -> Option<Vec<(u64, Record)>> {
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

/// What one read of a followed log found: the records another process
/// appended since the last read, and what the newest of them records.
#[derive(Default)]
pub struct Appended {
    /// Each record, with the log length it ends at.
    pub records: Vec<(u64, Record)>,
    /// The settings the newest settings record holds, and the frame the
    /// newest frame record holds: what another view of the session set.
    pub settings: Option<Settings>,
    pub frame: Option<Frame>,
}
impl Appended {
    fn of(records: Vec<(u64, Record)>) -> Self {
        let (mut settings, mut frame) = (None, None);
        for (_, record) in &records {
            match record {
                Record::Settings(recorded) => settings = Some(recorded.clone()),
                Record::Frame(recorded) => frame = Some(recorded.clone()),
                _ => {}
            }
        }
        Self {
            records,
            settings,
            frame,
        }
    }
    /// The records alone, in order, and what the newest of them recorded.
    pub fn into_parts(self) -> (Vec<Record>, Option<Settings>, Option<Frame>) {
        let records = (self.records)
            .into_iter()
            .map(|(_, record)| record)
            .collect();
        (records, self.settings, self.frame)
    }
}

/// One view of a log another process writes: the bytes it has read, and what
/// the records it read say. The terminal UI shows them; the server sends them
/// to its clients. Both take the settings and the frame they record.
pub struct Tail {
    follow: Follow,
}
impl Tail {
    pub fn new(path: &Path, bytes: u64) -> Self {
        Self {
            follow: Follow::new(path, bytes),
        }
    }
    /// The log length this view has read.
    pub fn bytes(&self) -> u64 {
        self.follow.bytes
    }
    /// The records appended since the last read, in order, each with the log
    /// length it ends at; empty while nothing came. `None` when the log no
    /// longer goes on from what was read: read it whole.
    pub fn read(&mut self) -> Result<Option<Appended>> {
        Ok(self.follow.read()?.map(Appended::of))
    }
    /// This view wrote `range` of the log itself, so it need not read it,
    /// unless the log grew elsewhere first.
    pub fn wrote(&mut self, range: Range<u64>) {
        self.follow.wrote(range);
    }
}
