//! Following a log as other processes append to it, without a lock: only
//! whole lines are read, so a record still being written waits for the next
//! read.
use super::{Frame, HEADER_LIMIT, LOG, RECORD_LIMIT, Record, Settings};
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
    header: bool,
}
impl Follow {
    pub fn new(path: &Path, bytes: u64) -> Self {
        Self {
            path: path.to_owned(),
            bytes,
            header: false,
        }
    }
    /// The records appended since the last read, in order, each with the log
    /// length it ends at; none while the session does not exist yet. `None`
    /// when the log no longer goes on from what was read, or a session began
    /// there, unchecked, or it is gone after bytes were read: read it whole.
    pub fn read(&mut self) -> Result<Option<Vec<(u64, Record)>>> {
        self.read_bounded(None)
    }
    fn read_bounded(&mut self, through: Option<u64>) -> Result<Option<Vec<(u64, Record)>>> {
        let Some(dir) = file::missing(Directory::open(&self.path))? else {
            return if through.is_some_and(|end| end > 0) {
                Err(Error::new("SessionChanged"))
            } else {
                Ok(self.gone())
            };
        };
        let Some(mut log) = file::missing(dir.file(LOG, Open::Read))? else {
            return if through.is_some_and(|end| end > 0) {
                Err(Error::new("SessionChanged"))
            } else {
                Ok(self.gone())
            };
        };
        let available = log.metadata()?.len();
        if through.is_some_and(|end| end > available || end < self.bytes) {
            return Err(Error::new("SessionChanged"));
        }
        let len = through.unwrap_or(available);
        if len < self.bytes {
            return Ok(None);
        }
        log.seek(SeekFrom::Start(self.bytes))?;
        let mut reader = BufReader::new(log.take(len - self.bytes));
        let (mut records, mut bytes) = (Vec::new(), self.bytes);
        loop {
            let limit = if bytes == 0 && self.header {
                HEADER_LIMIT
            } else {
                RECORD_LIMIT
            };
            let line = file::line(&mut reader, limit + 1)?;
            if line.len() > limit {
                return Err(Error::new("RecordLimit"));
            }
            if line.last() != Some(&b'\n') {
                if through.is_some() && bytes != len {
                    return Err(Error::new("SessionChanged"));
                }
                break;
            }
            if bytes == 0 {
                if !self.header {
                    return Ok(None);
                }
                super::parse_header(&line)?;
                bytes += line.len() as u64;
                continue;
            }
            bytes += line.len() as u64;
            records.push((bytes, json::parse(&line)?));
            // A scripted reader can be stalled while the log grows. Return
            // bounded batches, including at most one oversized valid record.
            if through.is_some() && (records.len() >= 256 || bytes - self.bytes >= 2 * 1024 * 1024)
            {
                break;
            }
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
    /// A newly admitted scripted writer reads only its published interval.
    /// At offset zero, validate and skip the header rather than loading a
    /// second full history. Ordinary views still request a snapshot at zero.
    pub fn scripted(path: &Path, bytes: u64) -> Self {
        let mut follow = Follow::new(path, bytes);
        follow.header = true;
        Self { follow }
    }
    /// Read the next bounded batch up to a published whole-record boundary,
    /// never a later run. Repeat until bytes() reaches end: at most 256 records
    /// and 2 MiB plus one valid oversized record are retained per batch.
    pub fn read_through(&mut self, end: u64) -> Result<Option<Appended>> {
        Ok(self.follow.read_bounded(Some(end))?.map(Appended::of))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        session::{Outcome, VERSION},
        test_support::tempdir,
    };
    use std::{fs, io::Write};
    fn write_log(path: &Path, bytes: &[u8]) {
        let directory = Directory::open(path).unwrap();
        let mut log = directory.file(LOG, Open::Either).unwrap();
        log.set_len(0).unwrap();
        log.write_all(bytes).unwrap();
    }
    fn header(path: &Path, version: u64) -> Vec<u8> {
        let mut bytes =
            serde_json::to_vec(&serde_json::json!({"type":"session", "version":version,
            "cwd":path, "environment":["/bin/sh","-c"], "created_ms":0}))
            .unwrap();
        bytes.push(b'\n');
        bytes
    }
    fn append(bytes: &mut Vec<u8>, record: &Record) -> u64 {
        bytes.extend(serde_json::to_vec(record).unwrap());
        bytes.push(b'\n');
        bytes.len() as u64
    }
    fn settings(name: &str) -> Record {
        Record::Settings(Settings {
            name: Some(name.into()),
            profile: "fixture".into(),
            effort: None,
        })
    }
    #[test]
    fn scripted_intervals_skip_validated_header_and_never_read_the_successor() {
        let tmp = tempdir();
        let mut bytes = header(tmp.path(), VERSION);
        let first = append(&mut bytes, &settings("own"));
        let end = append(&mut bytes, &Record::done(&Ok(Outcome::Completed), 1));
        append(&mut bytes, &settings("successor"));
        write_log(tmp.path(), &bytes);
        assert!(
            Tail::new(tmp.path(), 0).read().unwrap().is_none(),
            "ordinary views still resync at zero"
        );
        let mut tail = Tail::scripted(tmp.path(), 0);
        let initial = tail.read_through(first).unwrap().unwrap();
        assert_eq!(initial.records.len(), 1);
        assert!(
            matches!(&initial.records[0].1, Record::Settings(value) if value.name.as_deref()==Some("own"))
        );
        let completed = tail.read_through(end).unwrap().unwrap();
        assert_eq!(completed.records.len(), 1);
        assert!(matches!(completed.records[0].1, Record::Done { .. }));
        assert_eq!(tail.bytes(), end);
        assert!(tail.read_through(end).unwrap().unwrap().records.is_empty());
        assert_eq!(
            tail.read_through(end - 1).err().unwrap().name(),
            "SessionChanged"
        );
    }
    #[test]
    fn scripted_boundaries_refuse_partial_missing_and_unsupported_inputs_without_advancing() {
        let tmp = tempdir();
        let mut tail = Tail::scripted(tmp.path(), 0);
        assert_eq!(tail.read_through(1).err().unwrap().name(), "SessionChanged");
        let mut bytes = header(tmp.path(), VERSION);
        let end = append(&mut bytes, &settings("own"));
        write_log(tmp.path(), &bytes);
        assert_eq!(
            tail.read_through(end - 1).err().unwrap().name(),
            "SessionChanged"
        );
        assert_eq!(tail.bytes(), 0);
        assert_eq!(
            tail.read_through(end + 1).err().unwrap().name(),
            "SessionChanged"
        );
        write_log(tmp.path(), &header(tmp.path(), VERSION - 1));
        let end = fs::metadata(tmp.path().join(LOG)).unwrap().len();
        assert_eq!(
            tail.read_through(end).err().unwrap().name(),
            "UnsupportedVersion"
        );
        assert_eq!(tail.bytes(), 0);
    }
    #[test]
    fn scripted_replay_is_batched_without_losing_records() {
        let tmp = tempdir();
        let mut bytes = header(tmp.path(), VERSION);
        for index in 0..300 {
            append(&mut bytes, &settings(&index.to_string()));
        }
        write_log(tmp.path(), &bytes);
        let end = bytes.len() as u64;
        let mut tail = Tail::scripted(tmp.path(), 0);
        assert_eq!(tail.read_through(end).unwrap().unwrap().records.len(), 256);
        assert!(tail.bytes() < end);
        assert_eq!(tail.read_through(end).unwrap().unwrap().records.len(), 44);
        assert_eq!(tail.bytes(), end);
    }
}
